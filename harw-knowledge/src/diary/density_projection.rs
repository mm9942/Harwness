//! Strict, anonymous, single-day Diary projection for a future local Dream
//! owner. This is a pure boundary: no filesystem, provider, worker, grant,
//! persistence or training operation is performed here. The owner MUST
//! authorize the exact source and independently verify custody before reads.
//! A role string supplied to this function is not authentication.
//!
//! Do not reuse the operator-only reader or Markdown fallback: neither can
//! authorize a local neural consumer. A mixed-origin day is refused as a
//! whole, even if some entries would otherwise qualify. No foreign counts
//! or identifiers, entry text, timestamp or error detail escape in a feature.

use super::{
    DiaryRecord, DiaryTrigger, AGENT_ID_KEY, DATE_KEY, ENTRY_COUNT_KEY, day_key,
    is_day_key, render_entry, validate_agent_id,
};
use crate::artifact::{KnowledgeOrigin, OriginProjectId};
use crate::store::split_frontmatter;
use crate::visibility::{AgentId, AgentRoleRef, VisibilityScope};
use crate::artifact::Frontmatter;

/// Upper bounds for a single source. The host can select lower budgets.
pub const MAX_DIARY_PROJECTION_BYTES: usize = 1_048_576;
pub const MAX_DIARY_FRONTMATTER_BYTES: usize = 16_384;
pub const MAX_DIARY_PROJECTION_ROWS: u16 = 256;

/// The trusted caller's exact selection. All source identifiers stay on the
/// host side. This struct is a selector, not a permission token.
#[derive(Clone, Copy)]
pub struct DiaryDensitySelector<'a> {
    pub agent: &'a AgentId,
    pub date: &'a str,
    pub project: &'a OriginProjectId,
    pub reader_role: &'a AgentRoleRef,
    pub max_rows: u16,
    pub max_bytes_per_file: usize,
}

/// Host-only failure classification. Never encode a refused cohort as an
/// empty day or expose these statuses to an unauthorized caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiaryProjectionError {
    InvalidSelector,
    Unavailable,
    Denied,
    BudgetExceeded,
    Inconsistent,
}

/// Fixed, anonymous aggregate of a fully admitted day. Trigger order:
/// end-of-session, compaction, dream-reflection, manual. Transition rows are
/// previous trigger; columns are next trigger, in append order. Gap buckets:
/// negative (clock/order reversal), zero seconds, 1..59s, 60..3599s, >=3600s.
/// These encode relative order and density, not dates, times or semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiaryDensityFeatures {
    rows: u16,
    triggers: [u16; 4],
    transitions: [[u16; 4]; 4],
    gaps: [u16; 5],
}

impl DiaryDensityFeatures {
    #[must_use]
    pub const fn rows(&self) -> u16 { self.rows }
    #[must_use]
    pub const fn triggers(&self) -> &[u16; 4] { &self.triggers }
    #[must_use]
    pub const fn transitions(&self) -> &[[u16; 4]; 4] { &self.transitions }
    #[must_use]
    pub const fn gaps(&self) -> &[u16; 5] { &self.gaps }
}

const fn trigger_index(trigger: DiaryTrigger) -> usize {
    match trigger {
        DiaryTrigger::EndOfSession => 0,
        DiaryTrigger::Compaction => 1,
        DiaryTrigger::DreamReflection => 2,
        DiaryTrigger::Manual => 3,
    }
}

/// Validate the selector before any host-side source access.
pub fn validate_selector(selector: &DiaryDensitySelector<'_>) -> Result<(), DiaryProjectionError> {
    if validate_agent_id(selector.agent).is_err()
        || !is_day_key(selector.date)
        || selector.date.parse::<jiff::civil::Date>().is_err()
        || selector.reader_role.as_str().trim().is_empty()
        || !(1..=MAX_DIARY_PROJECTION_ROWS).contains(&selector.max_rows)
        || !(1..=MAX_DIARY_PROJECTION_BYTES).contains(&selector.max_bytes_per_file)
    {
        return Err(DiaryProjectionError::InvalidSelector);
    }
    Ok(())
}

