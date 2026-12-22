//! One explicitly confirmed, in-memory grant for the desktop owner.
//! Neither command line arguments nor environment variables carry object IDs
//! or confirmation. No grant survives process exit or a new host epoch.

use std::{
    io::{BufRead, IsTerminal, Read, Write},
    sync::Arc,
    time::{Duration, Instant},
};

use harw_local_host::LocalOwner;
use harw_protocol::{
    PortError,
    plan_status::{PLAN_STATUS_MAX_SECONDS, PlanStatusReply, PlanStatusRequest},
};
use harw_session_host::{
    ClientIdentity,
    host::plan_status::PlanStatusSource,
    record::{HostedSessionRecord, RecordStore},
};
use harw_types::{PermissionTier, SessionId};
use jiff::Timestamp;

use super::{Pin, Source};
use crate::plan_status::{Grant, Selection, with_selection};

const ERROR: &str = "Keine aktuelle lokale Statusfreigabe für diese Sitzung und Auswahl.";
const PROMPT: &str =
    "Für die lokale Freigabe werden ein Terminal und eine vollständige Sitzungs-ID benötigt.";

fn ask(message: &str) -> Result<String, String> {
    let mut out = std::io::stdout().lock();
    write!(out, "{message} ")
        .and_then(|()| out.flush())
        .map_err(|_| PROMPT)?;
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .take(1025)
        .read_line(&mut line)
        .map_err(|_| PROMPT)?;
    if !line.ends_with('\n') || line.len() > 1024 {
        return Err(PROMPT.into());
    }
    Ok(line.trim().to_owned())
}

struct LocalGrant {
    pin: Arc<Pin>,
    grant: Grant,
    origin: (Timestamp, u32),
    until: Instant,
}

impl LocalGrant {
    fn current(&self, identity: &ClientIdentity, host_epoch: u64) -> Result<(), PortError> {
        let expected = LocalOwner::for_uid(self.pin.uid, PermissionTier::Operator);
        if self.pin.current().is_err()
            || identity.principal.id() != expected.id
            || identity.principal.tier() != expected.tier
            || identity.actor != expected.actor()
            || identity.authenticated_key_fingerprint.is_some()
            || identity.authenticated_node.is_some()
            || self.grant.workspace != self.pin.workspace
            || self.grant.host_epoch != host_epoch
            || Instant::now() >= self.until
            || Timestamp::now() >= self.grant.expires_at
        {
            return Err(PortError::Revoked);
        }
        let origin = RecordStore::new(&self.pin.state.join("host"))
            .local_plan_status_origin(&self.grant.session_id, identity, host_epoch)
            .map_err(|_| PortError::Revoked)?;
        if origin != self.origin {
            return Err(PortError::Revoked);
        }
        Ok(())
    }
}

impl PlanStatusSource for LocalGrant {
    fn admitted(&self, identity: &ClientIdentity, host_epoch: u64) -> bool {
        self.current(identity, host_epoch).is_ok()
            && with_selection(
                &self.pin.home,
                &self.pin.profile,
                &self.pin.workspace,
                None,
                &self.grant.selection,
                &self.grant.alias_key,
                |rows| {
                    Ok(rows.digest == self.grant.digest
                        && self.current(identity, host_epoch).is_ok())
                },
            )
            .unwrap_or(false)
    }

    fn with_status(
        &self,
        identity: &ClientIdentity,
        host_epoch: u64,
        record: &HostedSessionRecord,
        request: &PlanStatusRequest,
        attachment: &str,
        publish: &mut dyn FnMut(PlanStatusReply) -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.current(identity, host_epoch)?;
        if record.session_id != self.grant.session_id
            || request.session_id != self.grant.session_id
            || record.workspace.is_some()
            || record.tenant.is_some()
            || record.host_epoch != host_epoch
            || (record.created_at, record.generation) != self.origin
        {
            return Err(PortError::Revoked);
        }
        let binding = format!(
            "desktop/{}/{}/{}/{}/{attachment}",
            self.pin.fingerprint, self.pin.uid, self.origin.0, self.origin.1
        );
        with_selection(
            &self.pin.home,
            &self.pin.profile,
            &self.pin.workspace,
            None,
            &self.grant.selection,
            &self.grant.alias_key,
            |rows| {
                let reply = self.grant.reply(request, rows, &binding)?;
                self.current(identity, host_epoch)?;
                publish(reply)
            },
        )
    }
}

