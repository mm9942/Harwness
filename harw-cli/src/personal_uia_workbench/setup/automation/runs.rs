//! What a schedule checked, what changed and what could not be checked. A run
//! without an observation is always a gap with its recorded reason and never
//! an unchanged page. One measured run can become at most one working note.

use harw_knowledge::workbench::assistant::{
    Author, Note, NoteChange, NoteContent, Notebook, valid_text,
};
use harw_ops::workbench::agenda::{
    Binding, Delta, Entry, Gap, Measurement, Notification, Observation, ResearchState, Run,
};
use harw_protocol::uia::{
    ASSISTANT_RUNS_PAGE as PAGE, AssistantAutomationResult as Reply,
    AssistantEvidenceState as Evidence, AssistantResearchFinding, AssistantResearchReport,
    AssistantRunChange as Change, AssistantRunGap as RecordedGap, AssistantRunOutcome as Outcome,
    AssistantRunRow as Row,
};
use harw_session_host::HostError;
use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;

use super::super::{State, digest, notebook, standing_approval};

/// Longest excerpt that one row can carry.
const EXCERPT_BYTES: usize = 640;

/// A foreign schedule looks like a missing one.
fn owned<'a>(
    state: &'a State,
    scope: ContentDigest,
    binding: &Binding,
    schedule: &str,
) -> Result<&'a Entry, HostError> {
    let entry = state
        .agenda
        .entries
        .iter()
        .find(|entry| &entry.binding == binding && entry.plan.id.as_str() == schedule)
        .ok_or(HostError::NotFound)?;
    if entry.approval != standing_approval(scope, binding, &entry.plan)? {
        return Err(HostError::Revoked);
    }
    Ok(entry)
}

/// A reminder is only a completed run once its delivery is decided.
fn undecided(run: &Run) -> bool {
    matches!(
        run.observation,
        Observation::Reminder | Observation::Wake(_) | Observation::Research(_)
    ) && run.inbox == Notification::Pending
}

fn change(delta: Delta) -> Change {
    match delta {
        Delta::Baseline => Change::Baseline,
        Delta::NoMatch => Change::NoMatch,
        Delta::Unchanged => Change::Unchanged,
        Delta::Appeared => Change::Appeared,
        Delta::Removed => Change::Removed,
        Delta::Changed => Change::Changed,
    }
}

fn slug(delta: Delta) -> &'static str {
    match delta {
        Delta::Baseline => "baseline",
        Delta::NoMatch => "no_match",
        Delta::Unchanged => "unchanged",
        Delta::Appeared => "appeared",
        Delta::Removed => "removed",
        Delta::Changed => "changed",
    }
}

fn recorded(gap: Gap) -> RecordedGap {
    match gap {
        Gap::Refused => RecordedGap::Refused,
        Gap::Redirect => RecordedGap::Redirect,
        Gap::Gone => RecordedGap::Gone,
        Gap::Unreachable => RecordedGap::Unreachable,
        Gap::Timeout => RecordedGap::Timeout,
        Gap::Unsupported => RecordedGap::Unsupported,
        Gap::TooLarge => RecordedGap::TooLarge,
        Gap::Stale => RecordedGap::Stale,
        Gap::Untrusted => RecordedGap::Untrusted,
        Gap::Interrupted => RecordedGap::Interrupted,
        Gap::BudgetExhausted => RecordedGap::BudgetExhausted,
        Gap::PendingDomain => RecordedGap::PendingDomain,
        // Older devices refuse an unknown reason, so there is no own one.
        Gap::SourceWithdrawn => RecordedGap::Refused,
    }
}

/// One unusable excerpt must not hide the whole page.
fn excerpt(measured: &Measurement) -> Option<&String> {
    measured
        .untrusted_excerpt
        .as_ref()
        .filter(|text| valid_text(text, EXCERPT_BYTES, false))
}

/// The note created from this run. An owner edit replaces the current author,
/// so only the first revision tells where the note came from.
fn saved<'a>(notes: &'a Notebook, run: &WorkId) -> Option<&'a Note> {
    notes
        .search("", true)
        .into_iter()
        .filter(|note| {
            let original = &note.history.first().unwrap_or(&note.current).author;
            matches!(original, Author::Assistant { source_work } if source_work == run)
                && !notebook::setup_note(note)
        })
        .min_by(|a, b| a.id.as_str().cmp(b.id.as_str()))
}

