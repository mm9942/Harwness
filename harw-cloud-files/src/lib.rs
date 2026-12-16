//! Read-only Cloud Files publisher. Local administration belongs to the OS account.
#![cfg(target_os = "linux")]

mod boundary;
mod browse;
mod policy;
pub use browse::{BrowseSession, Publisher};
mod admin;
pub use admin::run_admin;
