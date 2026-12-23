//! Trusted local CLI only. Preview the exact row revisions before asking the
//! operator. Never keep host policy, membership or store locks across input.

use std::{
    io::{self, BufRead, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use harw_session_host::{membership::UserMembershipResolver, record::RecordStore};
use harw_types::{DeviceId, SessionId};
use jiff::{SignedDuration, Timestamp};

use super::{
    Owner, PermissionTier, PortError, Registry, allow, checked, lease, open_private,
    remote_state_dir, with_selection,
};
use crate::{
    cli::GlobalArgs,
    personal_uia_provision::lock_current_remote,
    plan_status::{Grant, Selection},
};

const REFUSED: &str =
    "Keine aktuelle, bestätigte Planstatus-Freigabe für diese Geräte- und Projektauswahl.";

pub(crate) fn run(
    global: &GlobalArgs,
    home: &Path,
    session: String,
    device: String,
    workspace: PathBuf,
    selection: Selection,
    seconds: u16,
) -> Result<(), String> {
    let profile = harw_home::active_profile_name(home);
    if global.json
        || !io::stdin().is_terminal()
        || !io::stdout().is_terminal()
        || global.profile.as_ref().is_some_and(|p| p != &profile)
        || !harw_protocol::endpoint::context::valid_session(&session)
        || selection.board.is_some()
        || (selection.goal.is_none() && selection.plan.is_none())
        || !(1..=60).contains(&seconds)
    {
        return Err(REFUSED.into());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| REFUSED)?;
    let node = runtime
        .block_on(crate::attach_cmd::load_node_identity(home, &profile))
        .map_err(|_| REFUSED)?;
    let owner = Owner {
        node: node.node_id().clone(),
        key: harw_node_transport::node_key_fingerprint(&node.identity.public_key).ok_or(REFUSED)?,
        profile,
    };
    let held = issue(
        &owner,
        home,
        SessionId::try_from_str(session).map_err(|_| REFUSED)?,
        DeviceId::try_from_str(device).map_err(|_| REFUSED)?,
        workspace,
        selection,
        seconds,
    )
    .map_err(|_| REFUSED)?;
    writeln!(
        io::stdout(),
        "Planstatus freigegeben. Strg+C beendet die Freigabe."
    )
    .map_err(|_| REFUSED)?;
    runtime.block_on(async {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(u64::from(seconds))) => (),
            _ = tokio::signal::ctrl_c() => (),
        }
    });
    drop(held);
    Ok(())
}

fn issue(
    owner: &Owner,
    home: &Path,
    session: SessionId,
    device: DeviceId,
    workspace: PathBuf,
    selection: Selection,
    seconds: u16,
) -> Result<lease::Held, PortError> {
    let remote = checked(remote_state_dir(home))?;
    let directory = checked(open_private(&remote))?;
    let members = checked(Registry::open(remote.clone()))?;
    let member = checked(members.owner_provisioning_membership(&device))?;
    let records = RecordStore::new(&remote.join("host"));
    let inspect = || {
        let epoch = checked(records.owner_provisioning_epoch(
            &session,
            &member.tenant,
            &device,
            &member.node,
            member.key_fingerprint,
        ))?;
        let record = checked(records.load(&session))?.ok_or(PortError::Revoked)?;
        allow(
            record.fresh_human_origin
                && record.workspace.is_none()
                && record.session_id == session
                && record.host_epoch == epoch.get()
                && record
                    .creator_execution
                    .as_ref()
                    .is_some_and(|creator| creator.maximum_tier == PermissionTier::Owner)
                && checked(members.owner_provisioning_membership(&device))? == member,
        )?;
        let recipient = owner.recipient(home, &directory, &member, &workspace)?;
        Ok::<_, PortError>((epoch.get(), record.generation, record.created_at, recipient))
    };
    let preview = inspect()?;
    let (host_epoch, generation, created, recipient) = preview;
    let mut alias_key = [0u8; 32];
    checked(getrandom::fill(&mut alias_key))?;
    let digest = with_selection(
        home,
        &owner.profile,
        &workspace,
        Some(&member.tenant),
        &selection,
        &alias_key,
        |rows| Ok(rows.digest),
    )?;
    checked(writeln!(
        io::stdout(),
        "Nur Status, Zähler und pseudonyme IDs für {seconds} Sekunden.\nProfil {} · Gateway {} · Geräte-ID {} · Gerät {} · Mandant {} · Mitglied {} (Revision {})\nSitzung {} · Host-Epoche {host_epoch} · Generation {generation}\nProjekt {} · Ziel {} · Plan {}\nAuswahlrevision {} · Empfänger {}\nZum Bestätigen „freigeben“ eingeben.",
        owner.profile.escape_default(),
        owner.node.as_str().escape_default(),
        device.as_str().escape_default(),
        member.node.as_str().escape_default(),
        member.tenant.as_str().escape_default(),
        member.user_id.escape_default(),
        member.issued_revision,
        session.as_str().escape_default(),
        workspace
            .to_str()
            .ok_or(PortError::Revoked)?
            .escape_default(),
        selection.goal.as_deref().unwrap_or("–").escape_default(),
        selection.plan.as_deref().unwrap_or("–").escape_default(),
        digest,
        recipient,
    ))?;
    checked(io::stdout().flush())?;
    let mut line = String::new();
    checked(io::stdin().lock().take(32).read_line(&mut line))?;
    allow(matches!(line.as_str(), "freigeben\n" | "freigeben\r\n"))?;

    let _human = checked(lock_current_remote(&remote, &directory))?;
    allow(inspect()? == preview)?;
    let mut held = None;
    members.with_endpoint_members(std::slice::from_ref(&member), &mut || {
        with_selection(
            home,
            &owner.profile,
            &workspace,
            Some(&member.tenant),
            &selection,
            &alias_key,
            |rows| {
                allow(
                    held.is_none()
                        && digest == rows.digest
                        && owner.recipient(home, &directory, &member, &workspace)? == recipient,
                )?;
                let issued = Timestamp::now();
                let grant = Grant {
                    session_id: session.clone(),
                    workspace: workspace.clone(),
                    selection: selection.clone(),
                    digest: rows.digest,
                    alias_key,
                    host_epoch,
                    expires_at: checked(
                        issued.checked_add(SignedDuration::from_secs(i64::from(seconds))),
                    )?,
                };
                held = Some(lease::publish(
                    &directory,
                    &lease::Lease {
                        grant,
                        recipient,
                        generation,
                        created,
                        issued,
                    },
                )?);
                Ok(())
            },
        )
    })?;
    held.ok_or(PortError::Revoked)
}
