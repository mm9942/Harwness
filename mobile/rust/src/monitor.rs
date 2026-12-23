//! What one connected host is running now, for the monitor page of the app.
//!
//! One read-only, bounded projection over the session list and the `overview`
//! feature. The first message of a session and the title and summary of a job
//! can hold chat text. They are used here at most to drop a row and never leave
//! this file. Nothing is logged.

use std::collections::HashSet;

use crate::{
    MobileCore, MobileError, MobileSessionPage, MobileSessionPurpose, MobileSessionRow,
    MobileSessionState, OverviewJob, OverviewJobs,
};

const SESSION_PAGE: u32 = 50;
const SESSION_PAGES: usize = 2;
const JOB_LIMIT: u32 = 200;
/// Only work that is not finished.
const JOB_STATES: [&str; 3] = ["queued", "running", "blocked"];

/// One ordinary chat of the host.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MonitorSession {
    pub session_id: String,
    pub title: Option<String>,
    pub state: MobileSessionState,
    /// Unix milliseconds. None means the time is unknown.
    pub updated_ms: Option<u64>,
    pub model: Option<String>,
}

/// One unfinished job, without its title and summary.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MonitorJob {
    pub work_id: String,
    pub kind: String,
    /// `queued|running|blocked`.
    pub state: String,
    pub session_id: Option<String>,
    pub submitted_ms: u64,
    pub started_ms: Option<u64>,
}

/// What a snapshot does not cover.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum MonitorGap {
    /// The host has more sessions than were read.
    SessionsTruncated,
    /// An older host lists only its open sessions.
    LegacySessions,
    /// The host does not offer its job list.
    JobsUnsupported,
    /// The job list could not be read this time.
    JobsUnavailable,
    /// The host has more unfinished jobs than it returned.
    JobsTruncated,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MonitorSnapshot {
    pub sessions: Vec<MonitorSession>,
    /// None means unknown. It never stands for an empty list.
    pub jobs: Option<Vec<MonitorJob>>,
    pub gaps: Vec<MonitorGap>,
    /// Clock of this device after the last read.
    pub checked_ms: u64,
}

#[uniffi::export]
impl MobileCore {
    /// Reads sessions and unfinished jobs of exactly the link `expected_link`.
    /// A replaced link fails, so its rows never appear under another host.
    pub fn monitor_snapshot(&self, expected_link: String) -> Result<MonitorSnapshot, MobileError> {
        // The session list itself is not bound to a link.
        self.require_monitor_link(&expected_link)?;
        let (sessions, mut gaps) = read_sessions(|cursor| {
            self.list_sessions_page(None, None, false, cursor, Some(SESSION_PAGE), false, false)
        })?;
        let (jobs, job_gap) = read_jobs(self.overview_support(), || {
            self.overview_jobs_on_link(
                JOB_STATES.map(str::to_owned).to_vec(),
                Some(JOB_LIMIT),
                Some(expected_link.clone()),
            )
        })?;
        gaps.extend(job_gap);
        self.require_monitor_link(&expected_link)?;
        Ok(MonitorSnapshot {
            sessions,
            jobs,
            gaps,
            checked_ms: u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0),
        })
    }
}

impl MobileCore {
    fn require_monitor_link(&self, expected: &str) -> Result<(), MobileError> {
        if self.status().overview_link.as_deref() == Some(expected) {
            Ok(())
        } else {
            Err(MobileError::Disconnected)
        }
    }
}

/// Reads a bounded number of pages. Any error ends the whole read.
fn read_sessions(
    mut page: impl FnMut(Option<String>) -> Result<MobileSessionPage, MobileError>,
) -> Result<(Vec<MonitorSession>, Vec<MonitorGap>), MobileError> {
    let mut sessions = Vec::new();
    let mut gaps = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..SESSION_PAGES {
        let read = page(cursor.clone())?;
        if read.legacy && !gaps.contains(&MonitorGap::LegacySessions) {
            gaps.push(MonitorGap::LegacySessions);
        }
        for row in read.sessions {
            if seen.insert(row.session_id.clone()) {
                sessions.extend(session(row));
            }
        }
        if read.next_cursor.is_none() {
            return Ok((sessions, gaps));
        }
        if read.next_cursor == cursor {
            break;
        }
        cursor = read.next_cursor;
    }
    gaps.push(MonitorGap::SessionsTruncated);
    Ok((sessions, gaps))
}

