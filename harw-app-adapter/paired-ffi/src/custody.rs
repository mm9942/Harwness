//! Local non-replay and receipt custody, independent of server accounting.
//! The native enrollment owner supplies an isolated directory and wrapper.
//! Never restore a rollback without reconciling against the owner first.
use super::*;
use harw_job_store::{RecordStore, StoreError, StoreRecord};
use harw_secrets::{CryptoPolicy, DekWrapper, SecretId, SecretRecord, envelope};
use secrecy::{ExposeSecret, SecretVec};
use serde::{Serialize, Deserialize};
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Serialize, Deserialize)]
struct Row { id: String, sealed: SecretRecord }
impl StoreRecord for Row {
    fn record_id(&self) -> &str { &self.id }
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Identity {
    owner: [u8; 32],
    operation: String,
    kind: u8,
    // Kept inside the encrypted identity and outside the record locator.
    // Rebinding a slot must never create a second spendable operation.
    #[serde(default)]
    slot: Option<u64>,
    #[serde(default)]
    page: Option<harw_protocol::app_adapter::page::PageProjection>,
    binding: [u8; 32],
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    identity: Identity,
    pub(super) sent: bool,
    // Independent, one-use attachment to this approved page. Never use the
    // ordinary submission bit to infer memory rights or to re-arm a claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    series_claimed: Option<bool>,
    #[serde(default)]
    pub(super) turn: Option<[u8; 32]>,
    pub(super) revision: u64,
    pub(super) last_control: Option<u64>,
    pub(super) commitment: Option<(u64, [u8; 32])>,
}
pub(super) struct Vault {
    store: RecordStore<Row>,
    keys: Arc<dyn DekWrapper + Send + Sync>,
    identity: Identity,
    id: String,
}
struct Lost;
impl From<StoreError> for Lost {
    fn from(_: StoreError) -> Self { Lost }
}

impl Vault {
    pub(super) fn open(root: &Path, keys: Arc<dyn DekWrapper + Send + Sync>,
        owner: [u8; 32], operation: String, binding: [u8; 32], kind: u8,
        slot: Option<u64>, page: Option<harw_protocol::app_adapter::page::PageProjection>,
        fresh: bool, grant: &dyn CurrentGrant) -> Option<Self> {
        if !grant.current() || owner == [0; 32] || binding == [0; 32]
            || operation.is_empty() || operation.len() > 512 { return None; }
        // Deliberately independent of grant epoch/binding: a changed grant
        // cannot reset a previously consumed operation.
        let mut h = Sha256::new();
        h.update(b"app-intent-v1");
        h.update(owner);
        h.update([kind]);
        h.update(operation.as_bytes());
        let id = format!("{:x}", h.finalize());
        let identity = Identity { owner, operation, binding, kind, slot, page };
        let store = if fresh {
            RecordStore::create_ambient(root).ok()?
        } else {
            RecordStore::open_existing_ambient(root).ok()??
        };
        let this = Self { store, keys, id, identity };
        if fresh {
            let state = State { identity: this.identity.clone(), sent: false, series_claimed: None, turn: None,
                revision: 0, last_control: None, commitment: None };
            this.store.create_once(&this.seal(&state)?).ok()?;
        }
        this.read()?;
        grant.current().then_some(this)
    }

