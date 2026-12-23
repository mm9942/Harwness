//! Read-only client for the Harw-DoD suite (PL-97 D2).
//!
//! Harw-DoD ("Detect · Orient · Defend") runs as system services
//! (`harw-dod.target`: sentinel, probes, optional Warden). This crate is the
//! one place harw reads it from — the `harw dod` CLI, the `dod` operations
//! and model tools, the TUI and the `security_signals` context source all
//! share it, so they agree on paths, limits and classifications:
//!
//! - [`resolve_export_paths`] — where `findings.jsonl` / `health.json` live
//!   (`[dod] export_dir` → `/var/lib/harw-dod/export` if readable →
//!   `<home>/dod/export`).
//! - [`read_findings_tail`] — bounded tail of the findings export (256 KiB
//!   in total, continuing into the rotated `<path>.1`; 16 KiB lines;
//!   symlinks refused); accepts v1 lines, v2 lines with optional
//!   `schema_version` and `scope`, and v3 lines (PL-100 WP0.12: `instance`,
//!   `seq`, `record_digest`, `dedup_key`, `occurrences`, `first_seen`,
//!   `kind`, `hardness`, `cgroup_kid`, `scope_obfuscated`, an escaped
//!   [`EvidenceCard`]; UUIDv4 `finding_id`), and reports whether older data
//!   was left unread ([`FindingsTail::truncated`]).
//! - [`read_findings_since`] / [`lines_after`] — the lines after a
//!   [`FindingsCursor`] (`instance` + `seq`), with [`FindingsSince::gap`]
//!   when lines in between were rotated away.
//!   [`findings::VerifiedFindingsExport`] skips a damaged line, counts it and
//!   reports it as a gap.
//! - [`read_retained`] — every retained row of a verified export, oldest
//!   first, across all rotated generations, within a byte and a line limit;
//!   [`RetainedHistory::complete`] tells whether older or newer rows are
//!   missing.
//! - [`ExportOrigin`] — the optional origin of a line (sensor, listener
//!   endpoint, process); display evidence, never an identity or a grant.
//! - [`summarize`] / [`FindingsTail::summarize`] — per-rule/per-severity
//!   counts inside a window ending at an injected `now`;
//!   [`FindingsSummary::complete`] is `false` when the counts are lower
//!   bounds.
//! - [`read_health`] — the sentinel health report.
//! - [`read_system_config`] — `/etc/harw-dod/config.toml` through
//!   `harw_dod_config`: valid (profile) / missing / invalid (reason) /
//!   untrusted / unreadable; symlinks never followed.
//! - [`unit_states`] — `systemctl show` for the suite's units; no `systemctl`
//!   ⇒ [`UnitStatus::NotAvailable`]. [`unit_states_for`] asks the same for a
//!   caller-named list.
//! - [`status()`] — one [`DodStatus`] snapshot from a [`DodClientContext`].
//! - [`correlate()`] — jobs ↔ findings by cgroup path-component prefix (E4).
//! - [`ExecutionChainReport`] — the Installed/Configured/Running/Ready
//!   readiness of the job execution chain from plain host, cgroup-root and
//!   DoD facts (E5; pure, see [`chain`]).
//! - [`ServiceReport`] — one row per service with the five independent facts
//!   installed/configured/running/ready/admitted; unread evidence stays
//!   unknown (pure, display only, see [`services`]).
//!
//! # Trust boundary
//! Everything read here is evidence produced from attacker-influenced
//! observations, never an instruction: reads are bounded, symlinks are
//! refused, free text is sanitized. The crate is strictly read-only: it
//! never writes DoD state, never talks to the Warden or any escalation
//! path, and runs exactly one external program (`systemctl show`, bounded
//! in time and output). It has no reader for the sentinel's `FindingSpool`
//! (the full `SecurityEvidence`): the spool is read only by the escalator
//! (PL-100 §3, THREAT-MODEL §1); harw sees the bounded export and its
//! escaped [`EvidenceCard`]s alone.
#![forbid(unsafe_code)]

pub mod chain;
pub mod config;
pub mod correlate;
pub mod cursor;
mod error;
pub mod evidence;
pub mod findings;
mod fsio;
pub mod health;
pub mod history;
pub mod origin;
pub mod paths;
pub mod services;
pub mod status;
pub mod units;

pub use chain::{
    ChainBinary, ChainDod, ChainHost, ChainInputs, ChainItem, ChainLevel, ChainRoot, ChainStage,
    ExecutionChainReport, ProfileCoverage, ServeWorkspace, ServiceState, profile_coverage,
    same_or_below,
};
pub use config::{ActiveProfile, ConfigReport, ProfileScope, read_system_config};
pub use correlate::{
    JobCgroup, JobFindings, JobScope, ScopeCount, correlate, correlate_counts, scope_within,
};
pub use cursor::{FindingsCursor, FindingsSince, lines_after, read_findings_since};
pub use error::DodClientError;
pub use evidence::{EvidenceCard, EvidenceProcess};
pub use findings::{
    DEFAULT_FINDINGS_WINDOW, FindingHardness, FindingKind, FindingLine, FindingsSummary,
    FindingsTail, MAX_LINE_BYTES, MAX_TAIL_BYTES, RuleCount, SeverityCounts, is_finding_id,
    is_uuid_v4, parse_finding_line, read_findings_tail, summarize,
};
pub use health::{
    CoverageState, HealthReport, IpcCounters, LandlockHealth, LandlockOutcome, SensorHealthEntry,
    SensorHealthState, SourceCoverage, read_health,
};
pub use history::{HistoryLimits, RetainedHistory, read_retained};
pub use origin::{ExportOrigin, ListenerOwner, ListenerProtocol, OriginListener, OriginProcess};
pub use paths::{
    ExportPaths, ExportSource, FINDINGS_FILE, HEALTH_FILE, SYSTEM_EXPORT_DIR, resolve_export_paths,
    resolve_export_paths_with,
};
pub use services::{
    FilePresence, OwnerServiceInputs, SERVICE_UNITS, ServiceInputs, ServiceProbe, ServiceReport,
    ServiceRow, ServiceStage, StageFact, StageState,
};
pub use status::{
    DodClientContext, DodStatus, ExportState, InstallState, WardenState, install_state, status,
    warden_state,
};
pub use units::{DOD_UNITS, UnitState, UnitStatus, unit_states, unit_states_for, unit_states_in};