/// Findings of a topic research. None for every other run and a withdrawn one.
fn report(run: &Run) -> Option<AssistantResearchReport> {
    let Observation::Research(found) = &run.observation else {
        return None;
    };
    if run.inbox == Notification::Withdrawn {
        return None;
    }
    let mut gaps = Vec::new();
    for row in &found.gaps {
        let gap = recorded(row.gap);
        if gaps.len() < 8 && !gaps.contains(&gap) {
            gaps.push(gap);
        }
    }
    Some(AssistantResearchReport {
        partial: found.state == ResearchState::Partial,
        findings: found
            .findings
            .iter()
            .map(|row| AssistantResearchFinding {
                text: row.text.clone(),
                evidence: row.evidence.clone(),
            })
            .collect(),
        gaps,
        next_step: found.next_step.clone(),
    })
}

/// The measured source counts here. The plan may have been edited since.
fn row(notes: &Notebook, run: &Run) -> Result<Row, HostError> {
    let outcome = match &run.observation {
        Observation::Reminder => match run.inbox {
            Notification::Published | Notification::Withdrawn => Outcome::Delivered {},
            Notification::None | Notification::Suppressed => Outcome::Unavailable {
                gap: RecordedGap::Stale,
            },
            Notification::Pending => return Err(HostError::Revoked),
        },
        Observation::Measured(measured) => {
            let withdrawn = run.inbox == Notification::Withdrawn;
            Outcome::Measured {
                url: measured.url.clone(),
                observed_at: measured.observed_at,
                // A missing comparison is refused, not guessed.
                change: change(run.delta.ok_or(HostError::Revoked)?),
                compared_with: run.compared_with.clone(),
                digest: measured.matches_digest,
                evidence: if withdrawn {
                    Evidence::Withdrawn
                } else {
                    Evidence::Available
                },
                excerpt: excerpt(measured).filter(|_| !withdrawn).cloned(),
            }
        }
        Observation::Setup(health) => Outcome::Checked {
            observed_at: health.observed_at,
            change: change(run.delta.ok_or(HostError::Revoked)?),
        },
        Observation::Unavailable(gap) => Outcome::Unavailable {
            gap: recorded(*gap),
        },
        Observation::Wake(wake) => match run.inbox {
            Notification::Published | Notification::Withdrawn => Outcome::Delivered {},
            // The period had nothing new.
            Notification::None => Outcome::Checked {
                observed_at: wake.until,
                change: Change::Unchanged,
            },
            Notification::Suppressed => Outcome::Unavailable {
                gap: RecordedGap::Stale,
            },
            Notification::Pending => return Err(HostError::Revoked),
        },
        Observation::Research(found) => match run.delta {
            Some(delta) => Outcome::Checked {
                observed_at: run.completed_at,
                change: change(delta),
            },
            // Nothing was read, which is not an unchanged topic.
            None => Outcome::Unavailable {
                gap: found
                    .gaps
                    .first()
                    .map_or(RecordedGap::Unreachable, |row| recorded(row.gap)),
            },
        },
        // The result of one job is never a run.
        Observation::Step(_) => return Err(HostError::Revoked),
    };
    Ok(Row {
        work: run.work_id.clone(),
        due_at: run.reservation.due_at,
        completed_at: run.completed_at,
        outcome,
        report: report(run),
        saved_note: saved(notes, &run.work_id).map(|note| note.id.as_str().to_owned()),
    })
}

/// Newest runs first. `after` is the last run of the page before.
pub(super) fn page(
    state: &State,
    scope: ContentDigest,
    binding: &Binding,
    schedule: &str,
    after: Option<&WorkId>,
) -> Result<Reply, HostError> {
    let entry = owned(state, scope, binding, schedule)?;
    let mut runs = entry
        .runs
        .iter()
        .enumerate()
        .filter(|(_, run)| !undecided(run))
        .collect::<Vec<_>>();
    runs.sort_by_key(|(index, run)| std::cmp::Reverse((run.completed_at, *index)));
    let start = match after {
        None => 0,
        Some(work) => {
            runs.iter()
                .position(|(_, run)| &run.work_id == work)
                .ok_or(HostError::NotFound)?
                + 1
        }
    };
    let rows = runs
        .iter()
        .skip(start)
        .take(PAGE)
        .map(|(_, run)| row(&state.notes, run))
        .collect::<Result<Vec<_>, _>>()?;
    let next = rows
        .last()
        .filter(|_| runs.len() > start + PAGE)
        .map(|row| row.work.clone());
    Ok(Reply::Runs {
        schedule: schedule.to_owned(),
        rows,
        next,
    })
}

