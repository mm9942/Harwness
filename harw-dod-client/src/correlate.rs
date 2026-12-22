//! Jobs ↔ findings correlation (PL-97 E4).
//!
//! A v2 export line carries `scope`, the cgroup path of the observed actor.
//! A harw job owns the cgroup `R/harw-job-<attempt>`; a finding belongs to
//! a job when its scope is that cgroup or a descendant of it, compared
//! **component by component** — `R/harw-job-1` never matches
//! `R/harw-job-10`. A leading cgroup-v2 mount point (`/sys/fs/cgroup`) is
//! ignored on both sides, so absolute and mount-relative spellings agree.
//! Only a unique job at the deepest matching path gets the finding. If
//! different jobs claim that path, the association stays unknown, even when
//! a parent job also matches. Paths alone cannot prove freshness across
//! reuse of an identical cgroup name. Callers must supply current job paths.
//!
//! [`correlate_counts`] applies the same rules to per-scope counts (the
//! high/critical scopes of `dod.status`), which the TUI job badge uses.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::findings::FindingLine;

/// The conventional cgroup-v2 mount point, stripped before comparing.
pub const CGROUP_MOUNT: &str = "/sys/fs/cgroup";

/// A job as seen by the correlator. Implemented by [`JobScope`]; consumers
/// (e.g. the TUI job rows) can implement it for their own row type.
pub trait JobCgroup {
    /// Stable job id.
    fn job_id(&self) -> &str;
    /// The job's cgroup path, if the runtime placed it in one.
    fn cgroup_path(&self) -> Option<&str>;
    /// Exact observation taken under the executor's delegated root at launch.
    /// Legacy rows cannot acquire matches for versioned kernel observations.
    fn cgroup_observation(&self) -> Option<harw_types::ContentDigest> {
        None
    }
}

/// A minimal owned job description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobScope {
    /// Stable job id.
    pub job_id: String,
    /// The job's cgroup path.
    pub cgroup_path: Option<String>,
}

impl JobCgroup for JobScope {
    fn job_id(&self) -> &str {
        &self.job_id
    }

    fn cgroup_path(&self) -> Option<&str> {
        self.cgroup_path.as_deref()
    }
}

/// The findings attributed to one job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobFindings {
    /// Job id.
    pub job_id: String,
    /// Indices into the `findings` slice passed to [`correlate`], in order.
    pub findings: Vec<usize>,
    /// How many of them are `high` or `critical`.
    pub high_or_critical: u32,
}

/// Attributes legacy findings to jobs by path-component prefix. For records
/// with kernel identity both the exact cgroup and launch observation must match.
///
/// Returns one entry per job with at least one finding, in job order.
/// Findings without `scope` and jobs without a cgroup path are ignored.
#[must_use]
pub fn correlate<J: JobCgroup>(findings: &[FindingLine], jobs: &[J]) -> Vec<JobFindings> {
    let job_components = job_components(jobs);
    let mut hits: Vec<JobFindings> = jobs
        .iter()
        .map(|job| JobFindings {
            job_id: job.job_id().to_owned(),
            findings: Vec::new(),
            high_or_critical: 0,
        })
        .collect();
    for (index, finding) in findings.iter().enumerate() {
        let Some(scope) = finding.scope.as_deref() else {
            continue;
        };
        let best = most_specific_job(&job_components, scope).filter(|index| {
            !finding.requires_scope_identity()
                || finding
                    .scope_identity()
                    .is_some_and(|id| exact_observation(jobs.get(*index), scope, id))
        });
        if let Some(entry) = best.and_then(|job| hits.get_mut(job)) {
            entry.findings.push(index);
            if finding.is_high_or_critical() {
                entry.high_or_critical = entry.high_or_critical.saturating_add(1);
            }
        }
    }
    hits.retain(|entry| !entry.findings.is_empty());
    hits
}

/// A number of findings observed in one scope (e.g. the high/critical
/// findings per scope of a status summary).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeCount {
    /// The cgroup path the findings were attributed to.
    pub scope: String,
    /// Absent only for legacy path-only findings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<harw_types::ContentDigest>,
    /// How many findings carry that scope.
    pub count: u32,
}

