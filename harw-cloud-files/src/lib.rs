//! Cloud Files publisher. Local administration belongs to the OS account.
#![cfg(target_os = "linux")]

mod boundary;
mod browse;
#[allow(dead_code)] // Called by the host session.
mod change;
mod policy;
pub use browse::{BrowseSession, Publisher};
mod admin;
pub use admin::run_admin;
