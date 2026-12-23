//! Opt-in persistence of a status-only SDK checkpoint. Pairing generations
//! never share browser credentials, tickets, messages or dispatch authority.

use std::{path::PathBuf, time::Instant};

use data_encoding::BASE64URL_NOPAD;
use harw_session_remote::AssistantReceiptRecoveryScope;
use zeroize::Zeroizing;

use super::super::{Capability, Session};
use super::{Binding, Deserialize, Path, Serialize, State, Store, digest, time};
use crate::personal_uia_memory::custody;

const PURPOSE: &str = "web-receipt-v1";
const RETENTION: u64 = 24 * 60 * 60;
const MAX_PENDING: usize = harw_protocol::uia::MAX_PROFILE_ASSISTANTS;
const MAX_SEALED: usize = 36 * 1024;
pub(super) const MAX_PENDING_BYTES: usize = MAX_PENDING * (MAX_SEALED + 512);
const MAX_CHECKPOINT: usize = AssistantReceiptRecoveryScope::MAX_CHECKPOINT_BYTES;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    slot: String,
    policy: String,
    issued: u64,
    ttl: u64,
    sealed: String,
}

impl Pending {
    fn live(&self, now: u64) -> bool {
        now >= self.issued && now - self.issued < self.ttl
    }

    fn scope(&self) -> Result<Vec<u8>, ()> {
        serde_json::to_vec(&(PURPOSE, &self.slot, &self.policy, self.issued, self.ttl))
            .map_err(|_| ())
    }
}

pub(super) fn valid(pending: &[Pending]) -> bool {
    let canonical = |id: &str| {
        id.len() == 64
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    };
    pending.len() <= MAX_PENDING
        && pending.iter().enumerate().all(|(index, row)| {
            canonical(&row.slot)
                && canonical(&row.policy)
                && (1..=RETENTION).contains(&row.ttl)
                && !row.sealed.is_empty()
                && row.sealed.len() <= MAX_SEALED
                && !pending[..index].iter().any(|other| other.slot == row.slot)
        })
}

/// A fresh one-time login to the same enrolled browser origin may carry
/// sealed lookups only. The authenticated Unix and Web callers, selection and
/// current grant are checked again after explicit selection.
pub(super) fn carry(
    previous: Option<State>,
    host: &str,
    origin: &str,
    enrollment: &str,
    now: u64,
) -> Vec<Pending> {
    let Some(previous) = previous.filter(|row| {
        row.version == 1
            && row.binding.alias == host
            && row.binding.origin == origin
            && row.binding.enrollment == enrollment
    }) else {
        return Vec::new();
    };
    previous
        .pending
        .into_iter()
        .filter(|row| row.live(now))
        .collect()
}

pub(in crate::web::assistant) struct Delivery {
    home: PathBuf,
    binding: Binding,
    slot: String,
    policy: String,
    valid_until: Instant,
}

pub(in crate::web::assistant) struct Checkpoint {
    delivery: Delivery,
    claim: String,
}

fn identity(value: impl Serialize) -> Result<String, ()> {
    let encoded = serde_json::to_vec(&value).map_err(|_| ())?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}

impl Delivery {
    pub(in crate::web::assistant) fn selected(
        home: &Path,
        session: &Session,
    ) -> Result<Option<Self>, ()> {
        let Some(grant) = &session.permissions else {
            return Ok(None);
        };
        if !grant.capabilities.contains(&Capability::ReadConversation) {
            return Ok(None);
        }
        let view = session.selection.presentation().ok_or(())?;
        let binding = &session.binding;
        // An advanced epoch may only be used by the SDK's historical lookup.
        // Keep all stable identity fields, including the coordinator key.
        let slot = identity((
            "harw:web-receipt:device:v1",
            &binding.origin,
            &binding.alias,
            &binding.enrollment,
            session.uid,
            session.gid,
            &session.principal,
            &session.tenant,
            &view.instance.key,
            &view.instance.coordinator.node,
            view.instance.coordinator.key_fingerprint,
        ))?;
        let policy = identity((
            "harw:web-receipt:grant:v1",
            &slot,
            &view.definition,
            view.config_revision,
            grant.grant_revision,
            grant.expires_at.to_string(),
        ))?;
        Ok(Some(Self {
            home: home.to_owned(),
            binding: binding.clone(),
            slot,
            policy,
            valid_until: session.grant_until.ok_or(())?,
        }))
    }

