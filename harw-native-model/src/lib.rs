//! Low-level native model instance. The compiler links a concrete Rust engine
//! (including its Harw operation adapters) into the executable. Embedded and
//! externally loaded immutable weights pass through the same verified package
//! boundary. This library neither owns memory nor schedules jobs, and a model
//! cannot obtain tool, storage or effect authority by declaring an interface.
#![forbid(unsafe_code)]

use harw_digest::ContentDigest;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};

/// The exact weight and typed-interface identities selected by a trusted host
/// or compiler manifest, never taken from an unverified model package.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackagePin {
    pub weights: ContentDigest,
    pub interface: ContentDigest,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    PackageMismatch,
    Busy,
    NotRunning,
    ScopeMismatch,
    Cancelled,
    NotInstalled,
    Disabled,
    Unavailable,
    UnknownAvailability,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}

/// Borrowed verified bytes; only this module constructs the proof. A loader
/// may copy or map the data into its own engine, but no user state is embedded.
pub struct VerifiedPackage<'a> {
    pin: PackagePin,
    weights: &'a [u8],
    interface: &'a [u8],
}
impl<'a> VerifiedPackage<'a> {
    pub fn pin(&self) -> PackagePin {
        self.pin
    }
    pub fn weights(&self) -> &'a [u8] {
        self.weights
    }
    pub fn interface(&self) -> &'a [u8] {
        self.interface
    }
}
#[derive(Clone, Default)]
pub struct Cancellation {
    requested: Arc<AtomicBool>,
    external: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}
impl Cancellation {
    /// A native engine should check this during expensive computation. Even
    /// an engine ignoring it cannot publish a completion after cancellation.
    /// The external probe must only observe the owner's cancellation/deadline,
    /// without I/O, blocking, source access, or granting authority.
    pub fn requested(&self) -> bool {
        if self.latched() {
            return true;
        }
        if self.external.as_ref().is_some_and(|check| check()) {
            self.request();
        }
        self.latched()
    }
    fn latched(&self) -> bool {
        self.requested.load(Ordering::Acquire)
    }
    fn request(&self) {
        self.requested.store(true, Ordering::Release);
    }
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.requested, &other.requested)
    }
}

/// Statically linked implementation of the compiled model's typed request and
/// result. Host-side access rights, evidence and persistence remain at their
/// real existing Harw adapters; this trait is not a permission grant.
pub trait Engine: Send + Sync + 'static {
    type Request;
    type Response;
    fn infer(&self, request: Self::Request, cancel: &Cancellation)
    -> Result<Self::Response, Error>;
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Stopped,
    Starting,
    Ready,
    Running,
    Stopping,
    Faulted,
}

enum Slot<E> {
    Stopped,
    Starting(Cancellation),
    Ready { scope: ContentDigest, pin: PackagePin, engine: E },
    Running(Cancellation),
    Stopping(Cancellation),
}