/// Validate the day and its explicit visibility before opening its sidecar.
/// The caller still needs source custody and a live, independent grant. This
/// is intentionally not an artifact read or access decision by itself.
pub fn check_admitted_markdown(
    selector: &DiaryDensitySelector<'_>,
    markdown: &[u8],
) -> Result<(), DiaryProjectionError> {
    admitted_markdown(selector, markdown).map(|_| ())
}

fn admitted_markdown<'a>(
    selector: &DiaryDensitySelector<'_>,
    markdown: &'a [u8],
) -> Result<(&'a str, u64), DiaryProjectionError> {
    use DiaryProjectionError as E;
    validate_selector(selector)?;
    if markdown.len() > selector.max_bytes_per_file {
        return Err(E::BudgetExceeded);
    }
    if markdown.is_empty() {
        return Err(E::Unavailable);
    }
    let markdown = std::str::from_utf8(markdown).map_err(|_| E::Inconsistent)?;
    let (yaml, body) = split_frontmatter(markdown).map_err(|_| E::Inconsistent)?;
    if yaml.len() > MAX_DIARY_FRONTMATTER_BYTES {
        return Err(E::BudgetExceeded);
    }
    let front: Frontmatter = serde_norway::from_str(yaml).map_err(|_| E::Inconsistent)?;
    if !matches!(&front.visibility, VisibilityScope::ExplicitlyGranted(roles)
        if roles.contains(selector.reader_role))
    {
        return Err(E::Denied);
    }
    if &front.author_agent_id != selector.agent
        || front.extra.get(AGENT_ID_KEY).and_then(serde_json::Value::as_str)
            != Some(selector.agent.as_str())
        || front.extra.get(DATE_KEY).and_then(serde_json::Value::as_str) != Some(selector.date)
    {
        return Err(E::Inconsistent);
    }
    let count = front.extra.get(ENTRY_COUNT_KEY)
        .and_then(serde_json::Value::as_u64).ok_or(E::Inconsistent)?;
    if count > u64::from(selector.max_rows) {
        return Err(E::BudgetExceeded);
    }
    if count == 0 {
        return Err(E::Inconsistent);
    }
    Ok((body, count))
}