pub(super) fn offer(mut source: Source, session: Option<&str>) -> Result<Source, String> {
    let Some(opt_in) = std::env::var_os("HARW_LOCAL_PLAN_STATUS") else {
        return Ok(source);
    };
    if opt_in != "1" || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(PROMPT.into());
    }
    let session_id = SessionId::parse(session.ok_or(PROMPT)?).map_err(|_| PROMPT)?;
    if session_id.as_str().len() > 128
        || !session_id
            .as_str()
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    {
        return Err(PROMPT.into());
    }
    source.pin.current().map_err(|_| ERROR)?;
    let pin = Arc::clone(&source.pin);
    let identity = source.host.owner().identity();
    let host_epoch = source.host.host().epoch();
    let origin = RecordStore::new(&pin.state.join("host"))
        .local_plan_status_origin(&session_id, &identity, host_epoch)
        .map_err(|_| ERROR)?;
    println!(
        "Lokaler Status für UID {} · Profil {:?} · Projekt {:?} · Sitzung {} · Host-Epoche {host_epoch}",
        pin.uid,
        pin.profile,
        pin.workspace,
        session_id.as_str()
    );
    let selection: Selection = serde_json::from_str(&ask(
        "Gewünschte IDs als JSON mit goal, plan oder board eingeben.",
    )?)
    .map_err(|_| ERROR)?;
    let mut alias_key = [0_u8; 32];
    getrandom::fill(&mut alias_key).map_err(|_| ERROR)?;
    let rows = with_selection(
        &pin.home,
        &pin.profile,
        &pin.workspace,
        None,
        &selection,
        &alias_key,
        Ok,
    )
    .map_err(|_| ERROR)?;
    if let (Some(id), Some(goal)) = (&selection.goal, &rows.goal) {
        println!(
            "Ziel {id} · Revision {} · {}",
            goal.revision,
            goal.status.as_str()
        );
    }
    if let (Some(id), Some(plan)) = (&selection.plan, &rows.plan) {
        println!(
            "Plan {id} · Revision {} · {} von {} erledigt · {} blockiert",
            plan.revision, plan.completed, plan.total, plan.blocked
        );
    }
    if let (Some(id), Some(board)) = (&selection.board, &rows.kanban) {
        println!(
            "Profil-Board {id} · Revision {} · {} Karten · Jobstatus unbekannt",
            board.revision, board.total
        );
    }
    let mut nonce = [0_u8; 4];
    getrandom::fill(&mut nonce).map_err(|_| ERROR)?;
    let challenge = format!("FREIGEBEN {:08x}", u32::from_be_bytes(nonce));
    if ask(&format!(
        "Nur Status für höchstens {PLAN_STATUS_MAX_SECONDS} Sekunden lokal lesen. Mit „{challenge}“ bestätigen."
    ))? != challenge
    {
        return Err("Freigabe abgebrochen.".into());
    }
    let expires_at = Timestamp::from_second(
        Timestamp::now()
            .as_second()
            .saturating_add(PLAN_STATUS_MAX_SECONDS),
    )
    .map_err(|_| ERROR)?;
    let until = Instant::now() + Duration::from_secs(PLAN_STATUS_MAX_SECONDS.unsigned_abs());
    let grant = Grant {
        session_id,
        workspace: pin.workspace.clone(),
        selection,
        digest: rows.digest,
        alias_key,
        expires_at,
        host_epoch,
    };
    let provider = LocalGrant {
        pin,
        grant,
        origin,
        until,
    };
    if !provider.admitted(&identity, host_epoch) {
        return Err(ERROR.into());
    }
    source
        .host
        .host()
        .install_plan_status(Arc::new(provider))
        .map_err(|_| ERROR)?;
    source.plan_status = true;
    Ok(source)
}
