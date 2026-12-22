//! Foreground opt-in for one existing creator-bound, ordinary hosted session.
//! The issuing operator keeps an exclusive OS lock for at most ten minutes.
//! A stale file from process death or a different device grants nothing.

use std::{
    fs::{File, TryLockError},
    io::{self, Read, Write},
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use harw_fsutil::{OpenMode, ensure_private_regular, open_beneath, same_file_at};
use harw_protocol::endpoint::{DiagnosticViewer, MAX_LEASE_SECS};
use harw_session_host::{membership::VerifiedUserMembership as Member, record::RecordStore};
use harw_types::{DeviceId, NodeId, SessionId, TenantId};
use serde::{Deserialize, Serialize};

use crate::{
    admin::membership::Registry,
    personal_uia_provision::{lock_current_remote, open_private},
    session_serve_remote::remote_state_dir_for_profile,
};

use super::super::{DISABLED, confirm, random_id};

const LIMIT: u64 = 4096;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    pub viewer: DiagnosticViewer,
    tenant: TenantId,
    user: String,
    pub session: SessionId,
    pub server: NodeId,
    pub pin: [u8; 32],
    pub runtime_epoch: u64,
    pub revision: u64,
    pub capture: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub context: bool,
    pub duration: u16,
    issued_ms: u64,
}

fn viewer(member: &Member) -> DiagnosticViewer {
    DiagnosticViewer {
        tenant: member.tenant.clone(),
        node: member.node.clone(),
        device: member.device.clone(),
        key_fingerprint: member.key_fingerprint,
        membership_revision: member.issued_revision,
    }
}

fn now() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

fn name(device: &DeviceId) -> String {
    format!(
        ".diagnose-{}.json",
        blake3::hash(device.as_str().as_bytes()).to_hex()
    )
}

fn valid_file(directory: &File, name: &Path, file: &File) -> io::Result<bool> {
    ensure_private_regular(file)?;
    Ok(file.metadata()?.nlink() == 1 && same_file_at(directory.as_fd(), name, file)?)
}

fn held(file: &File) -> bool {
    matches!(file.try_lock_shared(), Err(TryLockError::WouldBlock))
}

impl Grant {
    pub(super) fn remaining(&self) -> Option<Duration> {
        if !(1..=MAX_LEASE_SECS).contains(&self.duration) {
            return None;
        }
        let elapsed = now()?.checked_sub(self.issued_ms)?;
        Duration::from_secs(u64::from(self.duration))
            .checked_sub(Duration::from_millis(elapsed))
            .filter(|remaining| !remaining.is_zero())
    }

    pub(super) fn read(dir: &File, member: &Member) -> Option<Self> {
        let key = name(&member.device);
        let path = Path::new(&key);
        let file = open_beneath(dir.as_fd(), path, OpenMode::read_only()).ok()?;
        if !valid_file(dir, path, &file).ok()? || !held(&file) {
            return None;
        }
        let before = file.metadata().ok()?;
        if before.len() == 0 || before.len() > LIMIT {
            return None;
        }
        let mut bytes = Vec::new();
        (&file).take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
        let after = file.metadata().ok()?;
        if bytes.len() as u64 != before.len()
            || before.len() != after.len()
            || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
            || !valid_file(dir, path, &file).ok()?
            || !held(&file)
        {
            return None;
        }
        let grant = serde_json::from_slice::<Self>(&bytes).ok()?;
        if !grant.viewer.valid()
            || grant.viewer != viewer(member)
            || grant.tenant != member.tenant
            || grant.user != member.user_id
            || grant.revision == 0
            || grant.context
                && (grant.capture
                    || !harw_protocol::endpoint::context::valid_session(grant.session.as_str()))
            || grant.remaining().is_none()
        {
            return None;
        }
        Some(grant)
    }
}

struct Held(File);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.set_len(0);
    }
}

fn publish(dir: &File, grant: &Grant) -> Result<Held, String> {
    let name = name(&grant.viewer.device);
    let path = Path::new(&name);
    let file = open_beneath(
        dir.as_fd(),
        path,
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )
    .map_err(|_| DISABLED)?;
    if !valid_file(dir, path, &file).map_err(|_| DISABLED)? {
        return Err(DISABLED.into());
    }
    // A previous crash may leave bytes behind. Truncate while a shared
    // lock still marks the grant inactive, before obtaining the live lock.
    file.try_lock_shared()
        .map_err(|_| "Für dieses Gerät ist bereits eine Diagnose aktiv.")?;
    file.set_len(0).map_err(|_| DISABLED)?;
    file.unlock().map_err(|_| DISABLED)?;
    file.try_lock().map_err(|_| DISABLED)?;
    let mut held = Held(file);
    let bytes = serde_json::to_vec(grant).map_err(|_| DISABLED)?;
    if bytes.len() as u64 > LIMIT {
        return Err(DISABLED.into());
    }
    held.0.write_all(&bytes).map_err(|_| DISABLED)?;
    if !valid_file(dir, path, &held.0).map_err(|_| DISABLED)? {
        return Err(DISABLED.into());
    }
    Ok(held)
}

