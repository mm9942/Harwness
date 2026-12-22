//! Two distinct locks. The controller owns the lifetime lease. CLI reviews
//! and transition checks briefly own the mailbox lock on the same inode.
use super::*;
use harw_fsutil::{AtomicWriteOptions, AtomicWriteOutcome, write_atomic_at_with_outcome};
use std::fs::TryLockError;

const CONTROL: &str = "operator-v1.json";
const MUTEX: &str = "operator-v1.lock";
const OWNER: &str = "operator-v1.owner";
const SIZE: u64 = 8192;

pub(super) struct Directory(pub(super) PrivateDirectory);

pub(in crate::onion_rollover) struct Lease<'a> {
    dir: &'a Directory,
    mutex: File,
    previous: State,
    pub(super) state: State,
}

impl Directory {
    fn file(&self, name: &str, create: bool) -> Result<File> {
        self.0.still_owned()?;
        let file = open_beneath(
            self.0.dir.as_fd(),
            Path::new(name),
            OpenMode {
                create,
                ..OpenMode::read_write()
            },
        )
        .map_err(|_| "operator lock unavailable")?;
        self.0.require_file(&file)?;
        Ok(file)
    }

    pub(super) fn acquire(&self) -> Result<File> {
        let owner = self.file(OWNER, true)?;
        owner
            .try_lock()
            .map_err(|_| "operator directory already has a controller")?;
        Ok(owner)
    }

    fn exclusive(&self, create: bool) -> Result<File> {
        let mutex = self.file(MUTEX, create)?;
        mutex
            .lock()
            .map_err(|_| "operator transition lock unavailable")?;
        if !self.0.same_file(MUTEX, &mutex)? {
            return Err("operator transition lock changed");
        }
        Ok(mutex)
    }

    fn read(&self) -> Result<Option<State>> {
        let Some(file) = self.0.file(CONTROL)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.take(SIZE + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "operator state unavailable")?;
        if bytes.len() as u64 > SIZE {
            return Err("operator state oversized");
        }
        let state: State = serde_json::from_slice(&bytes).map_err(|_| "operator state invalid")?;
        if state.version != VERSION
            || state.seq == 0
            || state.generation <= 1
            || state.additional.0 == u16::MAX
            || state.additional.1 > state.additional.0
            || state.additional.2 > state.additional.1
        {
            return Err("operator state incompatible");
        }
        Ok(Some(state))
    }

    fn write(&self, state: &mut State, mutex: &File) -> Result<()> {
        self.0.still_owned()?;
        if !self.0.same_file(MUTEX, mutex)? {
            return Err("operator lock changed");
        }
        state.seq = state
            .seq
            .checked_add(1)
            .ok_or("operator sequence exhausted")?;
        let bytes = serde_json::to_vec(state).map_err(|_| "operator state unavailable")?;
        if bytes.len() as u64 > SIZE {
            return Err("operator state oversized");
        }
        match write_atomic_at_with_outcome(
            self.0.dir.as_fd(),
            OsStr::new(CONTROL),
            &bytes,
            AtomicWriteOptions::private(),
        ) {
            Ok(AtomicWriteOutcome::Committed) => Ok(()),
            _ => Err("operator state durability uncertain"),
        }
    }

    pub(super) fn initialize(&self, mut next: State) -> Result<()> {
        let lock = self.exclusive(true)?;
        if let Some(mut old) = self.read()? {
            if !old.same_deployment(&next) || old.emergency || old.generation > next.generation {
                return Err("operator directory belongs to another or withdrawn deployment");
            }
            // A crash after the journal CAS can leave even the pre-Commit
            // phase in the mailbox. Resume that plan before replacing it.
            if old.generation < next.generation
                && old.generation == next.active_generation
                && (old.phase != Phase::Retired || !old.retirement_ready(now_ms()?))
            {
                return Err("resume the committed operator plan before scheduling its successor");
            }
            next.seq = old.seq;
            next.paused = old.paused;
            if old.generation == next.generation {
                next.forced_retirement = old.forced_retirement
                    && old.plan == next.plan
                    && old.active_generation == next.active_generation
                    && old.checkpoint == next.checkpoint;
                if old.phase == Phase::Scheduled
                    && old.plan == next.plan
                    && old.checkpoint == next.checkpoint
                    && !old.abort_requested
                    && next.phase == Phase::Ready
                {
                    next.phase = Phase::Scheduled;
                    next.not_before_ms = old.not_before_ms;
                }
            }
        }
        self.write(&mut next, &lock)
    }

    pub(super) fn lock(&self) -> Result<Lease<'_>> {
        let mutex = self.exclusive(false)?;
        let state = self.read()?.ok_or("operator state is absent")?;
        Ok(Lease {
            dir: self,
            mutex,
            previous: state.clone(),
            state,
        })
    }

    pub(super) fn online(&self) -> Result<bool> {
        let owner = self.file(OWNER, false)?;
        match owner.try_lock_shared() {
            Err(TryLockError::WouldBlock) => self.0.same_file(OWNER, &owner),
            Err(TryLockError::Error(_)) => Err("operator lease unavailable"),
            Ok(()) => Ok(false),
        }
    }
}

impl Lease<'_> {
    pub(super) fn snapshot(&self) -> State {
        self.previous.clone()
    }

    pub(super) fn save(&mut self) -> Result<()> {
        if self.dir.read()?.as_ref() != Some(&self.previous) {
            return Err("operator review changed concurrently");
        }
        self.dir.write(&mut self.state, &self.mutex)?;
        self.previous = self.state.clone();
        Ok(())
    }

    pub(in crate::onion_rollover) fn committed(mut self, view: &View) -> Result<()> {
        self.state.observe(view);
        if self.state.generation != view.active.generation || self.state.drain_until_ms.is_none() {
            return Err("operator commit does not match the authorized generation");
        }
        self.state.commit_requested = false;
        self.state.phase = Phase::Draining;
        self.save()
    }
}

impl Operator {
    pub(super) fn lock(&self) -> Result<Lease<'_>> {
        let guard = self.directory.lock()?;
        if guard.state.boot != self.boot || !self.directory.0.same_file(OWNER, &self.lease)? {
            return Err("operator lease lost");
        }
        Ok(guard)
    }
}