/// Check the bounded canonical Markdown and structured sidecar pair. The
/// caller holds the original source lease, checks it before reading either
/// file, and rechecks it plus both exact byte streams before consumption.
/// This function cannot establish that lease or the filesystem's integrity.
///
/// No self-only, descendant-tree or operator-only artifacts are accepted;
/// this lane requires a positively matched explicit reader role AND an
/// independently admitted local purpose. The frontmatter must identify
/// the exact owner and day, rather than relying on legacy optional fields.
pub fn project_admitted_day(
    selector: &DiaryDensitySelector<'_>,
    markdown: &[u8],
    sidecar: &[u8],
) -> Result<DiaryDensityFeatures, DiaryProjectionError> {
    use DiaryProjectionError as E;
    validate_selector(selector)?;
    if markdown.len() > selector.max_bytes_per_file || sidecar.len() > selector.max_bytes_per_file {
        return Err(E::BudgetExceeded);
    }
    if markdown.is_empty() || sidecar.is_empty() {
        return Err(E::Unavailable);
    }
    let (body, count) = admitted_markdown(selector, markdown)?;
    let structured = std::str::from_utf8(sidecar).map_err(|_| E::Inconsistent)?;
    if !structured.ends_with('\n') {
        return Err(E::Inconsistent);
    }
    let expected_origin = KnowledgeOrigin::Project(selector.project.clone());
    let mut features = DiaryDensityFeatures {
        rows: 0, triggers: [0; 4], transitions: [[0; 4]; 4], gaps: [0; 5],
    };
    let mut remaining = body;
    let mut previous: Option<(usize, i64)> = None;
    for line in structured.lines() {
        if features.rows >= selector.max_rows {
            return Err(E::BudgetExceeded);
        }
        let record: DiaryRecord = serde_json::from_str(line).map_err(|_| E::Inconsistent)?;
        if record.origin != expected_origin {
            return Err(E::Denied);
        }
        if day_key(record.recorded_at) != selector.date {
            return Err(E::Inconsistent);
        }
        // Use the writer's exact renderer; no count-only sidecar trust and
        // no looser legacy fallback. Compare one bounded section at a time.
        let rendered = render_entry(record.recorded_at, record.trigger, &record.origin, &record.text);
        remaining = remaining.strip_prefix(rendered.as_str())
            .and_then(|r| r.strip_prefix('\n')).ok_or(E::Inconsistent)?;
        let index = trigger_index(record.trigger);
        let seconds = record.recorded_at.as_second();
        features.rows += 1;
        features.triggers[index] += 1;
        if let Some((prior, at)) = previous {
            features.transitions[prior][index] += 1;
            let gap = seconds.saturating_sub(at);
            let bucket = match gap {
                ..=-1 => 0,
                0 => 1,
                1..=59 => 2,
                60..=3599 => 3,
                _ => 4,
            };
            features.gaps[bucket] += 1;
        }
        previous = Some((index, seconds));
    }
    if u64::from(features.rows) != count || !remaining.is_empty() {
        return Err(E::Inconsistent);
    }
    Ok(features)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diary::{DiaryEntry, append};
    use crate::store::KnowledgeStore;
    use crate::test_support::{TestError, TestResult};
    use jiff::Timestamp;

    fn temporary_root(label: &str) -> TestResult<std::path::PathBuf> {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_err(crate::test_support::ctx("clock"))?.as_nanos();
        let root = std::env::temp_dir().join(format!("{label}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&root).map_err(crate::test_support::ctx("create fixture"))?;
        Ok(root)
    }

    #[test]
    fn actual_writer_pair_only_emits_relative_counts() -> TestResult {
        let root = temporary_root("diary-density-projection")?;
        let project = OriginProjectId::parse(&"a".repeat(32))
            .ok_or(TestError::Missing("project"))?;
        let store = KnowledgeStore::new(&root)
            .with_write_origin(KnowledgeOrigin::Project(project.clone()));
        let agent = AgentId::new("source-agent");
        let role = AgentRoleRef::new("local-review");
        let date = "2026-12-29";
        let selector = DiaryDensitySelector {
            agent: &agent, date, project: &project, reader_role: &role,
            max_rows: 8, max_bytes_per_file: MAX_DIARY_PROJECTION_BYTES,
        };
        let visibility = VisibilityScope::ExplicitlyGranted(vec![role.clone()]);
        for (at, trigger) in [
            ("2026-12-29T00:00:00Z", DiaryTrigger::EndOfSession),
            ("2026-12-29T00:00:20Z", DiaryTrigger::DreamReflection),
            ("2026-12-29T00:05:00Z", DiaryTrigger::Manual),
            ("2026-12-29T00:04:59Z", DiaryTrigger::Manual),
        ] {
            let at: Timestamp = at.parse().map_err(crate::test_support::ctx("timestamp"))?;
            append(&store, &DiaryEntry {
                agent_id: agent.clone(), recorded_at: at, trigger,
                visibility: visibility.clone(), body: "synthetic text".into(),
            })?;
        }
        let markdown = std::fs::read(store.diary_path(&agent, date))
            .map_err(crate::test_support::ctx("read day"))?;
        let sidecar = std::fs::read(store.diary_log_path(&agent, date))
            .map_err(crate::test_support::ctx("read sidecar"))?;
        let features = project_admitted_day(&selector, &markdown, &sidecar)
            .map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
        assert_eq!(features.rows(), 4);
        assert_eq!(features.triggers(), &[1, 0, 1, 2]);
        assert_eq!(features.gaps(), &[1, 0, 1, 1, 0]);
        assert_eq!(features.transitions(), &[
            [0, 0, 1, 0], [0, 0, 0, 0], [0, 0, 0, 1], [0, 0, 0, 1],
        ]);
        assert_eq!(features.transitions().iter().flatten().copied().sum::<u16>(), 3);
        assert_eq!(features.gaps().iter().copied().sum::<u16>(), 3);

        let alien = AgentRoleRef::new("other-role");
        let other_selector = DiaryDensitySelector { reader_role: &alien, ..selector };
        assert_eq!(project_admitted_day(&other_selector, &markdown, &sidecar), Err(DiaryProjectionError::Denied));
        let tiny = DiaryDensitySelector { max_rows: 1, ..selector };
        assert_eq!(project_admitted_day(&tiny, &markdown, &sidecar), Err(DiaryProjectionError::BudgetExceeded));
        let changed_sidecar = String::from_utf8_lossy(&sidecar).replace("synthetic text", "tampered text");
        assert_eq!(project_admitted_day(&selector, &markdown, changed_sidecar.as_bytes()), Err(DiaryProjectionError::Inconsistent));
        assert_eq!(project_admitted_day(&selector, &markdown, &[]), Err(DiaryProjectionError::Unavailable));
        assert_eq!(project_admitted_day(&selector, &markdown, &sidecar[..sidecar.len()-1]), Err(DiaryProjectionError::Inconsistent));

        // A mixed project/day cannot reveal even an anonymous foreign count.
        let other = OriginProjectId::parse(&"b".repeat(32))
            .ok_or(TestError::Missing("other project"))?;
        let mixed_store = store.clone().with_write_origin(KnowledgeOrigin::Project(other));
        append(&mixed_store, &DiaryEntry {
            agent_id: agent.clone(),
            recorded_at: "2026-12-29T01:00:00Z".parse()
                .map_err(crate::test_support::ctx("mixed timestamp"))?,
            trigger: DiaryTrigger::Manual, visibility, body: "other project".into(),
        })?;
        let mixed_markdown = std::fs::read(store.diary_path(&agent, date))
            .map_err(crate::test_support::ctx("read mixed day"))?;
        let mixed_sidecar = std::fs::read(store.diary_log_path(&agent, date))
            .map_err(crate::test_support::ctx("read mixed sidecar"))?;
        assert_eq!(project_admitted_day(&selector, &mixed_markdown, &mixed_sidecar), Err(DiaryProjectionError::Denied));
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove test fixture"))?;
        Ok(())
    }

    #[test]
    fn exact_owner_and_admitted_role_are_required() -> TestResult {
        let root = temporary_root("diary-density-private")?;
        let project = OriginProjectId::parse(&"a".repeat(32))
            .ok_or(TestError::Missing("project"))?;
        let store = KnowledgeStore::new(&root)
            .with_write_origin(KnowledgeOrigin::Project(project.clone()));
        let role = AgentRoleRef::new("reviewer");
        for (name, visibility) in [
            ("self-only", VisibilityScope::SelfOnly),
            ("operator-only", VisibilityScope::OperatorOnly),
            ("descendant-tree", VisibilityScope::DescendantTree),
            ("explicit", VisibilityScope::ExplicitlyGranted(vec![role.clone()])),
        ] {
            let agent = AgentId::new(name);
            let date = "2026-12-29";
            append(&store, &DiaryEntry {
                agent_id: agent.clone(),
                recorded_at: "2026-12-29T00:00:00Z".parse()
                    .map_err(crate::test_support::ctx("timestamp"))?,
                trigger: DiaryTrigger::Manual, visibility, body: "synthetic".into(),
            })?;
            let selector = DiaryDensitySelector {
                agent: &agent, date, project: &project, reader_role: &role,
                max_rows: 1, max_bytes_per_file: MAX_DIARY_PROJECTION_BYTES,
            };
            let markdown = std::fs::read(store.diary_path(&agent, date))
                .map_err(crate::test_support::ctx("read day"))?;
            let sidecar = std::fs::read(store.diary_log_path(&agent, date))
                .map_err(crate::test_support::ctx("read sidecar"))?;
            let result = project_admitted_day(&selector, &markdown, &sidecar);
            if name == "explicit" {
                let features = result.map_err(|e| TestError::Unexpected(format!("{e:?}")))?;
                assert_eq!(features.rows(), 1);
                assert_eq!(features.gaps(), &[0; 5]);
                let other = AgentId::new("wrong-owner");
                let selector = DiaryDensitySelector { agent: &other, ..selector };
                assert_eq!(project_admitted_day(&selector, &markdown, &sidecar), Err(DiaryProjectionError::Inconsistent));
            } else {
                assert_eq!(result, Err(DiaryProjectionError::Denied));
            }
        }
        std::fs::remove_dir_all(root).map_err(crate::test_support::ctx("remove test fixture"))?;
        Ok(())
    }
}