pub(crate) async fn allow(
    home: &Path,
    profile: &str,
    device: String,
    session: String,
    seconds: u16,
    capture: bool,
    context: bool,
) -> Result<(), String> {
    if context && (capture || !harw_protocol::endpoint::context::valid_session(&session)) {
        return Err(DISABLED.into());
    }
    let device = DeviceId::try_from_str(device).map_err(|_| DISABLED)?;
    let session = SessionId::try_from_str(session).map_err(|_| DISABLED)?;
    let remote = remote_state_dir_for_profile(home, profile)?;
    let dir = open_private(&remote).map_err(|_| DISABLED)?;
    let registry = Registry::open(remote.clone())?;
    let member = registry.owner_provisioning_membership(&device)?;
    let identity = crate::attach_cmd::load_node_identity(home, profile).await?;
    let pin =
        harw_node_transport::node_key_fingerprint(&identity.identity.public_key).ok_or(DISABLED)?;
    let store = RecordStore::new(&remote.join("host"));
    let check = || -> Result<u64, String> {
        if profile != harw_home::active_profile_name(home)
            || registry.owner_provisioning_membership(&device)? != member
        {
            return Err(DISABLED.into());
        }
        let epoch = store
            .owner_provisioning_epoch(
                &session,
                &member.tenant,
                &device,
                &member.node,
                member.key_fingerprint,
            )
            .map_err(|_| DISABLED)?;
        let record = store
            .load(&session)
            .map_err(|_| DISABLED)?
            .ok_or(DISABLED)?;
        if !record.fresh_human_origin || record.session_id != session {
            return Err(DISABLED.into());
        }
        Ok(epoch.get())
    };
    let runtime_epoch = check()?;
    if !(1..=MAX_LEASE_SECS).contains(&seconds) || !viewer(&member).valid() {
        return Err(DISABLED.into());
    }
    let scope = if context {
        "Nur Kontextzähler, Auslassungen und pseudonyme Modell-, Werkzeug- und Skill-IDs"
    } else if capture {
        "Sitzungsstatus, Anbindung und zeitlich begrenzte Fortschrittserfassung"
    } else {
        "Sitzungsstatus und Anbindung ohne Fortschrittserfassung"
    };
    confirm(&format!(
        "Gerät {} · Node {} · Sitzung {} · Servergeneration {runtime_epoch}\n{scope} für höchstens {seconds} Sekunden.",
        device.as_str().escape_default(),
        member.node.as_str().escape_default(),
        session.as_str().escape_default(),
    ))?;
    let held = {
        let _policy = lock_current_remote(&remote, &dir)?;
        if check()? != runtime_epoch {
            return Err(DISABLED.into());
        }
        let grant = Grant {
            viewer: viewer(&member),
            tenant: member.tenant.clone(),
            user: member.user_id.clone(),
            server: identity.node_id().clone(),
            pin,
            session: session.clone(),
            runtime_epoch,
            capture,
            context,
            duration: seconds,
            revision: random_id()?,
            issued_ms: now().ok_or(DISABLED)?,
        };
        publish(&dir, &grant)?
    };
    println!(
        "Ferndiagnose für {} aktiv. Strg+C beendet die Freigabe sofort.",
        device.as_str().escape_default()
    );
    let deadline = tokio::time::sleep(Duration::from_secs(u64::from(seconds)));
    tokio::pin!(deadline);
    let mut timer = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            _ = tokio::signal::ctrl_c() => break,
            _ = timer.tick() => {
                if profile != harw_home::active_profile_name(home)
                    || registry.owner_provisioning_membership(&device).ok().as_ref() != Some(&member)
                    || store.durable_epoch().ok().map(|epoch| epoch.get()) != Some(runtime_epoch)
                { break; }
            }
        }
    }
    drop(held);
    println!("Ferndiagnose beendet.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_foreground_grant_ends_on_file_close_even_after_a_crash()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let directory = File::open(root.path())?;
        let member = Member {
            tenant: TenantId::try_from_str("tenant")?,
            device: DeviceId::try_from_str("phone")?,
            node: NodeId::try_from_str("phone-node")?,
            key_fingerprint: [5; 32],
            user_id: "owner".into(),
            issued_revision: 1,
        };
        let grant = Grant {
            viewer: viewer(&member),
            tenant: member.tenant.clone(),
            user: member.user_id.clone(),
            server: NodeId::try_from_str("server")?,
            pin: [4; 32],
            runtime_epoch: 3,
            revision: 9,
            session: SessionId::new(),
            capture: false,
            context: false,
            duration: 60,
            issued_ms: now().ok_or("time")?,
        };
        let held = publish(&directory, &grant)?;
        assert!(Grant::read(&directory, &member).as_ref() == Some(&grant));
        assert!(publish(&directory, &grant).is_err());
        let mut replaced = member.clone();
        replaced.issued_revision += 1;
        assert!(Grant::read(&directory, &replaced).is_none());
        let mut foreign = member.clone();
        foreign.tenant = TenantId::try_from_str("other")?;
        assert!(Grant::read(&directory, &foreign).is_none());
        held.0.unlock()?;
        // Simulate process exit without the destructor truncating the bytes.
        assert!(held.0.metadata()?.len() > 0);
        assert!(Grant::read(&directory, &member).is_none());
        Ok(())
    }
}