/// Data without any language. The search term is left out, because the plan
/// may name a different one by now.
fn content(schedule: &str, run: &WorkId, measured: &Measurement, delta: Delta) -> NoteContent {
    let mut lines = vec![
        measured.url.clone(),
        measured.observed_at.to_string(),
        slug(delta).to_owned(),
        measured.matches_digest.to_string(),
        format!("{schedule}/{run}"),
    ];
    if let Some(excerpt) = excerpt(measured) {
        lines.extend(excerpt.lines().map(|line| format!("> {line}")));
    }
    NoteContent {
        title: Some(schedule.to_owned()),
        text: lines.join("\n"),
        tags: vec!["research".into()],
        checklist: Vec::new(),
    }
}

/// Keep one measured run as a working note. The caller stores the change,
/// but only for an answer that is no replay.
pub(super) fn save(
    state: &mut State,
    scope: ContentDigest,
    binding: &Binding,
    schedule: &str,
    run: &WorkId,
    now: Timestamp,
) -> Result<Reply, HostError> {
    let protected = || Reply::Protected {
        id: schedule.to_owned(),
    };
    let entry = match owned(state, scope, binding, schedule) {
        Err(HostError::NotFound) => return Ok(protected()),
        entry => entry?,
    };
    let Some(found) = entry.runs.iter().find(|row| &row.work_id == run) else {
        return Ok(protected());
    };
    let (Observation::Measured(measured), Some(delta)) = (&found.observation, found.delta) else {
        return Ok(protected());
    };
    if found.inbox == Notification::Withdrawn {
        return Ok(protected());
    }
    let stored = |note: &WorkId, revision, replay| Reply::Saved {
        schedule: schedule.to_owned(),
        run: run.clone(),
        note: note.as_str().to_owned(),
        revision,
        replay,
    };
    if let Some(note) = saved(&state.notes, run) {
        return Ok(stored(&note.id, note.current.revision, true));
    }
    let key = digest(&("harw.personal-uia.run-note/v1", scope, schedule, run))?;
    let id = WorkId::try_from_str(format!("run-{key}")).map_err(|_| HostError::Revoked)?;
    // This also finds a deleted note, which stays deleted.
    if state.notes.get(&id).is_some() {
        return Ok(protected());
    }
    let create = NoteChange::Create {
        author: Author::Assistant {
            source_work: run.clone(),
        },
        content: content(schedule, run, measured, delta),
    };
    Ok(match state.notes.apply(&id, 0, create, now) {
        Ok(receipt) => stored(&id, receipt.current_revision, false),
        Err(_) => protected(),
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Case, TestResult, at, hourly, once, reminder, research, work};
    use super::*;
    use harw_ops::workbench::agenda::SetupHealth;
    use harw_protocol::uia::{
        AssistantAutomationAccess, AssistantAutomationAction as Action, AssistantAutomationReply,
        AssistantAutomationRequest,
    };
    use serde_json::json;
    use std::num::NonZeroU64;

    const URL: &str = "https://example.org/news";

    fn measured(now: Timestamp) -> Observation {
        Observation::Measured(Measurement {
            url: URL.into(),
            observed_at: now,
            media_type: "text/html".into(),
            last_modified_header: None,
            response_digest: ContentDigest::of(b"response"),
            normalized_digest: ContentDigest::of(b"normalized"),
            matches_digest: ContentDigest::of(b"matches"),
            distinct_matches: 1,
            untrusted_excerpt: Some("the strike begins".into()),
        })
    }

    /// A research watch `watch` with runs `run-0`, `run-1` and so on. All of
    /// them completed at the same time.
    fn watch(runs: usize) -> TestResult<Case> {
        let mut case = Case::new()?;
        case.accept(&research(hourly("2027-03-01T11:00:00Z", 60)?))?;
        case.complete("watch", runs)?;
        let now = case.now;
        for run in &mut case.entry("watch")?.runs {
            run.observation = measured(now);
            run.delta = Some(Delta::Baseline);
        }
        Ok(case)
    }

    /// The answer after the same check that the wire applies.
    fn answer(case: &mut Case, action: Action) -> TestResult<Reply> {
        let result = match &action {
            Action::Runs { schedule, after } => page(
                &case.state,
                case.scope,
                &case.binding,
                schedule,
                after.as_ref(),
            )?,
            Action::SaveResult { schedule, run } => save(
                &mut case.state,
                case.scope,
                &case.binding,
                schedule,
                run,
                case.now,
            )?,
            _ => return Err("other action".into()),
        };
        let sharing_revision = NonZeroU64::new(3).ok_or("revision")?;
        let request = AssistantAutomationRequest {
            instance: serde_json::from_value(json!({
                "key":{"scope":{"issuer":"issuer","issuer_key_fingerprint":vec![1_u8; 32],
                    "tenant":"tenant","user_id":"user"},"instance_id":"assistant"},
                "coordinator":{"node":"issuer","key_fingerprint":vec![1_u8; 32],"epoch":1}
            }))?,
            definition: serde_json::from_value(
                json!({"id":"definition","revision":1,"digest":"ab".repeat(32)}),
            )?,
            config_revision: NonZeroU64::MIN,
            grant_revision: NonZeroU64::MIN,
            sharing_revision: Some(sharing_revision),
            action,
        };
        let reply = AssistantAutomationReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: NonZeroU64::MIN,
            grant_revision: NonZeroU64::MIN,
            sharing_revision,
            checked_at: case.now,
            expires_at: case.limit,
            access: AssistantAutomationAccess {
                reminders: true,
                research: true,
                save_results: true,
            },
            result,
        };
        reply.validate_for(&request).map_err(|_| "wire contract")?;
        Ok(reply.result)
    }

    fn runs(
        case: &mut Case,
        schedule: &str,
        after: Option<WorkId>,
    ) -> TestResult<(Vec<Row>, Option<WorkId>)> {
        let schedule = schedule.to_owned();
        match answer(case, Action::Runs { schedule, after })? {
            Reply::Runs { rows, next, .. } => Ok((rows, next)),
            _ => Err("no runs".into()),
        }
    }

    /// Note, revision and replay. None if nothing was saved.
    fn keep(case: &mut Case, schedule: &str, run: &str) -> TestResult<Option<(String, u64, bool)>> {
        let action = Action::SaveResult {
            schedule: schedule.into(),
            run: work(run)?,
        };
        match answer(case, action)? {
            Reply::Saved {
                note,
                revision,
                replay,
                ..
            } => Ok(Some((note, revision, replay))),
            Reply::Protected { .. } => Ok(None),
            _ => Err("other answer".into()),
        }
    }

    fn notes(case: &Case) -> usize {
        case.state.notes.search("", true).len()
    }

    #[test]
    fn a_gap_keeps_its_reason_and_never_becomes_a_comparison() -> TestResult {
        for (gap, reason) in [
            (Gap::Refused, "refused"),
            (Gap::Redirect, "redirect"),
            (Gap::Gone, "gone"),
            (Gap::Unreachable, "unreachable"),
            (Gap::Timeout, "timeout"),
            (Gap::Unsupported, "unsupported"),
            (Gap::TooLarge, "too_large"),
            (Gap::Stale, "stale"),
            (Gap::Untrusted, "untrusted"),
            (Gap::Interrupted, "interrupted"),
            (Gap::SourceWithdrawn, "refused"),
        ] {
            let mut case = watch(1)?;
            let run = case.entry("watch")?.runs.first_mut().ok_or("run")?;
            run.observation = Observation::Unavailable(gap);
            run.delta = None;
            let (rows, _) = runs(&mut case, "watch", None)?;
            assert_eq!(
                serde_json::to_value(&rows[0].outcome)?,
                json!({"kind":"unavailable","gap":reason})
            );
        }
        Ok(())
    }

    #[test]
    fn a_missing_comparison_is_refused() -> TestResult {
        let mut case = watch(1)?;
        case.entry("watch")?.runs[0].delta = None;
        assert!(runs(&mut case, "watch", None).is_err());
        assert!(keep(&mut case, "watch", "run-0")?.is_none());
        let now = case.now;
        case.entry("watch")?.runs[0].observation = Observation::Setup(SetupHealth {
            receipt: ContentDigest::of(b"setup"),
            observed_at: now,
            local_configuration_valid: true,
            auth_file_private: true,
            local_storage_ready: true,
            configured_model_available: true,
            configured_uia_installed: true,
            configuration_revision: ContentDigest::of(b"revision"),
            extended: None,
        });
        assert!(runs(&mut case, "watch", None).is_err());
        case.entry("watch")?.runs[0].delta = Some(Delta::Unchanged);
        let (rows, _) = runs(&mut case, "watch", None)?;
        assert!(matches!(
            rows[0].outcome,
            Outcome::Checked {
                change: Change::Unchanged,
                ..
            }
        ));
        assert!(keep(&mut case, "watch", "run-0")?.is_none());
        Ok(())
    }

    #[test]
    fn withdrawn_evidence_keeps_its_metadata_only() -> TestResult {
        let mut case = watch(1)?;
        let shown = |rows: &[Row]| match &rows[0].outcome {
            Outcome::Measured {
                url,
                digest,
                evidence,
                excerpt,
                ..
            } => Some((url.clone(), *digest, *evidence, excerpt.clone())),
            _ => None,
        };
        let digest = ContentDigest::of(b"matches");
        let (rows, _) = runs(&mut case, "watch", None)?;
        assert!(
            shown(&rows)
                == Some((
                    URL.into(),
                    digest,
                    Evidence::Available,
                    Some("the strike begins".into())
                ))
        );
        case.entry("watch")?.runs[0].inbox = Notification::Withdrawn;
        let (rows, _) = runs(&mut case, "watch", None)?;
        assert!(shown(&rows) == Some((URL.into(), digest, Evidence::Withdrawn, None)));
        Ok(())
    }

    #[test]
    fn an_unusable_excerpt_does_not_hide_the_page() -> TestResult {
        let long = "a".repeat(641);
        for text in [" ", "left\u{202e}right", "bell\u{7}", long.as_str()] {
            let mut case = watch(1)?;
            let run = case.entry("watch")?.runs.first_mut().ok_or("run")?;
            if let Observation::Measured(measured) = &mut run.observation {
                measured.untrusted_excerpt = Some(text.to_owned());
            }
            let (rows, _) = runs(&mut case, "watch", None)?;
            assert!(matches!(
                rows[0].outcome,
                Outcome::Measured { excerpt: None, .. }
            ));
        }
        Ok(())
    }

    #[test]
    fn equal_times_page_newest_first_without_a_loss() -> TestResult {
        let mut case = watch(13)?;
        let mut after = None;
        let mut sizes = Vec::new();
        let mut seen = Vec::new();
        loop {
            let (rows, next) = runs(&mut case, "watch", after)?;
            sizes.push(rows.len());
            seen.extend(rows.into_iter().map(|row| row.work.as_str().to_owned()));
            after = next;
            if after.is_none() {
                break;
            }
        }
        assert_eq!(sizes, [6, 6, 1]);
        let expected = (0..13)
            .rev()
            .map(|run| format!("run-{run}"))
            .collect::<Vec<_>>();
        assert_eq!(seen, expected);
        // A later run comes first, whatever its place in the list.
        case.now = at("2027-03-01T10:31:00Z")?;
        case.entry("watch")?.runs[0].completed_at = at("2027-03-01T10:31:00Z")?;
        let (rows, _) = runs(&mut case, "watch", None)?;
        assert_eq!(rows[0].work.as_str(), "run-0");
        let mut full = watch(6)?;
        assert!(runs(&mut full, "watch", None)?.1.is_none());
        Ok(())
    }

    #[test]
    fn unknown_positions_and_foreign_schedules_are_refused() -> TestResult {
        let mut case = watch(1)?;
        assert!(runs(&mut case, "watch", Some(work("run-9")?)).is_err());
        assert!(runs(&mut case, "other", None).is_err());
        assert!(keep(&mut case, "other", "run-0")?.is_none());
        assert!(keep(&mut case, "watch", "run-9")?.is_none());
        case.entry("watch")?.binding.enrollment = 2;
        assert!(runs(&mut case, "watch", None).is_err());
        assert!(keep(&mut case, "watch", "run-0")?.is_none());
        let mut case = watch(1)?;
        case.entry("watch")?.approval = ContentDigest::of(b"other");
        assert!(runs(&mut case, "watch", None).is_err());
        assert!(keep(&mut case, "watch", "run-0").is_err());
        assert_eq!(notes(&case), 2);
        Ok(())
    }

    #[test]
    fn one_run_becomes_one_note() -> TestResult {
        let mut case = watch(2)?;
        let (note, revision, replay) = keep(&mut case, "watch", "run-0")?.ok_or("saved")?;
        assert!(revision == 1 && !replay);
        let id = work(&note)?;
        let body = case.state.notes.get(&id).ok_or("note")?.current.clone();
        assert!(
            body.author
                == Author::Assistant {
                    source_work: work("run-0")?
                }
        );
        let text = body.content.ok_or("content")?.text;
        let proof = ContentDigest::of(b"matches").to_string();
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            [
                URL,
                "2027-03-01T10:30:00Z",
                "baseline",
                proof.as_str(),
                "watch/run-0",
                "> the strike begins",
            ]
        );
        assert_eq!(
            keep(&mut case, "watch", "run-0")?,
            Some((note.clone(), 1, true))
        );
        let (rows, _) = runs(&mut case, "watch", None)?;
        assert!(rows[0].saved_note.is_none());
        assert_eq!(rows[1].saved_note.as_deref(), Some(note.as_str()));

        // The owner is the current author now, but the note stays the same.
        let edited = NoteContent {
            title: None,
            text: "Mine".into(),
            tags: Vec::new(),
            checklist: Vec::new(),
        };
        let now = case.now;
        case.state
            .notes
            .apply(&id, 1, NoteChange::Replace { content: edited }, now)?;
        assert_eq!(
            keep(&mut case, "watch", "run-0")?,
            Some((note.clone(), 2, true))
        );
        assert_eq!(notes(&case), 3);

        case.state.notes.apply(&id, 2, NoteChange::Delete, now)?;
        assert!(keep(&mut case, "watch", "run-0")?.is_none());
        assert!(runs(&mut case, "watch", None)?.0[1].saved_note.is_none());
        assert_eq!(notes(&case), 2);
        Ok(())
    }

    #[test]
    fn only_available_evidence_can_become_a_note() -> TestResult {
        let mut case = watch(2)?;
        case.entry("watch")?.runs[0].inbox = Notification::Withdrawn;
        let gap = &mut case.entry("watch")?.runs[1];
        gap.observation = Observation::Unavailable(Gap::Timeout);
        gap.delta = None;
        assert!(keep(&mut case, "watch", "run-0")?.is_none());
        assert!(keep(&mut case, "watch", "run-1")?.is_none());
        assert_eq!(notes(&case), 2);
        Ok(())
    }

    #[test]
    fn a_reminder_is_only_delivered_after_its_publication() -> TestResult {
        let mut case = Case::new()?;
        case.accept(&reminder(once()?))?;
        case.complete("one", 4)?;
        let states = [
            Notification::Published,
            Notification::Pending,
            Notification::Suppressed,
            Notification::Withdrawn,
        ];
        for (run, inbox) in case.entry("one")?.runs.iter_mut().zip(states) {
            run.observation = Observation::Reminder;
            run.inbox = inbox;
        }
        let (rows, _) = runs(&mut case, "one", None)?;
        let shown = rows
            .iter()
            .map(|row| (row.work.as_str(), row.outcome.clone()))
            .collect::<Vec<_>>();
        assert!(
            shown
                == [
                    ("run-3", Outcome::Delivered {}),
                    (
                        "run-2",
                        Outcome::Unavailable {
                            gap: RecordedGap::Stale
                        }
                    ),
                    ("run-0", Outcome::Delivered {}),
                ]
        );
        assert!(keep(&mut case, "one", "run-0")?.is_none());
        Ok(())
    }
}