/// One compiled model instance. The caller runs these blocking entry points
/// on its existing isolated job/runtime worker, not on TUI or renderer threads.
/// The trusted host supplies a scope pin after real authorization; a digest
/// alone is not authorization. Scope equality prevents accidental rebinding,
/// and the actual Harw adapters must revalidate their live admission on use.
pub struct NativeModel<E> {
    slot: Mutex<Slot<E>>,
}
impl<E: Engine> Default for NativeModel<E> {
    fn default() -> Self {
        Self {
            slot: Mutex::new(Slot::Stopped),
        }
    }
}
impl<E: Engine> NativeModel<E> {
    fn lock(&self) -> Result<MutexGuard<'_, Slot<E>>, Error> {
        self.slot.lock().map_err(|_| Error::Unavailable)
    }
    pub fn status(&self) -> Status {
        match self.lock().as_deref() {
            Ok(Slot::Stopped) => Status::Stopped,
            Ok(Slot::Starting(_)) => Status::Starting,
            Ok(Slot::Ready { .. }) => Status::Ready,
            Ok(Slot::Running(_)) => Status::Running,
            Ok(Slot::Stopping(_)) => Status::Stopping,
            Err(_) => Status::Faulted,
        }
    }
    /// Read the actual package identity from the same slot as the engine.
    /// No identity survives stop, a failed load or a restart.
    pub fn ready_package(&self, scope: ContentDigest) -> Result<PackagePin, Error> {
        match &*self.lock()? {
            Slot::Ready { scope: bound, pin, .. } if *bound == scope => Ok(*pin),
            Slot::Ready { .. } => Err(Error::ScopeMismatch),
            _ => Err(Error::NotRunning),
        }
    }

    pub fn start<'package>(
        &self,
        pin: PackagePin,
        interface: &'package [u8],
        weights: &'package [u8],
        scope: ContentDigest,
        load: impl FnOnce(VerifiedPackage<'package>) -> Result<E, Error>,
    ) -> Result<(), Error> {
        let token = Cancellation::default();
        {
            let mut slot = self.lock()?;
            if !matches!(*slot, Slot::Stopped) {
                return Err(Error::Busy);
            }
            *slot = Slot::Starting(token.clone());
        }
        let guard = Phase {
            model: self,
            token,
            armed: true,
        };
        if scope.as_bytes() == &[0; 32] {
            return Err(Error::ScopeMismatch);
        }
        if weights.is_empty()
            || interface.is_empty()
            || ContentDigest::of(weights) != pin.weights
            || ContentDigest::of(interface) != pin.interface
        {
            return Err(Error::PackageMismatch);
        }
        if guard.token.requested() {
            return Err(Error::Cancelled);
        }
        // Never hold the slot mutex across a model load, inference or drop.
        let engine = load(VerifiedPackage {
            pin,
            weights,
            interface,
        })?;
        guard.install(scope, pin, engine)
    }
    pub fn infer(&self, scope: ContentDigest, request: E::Request) -> Result<E::Response, Error> {
        self.infer_checked(scope, None, request, Cancellation::default())
    }

    /// Check the exact package under the same slot lock that claims the
    /// engine. A separate ready_package() read cannot fence a replacement.
    pub fn infer_pinned(
        &self,
        scope: ContentDigest,
        expected: PackagePin,
        request: E::Request,
    ) -> Result<E::Response, Error> {
        self.infer_checked(scope, Some(expected), request, Cancellation::default())
    }

    /// Like the pinned inference boundary, additionally follows the actual
    /// owner's live cancellation/deadline probe. No background polling thread,
    /// and no engine slot is released until the engine actually returns.
    /// The trusted probe is monotonic, non-blocking, and carries no source
    /// data or permission; checked outside the slot mutex.
    pub fn infer_pinned_cancellable(
        &self,
        scope: ContentDigest,
        expected: PackagePin,
        request: E::Request,
        abort: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<E::Response, Error> {
        self.infer_checked(scope, Some(expected), request, Cancellation {
            external: Some(Arc::new(abort)),
            ..Cancellation::default()
        })
    }

    fn infer_checked(
        &self,
        scope: ContentDigest,
        expected: Option<PackagePin>,
        request: E::Request,
        token: Cancellation,
    ) -> Result<E::Response, Error> {
        if token.requested() {
            return Err(Error::Cancelled);
        }
        // Declare the phase before the engine: on unwind Rust drops the
        // engine first, so no restart can overlap its destructor.
        let guard = Phase {
            model: self,
            token: token.clone(),
            armed: true,
        };
        let (pin, engine) = {
            let mut slot = self.lock()?;
            match &*slot {
                Slot::Ready { scope: bound, .. } if *bound != scope => {
                    return Err(Error::ScopeMismatch);
                }
                Slot::Ready { pin, .. } if expected.is_some_and(|p| p != *pin) => {
                    return Err(Error::PackageMismatch);
                }
                Slot::Ready { .. } => {}
                Slot::Stopped => return Err(Error::NotRunning),
                _ => return Err(Error::Busy),
            }
            // Checked above under the same mutex.
            let Slot::Ready { pin, engine, .. } =
                std::mem::replace(&mut *slot, Slot::Running(guard.token.clone()))
            else {
                return Err(Error::Unavailable);
            };
            (pin, engine)
        };
        let result = if token.requested() {
            Err(Error::Cancelled)
        } else {
            engine.infer(request, &guard.token)
        };
        // Probe outside the mutex, including when a native engine ignored it.
        let _ = token.requested();
        let cancelled = guard.complete(scope, pin, engine)?;
        if cancelled || token.requested() {
            Err(Error::Cancelled)
        } else {
            result
        }
    }
    /// Request cancellation of the current inference, keeping the model ready
    /// after the engine has actually returned. The next run gets a new token.
    pub fn cancel(&self) -> Result<(), Error> {
        match &*self.lock()? {
            Slot::Running(token) => {
                token.request();
                Ok(())
            }
            Slot::Stopped | Slot::Ready { .. } => Err(Error::NotRunning),
            _ => Err(Error::Busy),
        }
    }
    /// Stop is idempotent. Running/starting engines drain cooperatively, with
    /// late results discarded. A new start is rejected until resources drop.
    pub fn stop(&self) -> Result<(), Error> {
        let (engine, token) = {
            let mut slot = self.lock()?;
            match &*slot {
                Slot::Stopped | Slot::Stopping(_) => return Ok(()),
                Slot::Starting(token) | Slot::Running(token) => {
                    token.request();
                    let token = token.clone();
                    *slot = Slot::Stopping(token);
                    return Ok(());
                }
                Slot::Ready { .. } => {}
            }
            let token = Cancellation::default();
            token.request();
            let Slot::Ready { engine, .. } =
                std::mem::replace(&mut *slot, Slot::Stopping(token.clone()))
            else {
                return Err(Error::Unavailable);
            };
            (engine, token)
        };
        let guard = Phase {
            model: self,
            token,
            armed: true,
        };
        drop(engine);
        drop(guard);
        Ok(())
    }
}

