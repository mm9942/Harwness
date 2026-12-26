#![forbid(unsafe_code)]
//! Local review only. Neither manifest nor receipt authenticates a caller.
pub mod private_job;
pub mod translation;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    Browser,
    Reader,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Preview,
    TranslationJob,
    Translate,
    Context,
    Chat,
    Execute,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Version,
    Unsupported,
    Invalid,
    Denied,
    Busy,
    Conflict,
    Stale,
    Revoked,
    Unknown,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Pending,
    Cancelled,
    Reviewed,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub operation: u64,
    pub revision: u64,
    pub status: Status,
}
pub struct Manifest {
    pub major: u16,
    pub dialect: Dialect,
    pub required: Operation,
}
/// Local opaque IDs, never package authentication or an actual URL/path.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SourceRef {
    pub dialect: Dialect,
    pub document: u64,
    pub revision: u64,
}
#[derive(Clone, PartialEq, Eq)]
pub struct TextSlot {
    pub id: u64,
    pub text: String,
}
#[derive(PartialEq, Eq)]
pub struct Snapshot {
    pub source: SourceRef,
    pub slots: Vec<TextSlot>,
}

pub trait AppAdapter {
    fn approved_snapshot(&self) -> Result<Snapshot, Error>;
}
struct State {
    source: SourceRef,
    revoked: bool,
    pending: Option<(u64, Snapshot)>,
    receipts: BTreeMap<u64, Receipt>,
}
type Shared = Arc<Mutex<State>>;
pub struct AppAdapterHost(Shared);
#[derive(Clone)]
pub struct AppAdapterClient(Shared);
pub struct Builder(SourceRef);

fn active(state: &Shared) -> Result<MutexGuard<'_, State>, Error> {
    let s = state.lock().map_err(|_| Error::Revoked)?;
    if s.revoked {
        return Err(Error::Revoked);
    }
    Ok(s)
}
impl AppAdapterHost {
    pub fn builder(source: SourceRef) -> Builder {
        Builder(source)
    }
    pub fn preview(&self, id: u64) -> Result<Vec<TextSlot>, Error> {
        let s = active(&self.0)?;
        match &s.pending {
            Some((n, p)) if *n == id => Ok(p.slots.clone()),
            _ => Err(Error::Unknown),
        }
    }
    /// Only the trusted local owner can complete review. No publication.
    pub fn review(&self, id: u64, current: SourceRef) -> Result<Receipt, Error> {
        let mut s = active(&self.0)?;
        if current != s.source {
            return Err(Error::Stale);
        }
        s.finish(id, Status::Reviewed)
    }
    pub fn revoke(&self) {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        s.revoked = true;
        s.pending = None;
        s.receipts.clear();
    }
}
impl Drop for AppAdapterHost {
    fn drop(&mut self) {
        self.revoke()
    }
}
impl Builder {
    /// Explicit local opt-in. Caller remains responsible for real consent.
    pub fn register_local(
        self,
        m: Manifest,
        approved: bool,
    ) -> Result<(AppAdapterHost, AppAdapterClient), Error> {
        if m.major != 1 {
            return Err(Error::Version);
        }
        if m.required != Operation::Preview {
            return Err(Error::Unsupported);
        }
        if !approved || m.dialect != self.0.dialect {
            return Err(Error::Denied);
        }
        if self.0.document == 0 || self.0.revision == 0 {
            return Err(Error::Invalid);
        }
        let state = Arc::new(Mutex::new(State {
            source: self.0,
            revoked: false,
            pending: None,
            receipts: BTreeMap::new(),
        }));
        Ok((AppAdapterHost(state.clone()), AppAdapterClient(state)))
    }
}
impl State {
    fn finish(&mut self, id: u64, status: Status) -> Result<Receipt, Error> {
        let r = self.receipts.get_mut(&id).ok_or(Error::Unknown)?;
        if r.status == status {
            return Ok(*r);
        }
        if r.status != Status::Pending {
            return Err(Error::Conflict);
        }
        r.status = status;
        self.pending = None;
        Ok(*r)
    }
}
impl AppAdapterClient {
    pub fn start(&self, id: u64, snapshot: Snapshot) -> Result<Receipt, Error> {
        let mut s = active(&self.0)?;
        if snapshot.source != s.source {
            return Err(Error::Stale);
        }
        if id == 0 || snapshot.slots.is_empty() || snapshot.slots.len() > 64 {
            return Err(Error::Invalid);
        }
        let mut bytes = 0;
        for (i, x) in snapshot.slots.iter().enumerate() {
            if x.id == 0
                || x.text.len() > 4096
                || x.text.trim().is_empty()
                || snapshot.slots[..i].iter().any(|y| y.id == x.id)
            {
                return Err(Error::Invalid);
            }
            bytes += x.text.len();
        }
        if bytes > 32768 {
            return Err(Error::Invalid);
        }
        if let Some(r) = s.receipts.get(&id) {
            return match &s.pending {
                Some((n, p)) if *n == id && *p == snapshot => Ok(*r),
                _ => Err(Error::Conflict),
            };
        }
        if s.pending.is_some() || s.receipts.len() >= 128 {
            return Err(Error::Busy);
        }
        let r = Receipt {
            operation: id,
            revision: s.source.revision,
            status: Status::Pending,
        };
        s.pending = Some((id, snapshot));
        s.receipts.insert(id, r);
        Ok(r)
    }
    pub fn observe(&self, id: u64) -> Result<Receipt, Error> {
        active(&self.0)?
            .receipts
            .get(&id)
            .copied()
            .ok_or(Error::Unknown)
    }
    pub fn cancel(&self, id: u64) -> Result<Receipt, Error> {
        active(&self.0)?.finish(id, Status::Cancelled)
    }
}
