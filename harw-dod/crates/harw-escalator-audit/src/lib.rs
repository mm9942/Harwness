//! Redacted audit publication from the installed Escalator's durable journal.

#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

mod installed;
mod journal;

pub use installed::{AuditPublisher, publish_quiescent};