    fn current(&self) -> Result<(Store, State, u64), ()> {
        let store = Store::open(&self.home, false)?;
        let state = store.load()?;
        let now = time()?;
        if !state.active(&self.binding, now) || self.valid_until <= Instant::now() {
            return Err(());
        }
        Ok((store, state, now))
    }

    pub(in crate::web::assistant) fn restore(self) -> Result<Option<Checkpoint>, ()> {
        let (store, mut state, now) = self.current()?;
        let count = state.pending.len();
        state
            .pending
            .retain(|row| row.live(now) && (row.slot != self.slot || row.policy == self.policy));
        if state.pending.len() != count {
            store.save(&state)?;
        }
        let Some(row) = state.pending.iter().find(|row| row.slot == self.slot) else {
            return Ok(None);
        };
        Ok(Some(Checkpoint {
            delivery: self,
            claim: digest(&row.sealed),
        }))
    }

    pub(in crate::web::assistant) fn save(self, bytes: &[u8]) -> Result<Checkpoint, ()> {
        if bytes.is_empty() || bytes.len() > MAX_CHECKPOINT {
            return Err(());
        }
        let (store, mut state, now) = self.current()?;
        state.pending.retain(|row| row.live(now));
        if state.pending.len() >= MAX_PENDING
            || state.pending.iter().any(|row| row.slot == self.slot)
        {
            return Err(());
        }
        let ttl = self
            .valid_until
            .saturating_duration_since(Instant::now())
            .as_secs()
            .min(RETENTION);
        if ttl == 0 {
            return Err(());
        }
        let mut row = Pending {
            slot: self.slot.clone(),
            policy: self.policy.clone(),
            issued: now,
            ttl,
            sealed: String::new(),
        };
        let sealed = custody::seal(&store.dir, PURPOSE, &row.scope()?, bytes).map_err(|_| ())?;
        row.sealed = BASE64URL_NOPAD.encode(&sealed);
        let claim = digest(&row.sealed);
        state.pending.push(row);
        store.save(&state)?;
        Ok(Checkpoint {
            delivery: self,
            claim,
        })
    }
}

impl Checkpoint {
    fn matches(&self, row: &Pending) -> bool {
        row.slot == self.delivery.slot
            && row.policy == self.delivery.policy
            && digest(&row.sealed) == self.claim
    }

    pub(in crate::web::assistant) fn read(&self) -> Result<Zeroizing<Vec<u8>>, ()> {
        let (store, state, now) = self.delivery.current()?;
        let row = state
            .pending
            .iter()
            .find(|row| self.matches(row) && row.live(now))
            .ok_or(())?;
        let sealed = BASE64URL_NOPAD
            .decode(row.sealed.as_bytes())
            .map_err(|_| ())?;
        let bytes = custody::open(&store.dir, PURPOSE, &row.scope()?, &sealed).map_err(|_| ())?;
        if bytes.is_empty() || bytes.len() > MAX_CHECKPOINT {
            return Err(());
        }
        Ok(bytes)
    }

    pub(in crate::web::assistant) fn clear(&self) -> Result<(), ()> {
        let (store, mut state, _) = self.delivery.current()?;
        let index = state
            .pending
            .iter()
            .position(|row| self.matches(row))
            .ok_or(())?;
        state.pending.remove(index);
        store.save(&state)
    }
}

#[cfg(test)]
mod tests;
