//! Who a finding is attributed to, as far as the server could verify it.
//! Attribution describes the observation. It grants no control over a live
//! process or cgroup and does not link a session, terminal or work item.

use super::{Deserialize, Serialize, digest_hex, label};

/// Present when the server checked the attribution of a verified record.
/// Each field is then either verified or explicitly unknown (`null`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingAttribution {
    /// uid the whole trigger set agrees on. Zero is root, not unknown.
    #[serde(default)]
    pub uid: Option<u32>,
    #[serde(default)]
    pub process: Option<FindingProcess>,
    #[serde(default)]
    pub cgroup: Option<FindingCgroup>,
}

/// The acting process at the observation. The kernel reuses process ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingProcess {
    pub pid: u32,
    /// Escaped kernel command name, chosen by the observed process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comm: Option<String>,
    /// Start of the process in nanoseconds since boot. Absent from an older host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_boottime_ns: Option<u64>,
}

/// A cgroup bound to its boot. The path itself is never carried.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingCgroup {
    pub kernel_id: u64,
    /// Commitment to boot, absolute scope and kernel id, comparable with
    /// the target of a live containment observation.
    pub target_digest: String,
}

impl FindingAttribution {
    /// A process is only verified together with its uid and cgroup.
    pub(super) fn valid(&self, scope_obfuscated: bool) -> bool {
        self.cgroup.as_ref().is_none_or(|cgroup| {
            !scope_obfuscated && cgroup.kernel_id > 0 && digest_hex(&cgroup.target_digest)
        }) && self.process.as_ref().is_none_or(|process| {
            process.pid > 0
                && process.comm.as_deref().is_none_or(label)
                && process.start_boottime_ns != Some(0)
                && self.uid.is_some()
                && self.cgroup.is_some()
        })
    }
}