/// A phase owns its exact cancellation identity. Unwind or a failed load
/// cannot leave the instance in Running/Starting. Engine destruction takes
/// place before clearing the stopping state.
struct Phase<'a, E: Engine> {
    model: &'a NativeModel<E>,
    token: Cancellation,
    armed: bool,
}
impl<E: Engine> Phase<'_, E> {
    fn install(mut self, scope: ContentDigest, pin: PackagePin, engine: E) -> Result<(), Error> {
        let mut slot = self.model.lock()?;
        if matches!(&*slot,Slot::Starting(t) if t.same(&self.token)) && !self.token.requested() {
            *slot = Slot::Ready { scope, pin, engine };
            self.armed = false;
            return Ok(());
        }
        drop(slot);
        drop(engine);
        Err(Error::Cancelled)
    }
    fn complete(mut self, scope: ContentDigest, pin: PackagePin, engine: E) -> Result<bool, Error> {
        let mut slot = self.model.lock()?;
        if matches!(&*slot,Slot::Running(t) if t.same(&self.token)) {
            // Only inspect the atomic latch while holding the slot mutex.
            // Any external probe runs outside this critical section.
            let cancelled = self.token.latched();
            *slot = Slot::Ready { scope, pin, engine };
            self.armed = false;
            return Ok(cancelled);
        }
        drop(slot);
        drop(engine);
        Ok(true)
    }
}
impl<E: Engine> Drop for Phase<'_, E> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut slot) = self.model.lock() {
            if matches!(&*slot,Slot::Starting(t)|Slot::Running(t)|Slot::Stopping(t) if t.same(&self.token))
            {
                *slot = Slot::Stopped;
            }
        }
    }
}
