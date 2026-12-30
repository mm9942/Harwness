//! Read an already released deps.locked overview in its owning crate.
//! No cache lookup, filesystem read, dependency installation or arbitrary
//! data channel. Keep this result scoped to the input lockfile revision.

use crate::locked_tool::{LockedOverview, MAX_LOCKED_ENTRIES};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LockEvidence {
    /// Numeric release only. This is a lockfile pin, never a runtime version.
    Release([u64; 3]),
    OtherVersion,
    MultipleEntries,
    AbsentFromCompleteExternalList,
    Incomplete,
}

/// Do not silently strip prerelease/build metadata or emit untrusted text.
fn numeric_release(version: &str) -> Option<[u64; 3]> {
    if version.len() > 62 {
        return None;
    }
    let mut parts = version.split('.');
    let mut result = [0; 3];
    for slot in &mut result {
        let part = parts.next()?;
        if part.is_empty()
            || (part.len() > 1 && part.starts_with('0'))
            || !part.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        *slot = part.parse().ok()?;
    }
    parts.next().is_none().then_some(result)
}

pub(crate) fn external_lock_evidence(overview: &LockedOverview, exact_name: &str) -> LockEvidence {
    if exact_name.trim().is_empty()
        || overview.truncated
        || overview.total_external != overview.packages.len()
        || overview.packages.len() > MAX_LOCKED_ENTRIES
    {
        return LockEvidence::Incomplete;
    }
    let mut entries = overview.packages.iter().filter(|entry| entry.name == exact_name);
    let Some(entry) = entries.next() else {
        return LockEvidence::AbsentFromCompleteExternalList;
    };
    if entries.next().is_some() {
        return LockEvidence::MultipleEntries;
    }
    numeric_release(&entry.version).map_or(LockEvidence::OtherVersion, LockEvidence::Release)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LockedSummary;

    #[test]
    fn evidence_never_selects_an_arbitrary_version() {
        let package = LockedSummary { name: "sample".into(), version: "1.2.3".into() };
        let mut overview = LockedOverview {
            total_external: 1,
            truncated: false,
            packages: vec![package.clone()],
        };
        assert_eq!(external_lock_evidence(&overview, "sample"), LockEvidence::Release([1, 2, 3]));
        assert_eq!(
            external_lock_evidence(&overview, "other"),
            LockEvidence::AbsentFromCompleteExternalList
        );
        overview.truncated = true;
        assert_eq!(external_lock_evidence(&overview, "other"), LockEvidence::Incomplete);
        overview.truncated = false;
        overview.total_external = 2;
        assert_eq!(external_lock_evidence(&overview, "sample"), LockEvidence::Incomplete);
        overview.packages.push(package);
        assert_eq!(external_lock_evidence(&overview, "sample"), LockEvidence::MultipleEntries);
        for value in ["1.02.3", "1.2", "1.2.3-beta", "1.2.3+local", "1.2.3.4"] {
            assert_eq!(numeric_release(value), None);
        }
    }
}