/// Attributes per-scope counts to jobs with the same rules as
/// [`correlate`] (path-component prefix, most specific job only).
///
/// Returns `(job id, summed count)` for every job with a non-zero sum, in
/// job order.
#[must_use]
pub fn correlate_counts<J: JobCgroup>(scopes: &[ScopeCount], jobs: &[J]) -> Vec<(String, u32)> {
    let job_components = job_components(jobs);
    let mut sums = vec![0_u32; jobs.len()];
    for entry in scopes {
        if let Some(sum) = most_specific_job(&job_components, &entry.scope)
            .filter(|index| {
                entry
                    .observation
                    .is_none_or(|id| exact_observation(jobs.get(*index), &entry.scope, id))
            })
            .and_then(|job| sums.get_mut(job))
        {
            *sum = sum.saturating_add(entry.count);
        }
    }
    jobs.iter()
        .zip(sums)
        .filter(|(_, sum)| *sum > 0)
        .map(|(job, sum)| (job.job_id().to_owned(), sum))
        .collect()
}

fn exact_observation<J: JobCgroup>(
    job: Option<&J>,
    scope: &str,
    id: harw_types::ContentDigest,
) -> bool {
    job.is_some_and(|job| {
        job.cgroup_observation() == Some(id)
            && job
                .cgroup_path()
                .and_then(components)
                .zip(components(scope))
                .is_some_and(|(path, observed)| !path.is_empty() && path == observed)
    })
}

/// Each normalized path maps to its job's first row, or to `None` if
/// different jobs claim it or a job supplies conflicting launch evidence.
fn job_components<J: JobCgroup>(jobs: &[J]) -> HashMap<Vec<&str>, Option<usize>> {
    let mut rows = HashMap::new();
    let mut paths = HashMap::new();
    let mut ambiguous = HashSet::new();
    for (index, job) in jobs.iter().enumerate() {
        let row = *rows.entry(job.job_id()).or_insert(index);
        let parts = job.cgroup_path().and_then(components);
        if row != index
            && jobs.get(row).is_some_and(|first| {
                first.cgroup_observation() != job.cgroup_observation()
                    || (job.cgroup_observation().is_some()
                        && first.cgroup_path().and_then(components) != parts)
            })
        {
            ambiguous.insert(row);
        }
        let Some(parts) = parts else {
            continue;
        };
        if parts.is_empty() {
            continue;
        }
        paths
            .entry(parts)
            .and_modify(|owner| {
                if *owner != Some(row) {
                    *owner = None;
                }
            })
            .or_insert(Some(row));
    }
    // Keep disputed paths in the map so a parent cannot inherit them.
    for owner in paths.values_mut() {
        if owner.is_some_and(|row| ambiguous.contains(&row)) {
            *owner = None;
        }
    }
    paths
}

/// A scope has at most one prefix at each depth. Resolve ownership only
/// after choosing the deepest prefix, so a tie cannot fall back to a parent.
fn most_specific_job(
    job_components: &HashMap<Vec<&str>, Option<usize>>,
    scope: &str,
) -> Option<usize> {
    let scope = components(scope)?;
    job_components
        .iter()
        .filter(|(parts, _)| scope.starts_with(parts))
        .max_by_key(|(parts, _)| parts.len())
        .and_then(|(_, job)| *job)
}

/// `true` when `scope` is `job_cgroup` or one of its descendants
/// (component-wise, mount point ignored).
#[must_use]
pub fn scope_within(job_cgroup: &str, scope: &str) -> bool {
    match (components(job_cgroup), components(scope)) {
        (Some(job), Some(scope)) => !job.is_empty() && scope.starts_with(&job),
        _ => false,
    }
}

