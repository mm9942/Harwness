//! `harw-session-store` — append-only session transcript store.
//!
//! Spec: `docs/design/knowledge-surfaces.md` §1.4 and the
//! `harw-session-store` row of `docs/design/crates-inventory.md`.
//!
//! This crate owns **transcripts**: the sequential, replayable record of turns,
//! tool calls and model outputs for a `SessionId`/`ThreadId`. Transcripts are
//! append-only and high-volume; the sanctioned bridge to `harw-knowledge` is
//! *promotion* (a transcript segment distilled into an artifact, with the
//! artifact carrying a `source_session_id` back-reference — never a wholesale
//! copy). This crate does not depend on `harw-knowledge` or `harw-core`.
//!
//! Storage is hand-rolled JSONL: one `<session_id>.jsonl` file per session,
//! appended under an `fs4` advisory lock, with `tempfile` `persist()` atomic
//! rename for full-file rewrites. Time is `jiff::Timestamp`. IDs are reused
//! from `harw-types` (`SessionId`, `ThreadRef`) — never redefined here.
//!
//! A session bound to an isolated part keeps all its files under
//! `<root>/.isolated/<PartId>/`. Path functions still take (root, session id)
//! and resolve that binding themselves ([`session_route`]); listings return
//! ordinary sessions unless a part is requested.
//!
//! Status: record codec, path derivation, replay reader, locked append and
//! atomic rewrite are implemented.

#![forbid(unsafe_code)]

// Intern: die eine Fassung des Eltern-fsync, von allen vier Stores benutzt.
mod durability;

// Test-Fehlertyp (Bible R087/R165/R182): ersetzt panic!/unwrap/expect in Unit-Tests.
#[cfg(test)]
mod test_support;

pub mod approval;
pub mod child_lease;
pub mod dod_verdict;
pub mod error;
pub mod freeze;
pub mod injection;
pub mod job_store;
pub mod lease;
pub mod meta;
pub mod part_chats;
pub mod reader;
pub mod record;
pub mod retention;
pub mod session_route;
pub mod store;
pub mod title_seed;
pub mod trigger;

pub use approval::{ApprovalRecord, ApprovalResolutionRecord, ApprovalStore, DEFAULT_APPROVAL_TTL};
pub use child_lease::{ChildLeaseCompletionRecord, ChildLeaseRecord, ChildLeaseStore};
pub use dod_verdict::{
    ChainBreak, NewVerdict, StoredClassification, StoredResponse, StoredSeverity,
    VerdictChainSummary, VerdictRecord, VerdictRef, VerdictRetentionReport, VerdictStore,
    VerdictStoreError, VerdictStoreResult, genesis_prev_hash, sanitize_rationale,
};
pub use error::{SessionStoreError, SessionStoreResult};
pub use freeze::{Freeze, FreezeResolution, FreezeResolutionOutcome, FreezeStore};
pub use injection::{INJECTION_MARKER, InjectionRecord, is_injection_payload};
pub use job_store::{
    CancelRequest, CancellationTransition, ClaimRequest, CompleteRequest, ExpiredJob, JobApproval,
    JobEventSink, JobLifecycleEvent, JobListQuery, JobPage, JobStore, NoopJobEventSink,
    RenewalRequest, RetryRequest,
};
pub use lease::{
    HolderKind, LEASE_EXT, LEASE_RETRY_WINDOW, LeaseHolder, SessionLease, TranscriptHead, head,
    lease_path, peek_holder,
};
pub use meta::{
    LastOrigin, ProjectRelink, RelinkReport, SESSION_META_VERSION, SessionMeta, TitleSource,
    relink_sessions,
};
pub use reader::TranscriptReader;
pub use record::{RecordKind, SessionPurpose, TranscriptRecord};
pub use session_route::{
    PartId, SessionRouteError, bind_session, list_sessions, part_sessions_root, session_part,
};
pub use store::TranscriptStore;
pub use trigger::{
    TriggerAdmissionClaim, TriggerAdmissionStore, TriggerFence, TriggerKey, TriggerOccurrence,
    TriggerSchedule, TriggerStoreError, TriggerStoreResult,
};
