use serde::{Deserialize, Serialize};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

/// Exact locally reviewed quotas. Both the input and effect boundaries check
/// these values. The maximums protect the Worker even from a bad local file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompileLimits {
    pub source_bytes: u64,
    pub toolchain_bytes: u64,
    pub dependency_bytes: u64,
    pub files_per_bundle: usize,
    pub artifact_bytes: u64,
    pub workspace_bytes: u64,
    pub workspace_inodes: u64,
    pub scratch_bytes: u64,
    pub memory_bytes: u64,
    pub cpu_count: u32,
    pub process_count: u32,
    pub runtime_seconds: u32,
}

impl Default for CompileLimits {
    fn default() -> Self {
        Self {
            source_bytes: 256 * MIB,
            toolchain_bytes: 2 * GIB,
            dependency_bytes: 12 * GIB,
            files_per_bundle: 160_000,
            artifact_bytes: GIB,
            workspace_bytes: 64 * GIB,
            workspace_inodes: 1_000_000,
            scratch_bytes: 512 * MIB,
            memory_bytes: 24 * GIB,
            cpu_count: 8,
            process_count: 1024,
            runtime_seconds: 3600,
        }
    }
}

impl CompileLimits {
    pub(super) fn valid(self) -> bool {
        (1..=4 * GIB).contains(&self.source_bytes)
            && (1..=8 * GIB).contains(&self.toolchain_bytes)
            && self.dependency_bytes <= 48 * GIB
            && (1..=400_000).contains(&self.files_per_bundle)
            && (1..=2 * GIB).contains(&self.artifact_bytes)
            && (1..=128 * GIB).contains(&self.workspace_bytes)
            && (16..=2_000_000).contains(&self.workspace_inodes)
            && (16 * MIB..=8 * GIB).contains(&self.scratch_bytes)
            && (256 * MIB..=128 * GIB).contains(&self.memory_bytes)
            && (1..=64).contains(&self.cpu_count)
            && (4..=8192).contains(&self.process_count)
            && (5..=4 * 3600).contains(&self.runtime_seconds)
            && self.source_bytes
                + self.toolchain_bytes
                + self.dependency_bytes
                + self.artifact_bytes
                <= self.workspace_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compile_limits_cover_large_bundles_and_reject_unbounded_or_impossible_caps() {
        let limits = CompileLimits::default();
        assert!(limits.valid());
        assert!(limits.source_bytes >= 100 * MIB);
        assert!(limits.toolchain_bytes >= 512 * MIB);
        assert!(limits.dependency_bytes >= 2 * GIB);
        assert!(limits.artifact_bytes >= 512 * MIB);
        assert!(limits.files_per_bundle >= 5_000);
        assert!(
            !CompileLimits {
                workspace_bytes: 64 * MIB,
                ..limits
            }
            .valid()
        );
        assert!(
            !CompileLimits {
                memory_bytes: u64::MAX,
                ..limits
            }
            .valid()
        );
        assert!(
            !CompileLimits {
                runtime_seconds: 0,
                ..limits
            }
            .valid()
        );
    }
}
