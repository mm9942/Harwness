//! Cooperative hub authority. Role eligibility narrows existing transport and
//! device enrollment policy. The journal stores coordination metadata.

mod machine;
mod store;

pub use machine::*;
pub use store::{HubStore, PrivateJournal, WorkerStore};