/// Splits a cgroup path into its components, without the mount point.
/// `None` for paths containing `..` (never resolved, never matched).
fn components(path: &str) -> Option<Vec<&str>> {
    let mut parts: Vec<&str> = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.contains(&"..") {
        return None;
    }
    let mount: Vec<&str> = CGROUP_MOUNT.split('/').filter(|p| !p.is_empty()).collect();
    if path.starts_with('/') && parts.starts_with(&mount) {
        parts.drain(..mount.len());
    }
    Some(parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::findings::parse_finding_line;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn finding(id: &str, severity: &str, scope: Option<&str>) -> Result<FindingLine, String> {
        let scope = scope.map_or_else(String::new, |scope| format!(r#","scope":"{scope}""#));
        parse_finding_line(&format!(
            r#"{{"schema_version":2,"finding_id":"{id}","host":"h","rule_id":"r","severity":"{severity}","summary":"s","observed_at":"2026-10-28T10:00:00Z"{scope}}}"#
        ))
        .ok_or_else(|| format!("fixture {id} must parse"))
    }

    fn job(id: &str, cgroup: Option<&str>) -> JobScope {
        JobScope {
            job_id: id.to_owned(),
            cgroup_path: cgroup.map(str::to_owned),
        }
    }

    #[test]
    fn prefix_is_component_wise_never_substring() {
        assert!(scope_within(
            "/harw.slice/harw-job-1",
            "/harw.slice/harw-job-1"
        ));
        assert!(scope_within(
            "/harw.slice/harw-job-1",
            "/harw.slice/harw-job-1/sub/leaf"
        ));
        assert!(!scope_within(
            "/harw.slice/harw-job-1",
            "/harw.slice/harw-job-10"
        ));
        assert!(!scope_within("/harw.slice/harw-job-1", "/harw.slice"));
        assert!(!scope_within("/", "/harw.slice/harw-job-1"));
        assert!(!scope_within(
            "/harw.slice/harw-job-1",
            "/harw.slice/harw-job-1/../harw-job-2"
        ));
        // Mount point and trailing slashes do not matter.
        assert!(scope_within(
            "/sys/fs/cgroup/harw.slice/harw-job-1",
            "/harw.slice/harw-job-1/x"
        ));
        assert!(scope_within(
            "/harw.slice/harw-job-1/",
            "/sys/fs/cgroup/harw.slice/harw-job-1"
        ));
    }

    #[test]
    fn findings_are_attributed_to_the_most_specific_job() -> TestResult {
        let findings = vec![
            finding("f0", "high", Some("/harw.slice/harw-job-1"))?,
            finding("f1", "low", Some("/harw.slice/harw-job-10/child"))?,
            finding(
                "f2",
                "critical",
                Some("/sys/fs/cgroup/harw.slice/harw-job-1/x"),
            )?,
            finding("f3", "high", None)?,
            finding("f4", "medium", Some("/system.slice/sshd.service"))?,
            finding(
                "f5",
                "high",
                Some("/harw.slice/harw-job-2/nested/harw-job-3"),
            )?,
        ];
        let jobs = vec![
            job("job-1", Some("/sys/fs/cgroup/harw.slice/harw-job-1")),
            job("job-10", Some("/harw.slice/harw-job-10")),
            job("job-2", Some("/harw.slice/harw-job-2")),
            job("job-3", Some("/harw.slice/harw-job-2/nested/harw-job-3")),
            job("job-none", None),
        ];
        let hits = correlate(&findings, &jobs);
        assert_eq!(
            hits,
            vec![
                JobFindings {
                    job_id: "job-1".into(),
                    findings: vec![0, 2],
                    high_or_critical: 2
                },
                JobFindings {
                    job_id: "job-10".into(),
                    findings: vec![1],
                    high_or_critical: 0
                },
                JobFindings {
                    job_id: "job-3".into(),
                    findings: vec![5],
                    high_or_critical: 1
                },
            ]
        );
        assert!(correlate::<JobScope>(&findings, &[]).is_empty());
        Ok(())
    }

    fn count(scope: &str, count: u32) -> ScopeCount {
        ScopeCount {
            scope: scope.to_owned(),
            observation: None,
            count,
        }
    }

    #[test]
    fn a_reused_scope_or_unknown_boot_never_falls_back_to_the_path_or_parent() -> TestResult {
        struct RuntimeJob(
            &'static str,
            &'static str,
            Option<harw_types::ContentDigest>,
        );
        impl JobCgroup for RuntimeJob {
            fn job_id(&self) -> &str {
                self.0
            }
            fn cgroup_path(&self) -> Option<&str> {
                Some(self.1)
            }
            fn cgroup_observation(&self) -> Option<harw_types::ContentDigest> {
                self.2
            }
        }
        const SCOPE: &str = "/sys/fs/cgroup/harw.slice/harw-job-e1";
        const BOOT: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";
        let mut line = finding("a", "critical", Some(SCOPE))?;
        line.schema_version = Some(4);
        line.cgroup_kid = Some(123);
        line.scope_boot = Some(BOOT.to_owned());
        line.first_seen = Some(line.observed_at);
        line.record_digest = Some("ab".repeat(32));
        line.dispatch = Some(crate::findings::DispatchOrigin {
            sensor: "probe-bpf-0".to_owned(),
            uid: Some(12),
            loopback: false,
        });
        let observation = line.scope_identity().ok_or("scope")?;
        let jobs = [
            RuntimeJob("parent", "/harw.slice", Some(observation)),
            RuntimeJob("job", "/harw.slice/harw-job-e1", Some(observation)),
        ];
        let hits = correlate(std::slice::from_ref(&line), &jobs);
        assert_eq!(hits.first().map(|hit| hit.job_id.as_str()), Some("job"));
        let mut counts = count(SCOPE, 2);
        counts.observation = Some(observation);
        let parent = std::slice::from_ref(jobs.first().ok_or("parent")?);
        assert!(correlate(std::slice::from_ref(&line), parent).is_empty());
        assert!(correlate_counts(std::slice::from_ref(&counts), parent).is_empty());
        assert_eq!(
            correlate_counts(std::slice::from_ref(&counts), &jobs),
            [("job".to_owned(), 2)]
        );
        for conflict in [
            RuntimeJob("job", SCOPE, None),
            RuntimeJob("job", SCOPE, Some(harw_types::ContentDigest::of(b"other"))),
            RuntimeJob("job", "/other", Some(observation)),
        ] {
            let mut rows = [RuntimeJob("job", SCOPE, Some(observation)), conflict];
            for _ in 0..2 {
                assert!(correlate(std::slice::from_ref(&line), &rows).is_empty());
                assert!(correlate_counts(std::slice::from_ref(&counts), &rows).is_empty());
                rows.reverse();
            }
        }
        line.cgroup_kid = Some(124);
        counts.observation = line.scope_identity();
        assert!(counts.observation.is_some());
        assert!(correlate_counts(&[counts], &jobs).is_empty());
        assert!(correlate(std::slice::from_ref(&line), &jobs).is_empty());
        line.scope_boot = None;
        assert!(correlate(&[line], &jobs).is_empty());
        Ok(())
    }

    #[test]
    fn contested_scope_stays_unknown_in_both_orders_without_parent_fallback() -> TestResult {
        let scope = "/harw.slice/harw-job-1";
        let child = "/sys/fs/cgroup/harw.slice//harw-job-1/./child/";
        let findings = [
            finding("exact", "high", Some(scope))?,
            finding("child", "critical", Some(child))?,
        ];
        let counts = [count(scope, 2), count(child, 3)];
        let mut jobs = [
            job("parent", Some("/harw.slice")),
            job("old", Some(scope)),
            job("new", Some("/sys/fs/cgroup/harw.slice//./harw-job-1/")),
            job("new", Some(scope)),
        ];
        for _ in 0..2 {
            assert!(correlate(&findings, &jobs).is_empty());
            assert!(correlate_counts(&counts, &jobs).is_empty());
            jobs.reverse();
        }
        Ok(())
    }

    #[test]
    fn unique_child_wins_over_contested_parent_and_repeated_rows_count_once() -> TestResult {
        let scope = "/harw.slice/harw-job-1";
        let child = "/harw.slice/harw-job-1/child";
        let findings = [
            finding("first", "high", Some(scope))?,
            finding("second", "critical", Some(scope))?,
            finding("third", "low", Some(child))?,
        ];
        let counts = [count(scope, 2), count(scope, 3), count(child, 1)];
        let mut jobs = [
            job("outer-a", Some("/harw.slice")),
            job("outer-b", Some("/sys/fs/cgroup/harw.slice/")),
            job("inner", Some(scope)),
            job("inner", Some("/sys/fs/cgroup/harw.slice//harw-job-1/.")),
            job("inner", Some(child)),
        ];
        for _ in 0..2 {
            assert_eq!(
                correlate(&findings, &jobs),
                vec![JobFindings {
                    job_id: "inner".into(),
                    findings: vec![0, 1, 2],
                    high_or_critical: 2,
                }]
            );
            assert_eq!(
                correlate_counts(&counts, &jobs),
                vec![("inner".to_owned(), 6)]
            );
            jobs.reverse();
        }
        Ok(())
    }

    #[test]
    fn stale_attempt_and_invalid_paths_do_not_match_current_job() -> TestResult {
        let jobs = [
            job("current", Some("/sys/fs/cgroup/harw.slice/harw-job-j-e1")),
            job("root", Some("/sys/fs/cgroup/.")),
            job("unknown", None),
        ];
        let scopes = [
            "/harw.slice/harw-job-j-e10",
            "/sys/fs/cgroup/harw.slice/harw-job-j-e10/child",
            "/harw.slice/harw-job-j-e1/../harw-job-j-e10",
            "/harw.slice/harw-job-j-e0",
            "/sys/fs/cgroup-other/harw.slice/harw-job-j-e1",
            "/harw.slice/harw-job-j-e1",
        ];
        // A reused kernel id cannot link a different attempt to this job.
        let mut findings = Vec::new();
        for (index, scope) in scopes.iter().enumerate() {
            let line = serde_json::json!({
                "schema_version": 3,
                "finding_id": format!("00000000-0000-4000-8000-{index:012}"),
                "host": "h",
                "rule_id": "r",
                "severity": "high",
                "summary": "s",
                "observed_at": "2026-10-28T10:00:00Z",
                "scope": scope,
                "cgroup_kid": 42,
            });
            findings.push(serde_json::from_value(line)?);
        }
        // A v3 kernel number without a boot identity cannot prove even
        // the exact path. Only the legacy path-only case can match it.
        assert!(correlate(&findings, &jobs).is_empty());
        for line in &mut findings {
            line.cgroup_kid = None;
        }
        assert_eq!(
            correlate(&findings, &jobs),
            vec![JobFindings {
                job_id: "current".into(),
                findings: vec![5],
                high_or_critical: 1,
            }]
        );
        let counts = scopes.map(|scope| count(scope, 1));
        assert_eq!(
            correlate_counts(&counts, &jobs),
            vec![("current".to_owned(), 1)]
        );
        Ok(())
    }

    #[test]
    fn scope_counts_follow_the_same_prefix_rules() {
        let scopes = vec![
            count("/harw.slice/harw-job-1", 2),
            count("/sys/fs/cgroup/harw.slice/harw-job-1/child", 1),
            count("/harw.slice/harw-job-10", 4),
            count("/harw.slice/harw-job-2/nested/harw-job-3/x", 3),
            count("/harw.slice/harw-job-1/../harw-job-2", 9),
            count("/system.slice/sshd.service", 5),
            count("relative/harw-job-1", 0),
        ];
        let jobs = vec![
            job("job-1", Some("/harw.slice/harw-job-1")),
            job("job-2", Some("/harw.slice/harw-job-2")),
            job("job-3", Some("/harw.slice/harw-job-2/nested/harw-job-3")),
            job("job-none", None),
            job("job-root", Some("/")),
        ];
        assert_eq!(
            correlate_counts(&scopes, &jobs),
            vec![("job-1".to_owned(), 3), ("job-3".to_owned(), 3)]
        );
        assert!(correlate_counts::<JobScope>(&scopes, &[]).is_empty());
    }
}
