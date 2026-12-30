//! Narrow platform callback owned by a native authenticated installer. A
//! foreign callback cannot construct a permit, select a binding, request a
//! signer, or read a private key. The only delivered material is the dedicated
//! OS-protected wrapper seed, taken once into native custody and zeroized.
use super::{InstallationWrappingContext, PreparedInstallationWrapper};
use secrecy::{ExposeSecret, SecretBox, SecretVec};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, PartialEq, Eq)]
pub struct WrappingOwnerState {
    pub context: InstallationWrappingContext,
    pub expected_wrap_pin: Option<[u8; 32]>,
}

/// Supplied only by the protected native owner, not exported across UniFFI.
/// `current` must return fresh authenticated owner, OS installation, channel,
/// partition and protected pin state; it must not re-enter this operation.
/// `claim_create` must atomically consume an independent human decision.
pub trait CurrentWrappingOwner: Send + Sync {
    fn current(&self) -> Option<WrappingOwnerState>;
    fn claim_create(&self, context: &InstallationWrappingContext) -> bool;
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WrappingLoad {
    Create,
    Restore,
}

#[derive(Debug, uniffi::Error)]
pub enum EnrollmentWrappingError {
    Unavailable,
}
impl std::fmt::Display for EnrollmentWrappingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Enrollment wrapping unavailable")
    }
}
impl std::error::Error for EnrollmentWrappingError {}
impl From<uniffi::UnexpectedUniFFICallbackError> for EnrollmentWrappingError {
    fn from(_: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Unavailable
    }
}

type Result<T> = std::result::Result<T, EnrollmentWrappingError>;

/// An in-process platform adapter for the exact owner-selected wrapping role.
/// No ambient record names or permissions may be supplied by the platform.
#[uniffi::export(with_foreign)]
pub trait EnrollmentWrappingStorage: Send + Sync {
    fn create_once(&self, permit: Arc<EnrollmentWrappingPermit>) -> Result<()>;
    fn recover(
        &self,
        permit: Arc<EnrollmentWrappingPermit>,
        sink: Arc<EnrollmentWrappingSeedSink>,
    ) -> Result<()>;
}

/// Dynamically current one-operation object, with no public constructor.
#[derive(uniffi::Object)]
pub struct EnrollmentWrappingPermit {
    owner: Arc<dyn CurrentWrappingOwner>,
    expected: WrappingOwnerState,
    binding: String,
    mode: WrappingLoad,
    attempted: AtomicBool,
    claimed: AtomicBool,
    retired: AtomicBool,
}

#[uniffi::export]
impl EnrollmentWrappingPermit {
    pub fn binding(&self) -> String {
        self.binding.clone()
    }
    pub fn current(&self) -> bool {
        !self.retired.load(Ordering::Acquire)
            && self.owner.current().as_ref() == Some(&self.expected)
            && !self.retired.load(Ordering::Acquire)
    }
    pub fn claim_create(&self) -> bool {
        if self.mode != WrappingLoad::Create
            || !self.current()
            || self
                .attempted
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            || !self.owner.claim_create(&self.expected.context)
            || !self.current()
        {
            return false;
        }
        self.claimed.store(true, Ordering::Release);
        true
    }
}

struct Retire(Arc<EnrollmentWrappingPermit>);
impl Drop for Retire {
    fn drop(&mut self) {
        self.0.retired.store(true, Ordering::Release);
    }
}

enum Delivery {
    Waiting,
    Received(SecretBox<[u8]>),
    Closed,
}

/// Receives one exact 32-byte role seed, returns no bytes or signer, and has
/// no public constructor. Duplicates poison the delivery. Late callbacks fail.
#[derive(uniffi::Object)]
pub struct EnrollmentWrappingSeedSink {
    permit: Arc<EnrollmentWrappingPermit>,
    delivery: Mutex<Delivery>,
}
#[uniffi::export]
impl EnrollmentWrappingSeedSink {
    pub fn receive(&self, seed: Vec<u8>) -> Result<()> {
        let seed = SecretVec::new(seed);
        let mut slot = self
            .delivery
            .lock()
            .map_err(|_| EnrollmentWrappingError::Unavailable)?;
        if !matches!(*slot, Delivery::Waiting)
            || seed.expose_secret().len() != 32
            || !self.permit.current()
        {
            *slot = Delivery::Closed;
            return Err(EnrollmentWrappingError::Unavailable);
        }
        *slot = Delivery::Received(SecretBox::new(
            seed.expose_secret().clone().into_boxed_slice(),
        ));
        if !self.permit.current() {
            *slot = Delivery::Closed;
            return Err(EnrollmentWrappingError::Unavailable);
        }
        Ok(())
    }
}
impl EnrollmentWrappingSeedSink {
    fn take(&self) -> Option<SecretBox<[u8]>> {
        match std::mem::replace(&mut *self.delivery.lock().ok()?, Delivery::Closed) {
            Delivery::Received(seed) => Some(seed),
            _ => None,
        }
    }
}

/// The protected native owner explicitly chooses create or restore. There is
/// no fallback from a missing pin, corrupt slot or failed callback to create.
/// For a new wrapper the caller must independently retain the resulting pin
/// before any future restore; for an existing wrapper exact pin is mandatory.
pub fn prepare_platform_wrapping(
    storage: &dyn EnrollmentWrappingStorage,
    owner: Arc<dyn CurrentWrappingOwner>,
    mode: WrappingLoad,
) -> Option<PreparedInstallationWrapper> {
    let expected = owner.current()?;
    match (mode, expected.expected_wrap_pin) {
        (WrappingLoad::Create, None) => {}
        (WrappingLoad::Restore, Some(pin)) if pin != [0; 32] => {}
        _ => return None,
    }
    let permit = Arc::new(EnrollmentWrappingPermit {
        binding: expected.context.binding_hex()?,
        owner,
        expected,
        mode,
        attempted: AtomicBool::new(false),
        claimed: AtomicBool::new(false),
        retired: AtomicBool::new(false),
    });
    let _retire = Retire(permit.clone());
    if !permit.current() {
        return None;
    }
    if mode == WrappingLoad::Create {
        storage.create_once(permit.clone()).ok()?;
        if !permit.claimed.load(Ordering::Acquire) || !permit.current() {
            return None;
        }
    }
    let sink = Arc::new(EnrollmentWrappingSeedSink {
        permit: permit.clone(),
        delivery: Mutex::new(Delivery::Waiting),
    });
    let result = storage.recover(permit.clone(), sink.clone());
    let seed = sink.take()?;
    result.ok()?;
    let live = || permit.current().then(|| permit.expected.context.clone());
    match permit.expected.expected_wrap_pin {
        None => permit.expected.context.prepare_wrapper(seed, live),
        Some(pin) => permit.expected.context.restore_wrapper(seed, pin, live),
    }
}