/// Without a job list the jobs stay unknown. A lost link or a withdrawn right
/// fails the whole snapshot instead.
fn read_jobs(
    supported: bool,
    read: impl FnOnce() -> Result<OverviewJobs, MobileError>,
) -> Result<(Option<Vec<MonitorJob>>, Option<MonitorGap>), MobileError> {
    if !supported {
        return Ok((None, Some(MonitorGap::JobsUnsupported)));
    }
    match read() {
        Ok(page) => Ok((
            Some(page.jobs.into_iter().map(job).collect()),
            page.truncated.then_some(MonitorGap::JobsTruncated),
        )),
        Err(error @ (MobileError::Revoked | MobileError::Disconnected)) => Err(error),
        Err(_) => Ok((None, Some(MonitorGap::JobsUnavailable))),
    }
}

/// None for a run of the system itself.
fn session(row: MobileSessionRow) -> Option<MonitorSession> {
    if row.purpose != MobileSessionPurpose::Unknown
        || is_legacy_dream(&row.session_id, row.first_message.as_deref())
    {
        return None;
    }
    Some(MonitorSession {
        updated_ms: epoch_ms(&row.updated_at),
        session_id: row.session_id,
        title: row.title,
        state: row.state,
        model: row.model,
    })
}

fn job(row: OverviewJob) -> MonitorJob {
    MonitorJob {
        work_id: row.work_id,
        kind: row.kind,
        state: row.state,
        session_id: row.session_id,
        submitted_ms: row.submitted_ms,
        started_ms: row.started_ms,
    }
}

fn epoch_ms(time: &str) -> Option<u64> {
    let time: jiff::Timestamp = time.parse().ok()?;
    u64::try_from(time.as_millisecond()).ok()
}