    fn seal(&self, s: &State) -> Option<Row> {
        let bytes = SecretVec::new(serde_json::to_vec(s).ok()?);
        let sealed = envelope::seal_v3(self.keys.as_ref(), &CryptoPolicy::strongest(),
            SecretId::new(), bytes.expose_secret()).ok()?;
        Some(Row { id: self.id.clone(), sealed })
    }
    fn decode(&self, row: &Row) -> Option<State> {
        if row.id != self.id { return None; }
        let plaintext = envelope::open_v3(self.keys.as_ref(), &row.sealed).ok()?;
        let s: State = serde_json::from_slice(plaintext.expose_secret()).ok()?;
        (s.identity == self.identity).then_some(s)
    }
    pub(super) fn page(&self) -> Option<&harw_protocol::app_adapter::page::PageProjection> {
        self.identity.page.as_ref()
    }
    pub(super) fn slot(&self) -> Option<u64> { self.identity.slot }
    pub(super) fn read(&self) -> Option<State> {
        self.decode(&self.store.load(&self.id).ok()?)
    }
    pub(super) fn change(&self, grant: &dyn CurrentGrant,
        apply: impl FnOnce(&mut State) -> bool) -> bool {
        if !grant.current() { return false; }
        self.store.update_locked_checked(&self.id, |row| -> Result<(), Lost> {
            let mut s = self.decode(row).ok_or(Lost)?;
            if !apply(&mut s) { return Err(Lost); }
            *row = self.seal(&s).ok_or(Lost)?;
            Ok(())
        }, || grant.current().then_some(()).ok_or(Lost)).is_ok() && grant.current()
    }
    #[cfg(feature = "companion")]
    pub(super) fn claim_series(&self, grant: &dyn CurrentGrant) -> bool {
        self.change(grant, State::claim_series)
    }

    pub(super) fn consume(&self, grant: &dyn CurrentGrant) -> bool {
        self.change(grant, |s| {
            if s.sent || s.revision != 0 || s.commitment.is_some() { return false; }
            s.sent = true;
            true
        })
    }
}

#[cfg(feature = "companion")]
impl State {
    fn claim_series(&mut self) -> bool {
        if self.identity.kind != 1 || self.identity.slot.is_some()
            || !self.identity.page.as_ref().is_some_and(|p| p.valid())
            || self.series_claimed.is_some() || self.last_control.is_some()
            || self.commitment.is_some() || self.revision != 0 || self.sent
        {
            return false;
        }
        self.series_claimed = Some(true);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "companion")]
    #[test]
    fn series_claim_is_single_use_even_after_reopen_and_never_submits() {
        let page = harw_protocol::app_adapter::page::PageProjection {
            document: 1, revision: 2, slot_ids: vec![3], originals: [4;32],
            manifest: [5;32], source_hash: [6;32], protected_group: [7;32],
            input: [8;32], projection: [9;32], route: [10;32],
        };
        let mut state = State {
            identity: Identity { owner: [1;32], operation: "fixture".into(), kind: 1,
                slot: None, page: None, binding: [2;32] },
            sent: false, series_claimed: None, turn: None, revision: 0, last_control: None,
            commitment: None,
        };
        assert!(!state.claim_series());
        state.identity.page = Some(page);
        let old = serde_json::to_vec(&state).unwrap();
        let mut fresh: State = serde_json::from_slice(&old).unwrap();
        assert!(fresh.claim_series());
        assert!(!fresh.sent && !fresh.claim_series());
        let mut reopened: State = serde_json::from_slice(&serde_json::to_vec(&fresh).unwrap()).unwrap();
        assert!(!reopened.claim_series() && !reopened.sent);
        state.sent = true;
        assert!(!state.claim_series());
    }

    #[test]
    fn encrypted_identity_cannot_promote_an_old_or_different_slot() {
        let expected = Identity {
            owner: [1; 32], operation: "fixture".into(), kind: 1,
            slot: Some(4), page: None, binding: [2; 32],
        };
        let mut prior = serde_json::to_value(&expected).unwrap();
        prior.as_object_mut().unwrap().remove("slot");
        let old: Identity = serde_json::from_value(prior).unwrap();
        assert!(old.slot.is_none());
        assert!(old != expected);
        let different = Identity { slot: Some(3), ..expected.clone() };
        assert!(different != expected);
        let exact: Identity = serde_json::from_slice(&serde_json::to_vec(&expected).unwrap()).unwrap();
        assert!(exact == expected);
    }
}
