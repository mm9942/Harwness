//! Sealing, text changes and transfers of Cloud Files v2, shared by host, phone
//! and tools.
//!
//! The seal protects names, paths, content, edits, commands and transfer keys
//! between one device and one host against everything in between. Each end has
//! its own file keys and signs its own [`keys`] card. A [`visit`] is opened
//! once per connection and carries records under separate keys per direction. A
//! [`part`] of a transfer is sealed under a key of that transfer alone. Sizes,
//! times and device identities stay visible to a forwarder. This crate decides
//! no rights.
//!
//! The client's side is the [`client`] for one host and the [`transfer`] engine
//! on top of it. Only the [`store`] touches files, and only in its own private
//! directory. The platform supplies connections, the wrapping of keys, and the
//! sources and sinks of the person's files.

/// Debug output of types that hold keys, identities or content.
macro_rules! hide_content {
    ($($name:ident),+ $(,)?) => {$(
        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(concat!(stringify!($name), "(..)"))
            }
        }
    )+};
}

pub mod change;
#[cfg(unix)]
pub mod client;
// The endpoint envelope exists only on Unix.
#[cfg(unix)]
pub mod keys;
pub mod part;
#[cfg(unix)]
pub mod store;
#[cfg(unix)]
pub mod transfer;
#[cfg(unix)]
pub mod visit;

use aws_lc_rs::hkdf::{HKDF_SHA256, Salt};
use zeroize::Zeroizing;

#[cfg(unix)]
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Milliseconds since 1970 on this device's own clock.
#[cfg(unix)]
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|time| u64::try_from(time.as_millis()).ok())
        .unwrap_or_default()
}

/// HKDF-SHA256. `info` starts with the domain of the key; what follows has a
/// fixed length.
fn derive_key(salt: &[u8; 32], secret: &[u8; 32], info: &[&[u8]]) -> Option<Zeroizing<[u8; 32]>> {
    let mut key = Zeroizing::new([0_u8; 32]);
    Salt::new(HKDF_SHA256, salt)
        .extract(secret)
        .expand(info, HKDF_SHA256)
        .ok()?
        .fill(key.as_mut_slice())
        .ok()?;
    Some(key)
}