/// Dream runs of older hosts carry no purpose. Same signature as
/// `DreamSessionVisibility.kt`: the run id and the start of its fixed prompt.
fn is_legacy_dream(session_id: &str, first_message: Option<&str>) -> bool {
    fn digits(text: &str) -> bool {
        text.bytes().all(|byte| byte.is_ascii_digit())
    }
    fn is_run_id(id: &str) -> bool {
        let Some((date, rest)) = id
            .strip_prefix("dream-")
            .and_then(|rest| rest.split_once('T'))
        else {
            return false;
        };
        let (time, suffix) = match rest.split_once('-') {
            Some((time, suffix)) => (time, Some(suffix)),
            None => (rest, None),
        };
        date.len() == 8
            && digits(date)
            && time.len() == 6
            && digits(time)
            && suffix.is_none_or(|suffix| {
                (1..=64).contains(&suffix.len())
                    && suffix
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
    }
    is_run_id(session_id)
        && first_message.is_some_and(|message| {
            message.starts_with("Du träumst (") || message.starts_with("Du Träumst (")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MobileRowOrigin;

    const SECRET: &str = "secret chat text";

    fn row(id: &str) -> MobileSessionRow {
        MobileSessionRow {
            session_id: id.into(),
            title: Some("Title".into()),
            project_key: None,
            updated_at: "1970-01-01T00:00:02Z".into(),
            turns: None,
            state: MobileSessionState::Running,
            attached: 0,
            model: None,
            origin: MobileRowOrigin::Hosted,
            purpose: MobileSessionPurpose::Unknown,
            continuable: true,
            reason: None,
            holder: None,
            last_origin: None,
            first_message: Some(SECRET.into()),
            memory: None,
        }
    }

    fn page(ids: &[&str], next: Option<&str>, legacy: bool) -> MobileSessionPage {
        MobileSessionPage {
            sessions: ids.iter().map(|id| row(id)).collect(),
            next_cursor: next.map(str::to_owned),
            legacy,
        }
    }

    fn jobs(truncated: bool) -> OverviewJobs {
        OverviewJobs {
            jobs: vec![OverviewJob {
                work_id: "work".into(),
                kind: "worker".into(),
                state: "blocked".into(),
                title: SECRET.into(),
                summary: Some(SECRET.into()),
                session_id: Some("one".into()),
                submitted_ms: 1,
                started_ms: None,
                finished_ms: None,
                duration_ms: None,
                attempts: 1,
                can_cancel: true,
                can_retry: false,
            }],
            truncated,
            projects_unread: None,
        }
    }

    #[test]
    fn no_chat_text_leaves_the_projection() -> Result<(), MobileError> {
        let sessions = read_sessions(|_| Ok(page(&["one"], None, false)))?;
        assert_eq!(sessions.0.len(), 1);
        assert_eq!(sessions.0[0].updated_ms, Some(2_000));
        let jobs = read_jobs(true, || Ok(jobs(true)))?;
        assert_eq!(jobs.1, Some(MonitorGap::JobsTruncated));
        assert_eq!(jobs.0.as_ref().map(Vec::len), Some(1));
        assert!(!format!("{sessions:?}{jobs:?}").contains(SECRET));
        Ok(())
    }

    #[test]
    fn missing_jobs_stay_unknown_and_a_lost_right_fails() -> Result<(), MobileError> {
        assert_eq!(
            read_jobs(false, || Ok(jobs(false)))?,
            (None, Some(MonitorGap::JobsUnsupported))
        );
        let failed = || {
            Err(MobileError::Transport {
                detail: String::new(),
            })
        };
        assert_eq!(
            read_jobs(true, failed)?,
            (None, Some(MonitorGap::JobsUnavailable))
        );
        assert!(matches!(
            read_jobs(true, || Err(MobileError::Revoked)),
            Err(MobileError::Revoked)
        ));
        assert!(matches!(
            read_jobs(true, || Err(MobileError::Disconnected)),
            Err(MobileError::Disconnected)
        ));
        Ok(())
    }

    #[test]
    fn sessions_are_bounded_unique_and_marked_when_incomplete() -> Result<(), MobileError> {
        let mut calls = 0;
        let (sessions, gaps) = read_sessions(|cursor| {
            calls += 1;
            Ok(match cursor.as_deref() {
                None => page(&["one", "two"], Some("a"), false),
                Some("a") => page(&["two", "three"], Some("b"), false),
                Some(_) => page(&["four"], None, false),
            })
        })?;
        let ids: Vec<_> = sessions.iter().map(|row| row.session_id.as_str()).collect();
        assert_eq!(ids, ["one", "two", "three"]);
        assert_eq!(gaps, [MonitorGap::SessionsTruncated]);
        assert_eq!(calls, SESSION_PAGES);

        let (_, gaps) = read_sessions(|_| Ok(page(&["one"], Some("same"), false)))?;
        assert_eq!(gaps, [MonitorGap::SessionsTruncated]);
        let (_, gaps) = read_sessions(|_| Ok(page(&[], None, true)))?;
        assert_eq!(gaps, [MonitorGap::LegacySessions]);
        assert!(matches!(
            read_sessions(|_| Err(MobileError::Revoked)),
            Err(MobileError::Revoked)
        ));
        Ok(())
    }

    #[test]
    fn an_unusable_time_is_unknown() {
        assert_eq!(epoch_ms("not a time"), None);
        assert_eq!(epoch_ms("1969-12-31T23:59:59Z"), None);
        assert_eq!(epoch_ms("1970-01-01T00:00:01Z"), Some(1_000));
    }

    #[test]
    fn runs_of_the_system_are_dropped() {
        for purpose in [
            MobileSessionPurpose::Dream,
            MobileSessionPurpose::Diary,
            MobileSessionPurpose::Ledger,
            MobileSessionPurpose::MemoryReconciliation,
            MobileSessionPurpose::AutomaticWorkbench,
        ] {
            let system = MobileSessionRow {
                purpose,
                ..row("one")
            };
            assert!(session(system).is_none());
        }
        let prompt = Some("Du träumst (Zeitplan). Konsolidiere still");
        assert!(is_legacy_dream("dream-20260102T030405", prompt));
        assert!(is_legacy_dream("dream-20260102T030405-a1", prompt));
        assert!(!is_legacy_dream("dream-20260102T030405", Some("Hello")));
        assert!(!is_legacy_dream("dream-20260102T030405", None));
        for id in [
            "dream-2026T030405",
            "dream-20260102T0304",
            "dream-20260102T030405-",
            "dream-20260102T030405-a_b",
            "session",
        ] {
            assert!(!is_legacy_dream(id, prompt));
        }
        let dream = MobileSessionRow {
            first_message: prompt.map(str::to_owned),
            ..row("dream-20260102T030405")
        };
        assert!(session(dream).is_none());
    }
}
