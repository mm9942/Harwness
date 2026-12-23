use super::*;
use clap::Parser as _;
use harw_protocol::{
    HostedState,
    endpoint::{DiagnosticEvent, DiagnosticResult, DiagnosticStage},
};
use harw_types::DeviceId;
use report::Observation;
use std::num::NonZeroU64;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, clap::Parser)]
struct Parse {
    #[command(flatten)]
    args: Args,
}

#[test]
fn action_surface_never_accepts_capture_approval_or_arbitrary_processing() {
    let parse = |args: &[&str]| {
        Parse::try_parse_from(
            [
                "diagnose",
                "inspect",
                "--host",
                "studio",
                "--endpoint",
                "handset",
                "--expires-at",
                "2030-01-01T10:00:00Z",
            ]
            .into_iter()
            .chain(args.iter().copied()),
        )
    };
    assert!(parse(&["--progress", "--on-alert", "--retain", "--allow-lessons"]).is_ok());
    assert!(parse(&["--allow-lessons"]).is_err());
    assert!(parse(&["--progress", "--session", "other"]).is_err());
    for name in [
        "--capture",
        "--trace",
        "--prompt",
        "--model",
        "--raw",
        "--subscribe",
        "--release",
        "--auto-approve",
        "--retry",
    ] {
        assert!(parse(&[name, "1"]).is_err());
    }
}

#[test]
fn the_requester_role_needs_fixed_sources_and_separate_approvals() {
    let parse = |line: &str| {
        Parse::try_parse_from(["diagnose", "requester"].into_iter().chain(line.split(' '))).is_ok()
    };
    for line in [
        "allow --source studio=0123 --status",
        "allow --source studio=0123 --source studio=4567 --progress --max-queries 100",
        "allow --source studio=0123 --session one --inspect-session --expires-at 2030-01-01T10:00:00Z",
        "approve-capture --seconds 30 --purpose stalled",
        "withdraw --confirm 0123",
        "alerts",
        "alerts --after-minutes 5 --max-per-day 1 --cooldown-minutes 10 --confirm 0123",
        "alerts-off",
        "show",
    ] {
        assert!(parse(line), "{line}");
    }
    for line in [
        "allow --status",
        "allow --source studio --status",
        "allow --source studio= --status",
        "allow --source studio=0123 --session one --status",
        "allow --source studio=0123 --inspect-session",
        "allow --source studio=0123 --status --max-queries 0",
        "allow --source studio=0123 --status --max-queries 101",
        "allow --source studio=0123 --status --capture",
        "allow --source studio=0123 --status --expires-at tomorrow",
        "approve-capture --seconds 31 --purpose stalled",
        "approve-capture --seconds 4 --purpose stalled",
        "approve-capture --seconds 30",
        "approve-capture --seconds 30 --purpose anything",
        "alerts --after-minutes 4",
        "alerts --after-minutes 241",
        "alerts --max-per-day 11",
        "alerts --cooldown-minutes 9",
        "alerts --stop",
    ] {
        assert!(!parse(line), "{line}");
    }
}

#[test]
fn observed_silence_is_never_an_outage_or_automatic_recovery() -> TestResult {
    for age in [None, Some(0), Some(59_999), Some(300_000), Some(u64::MAX)] {
        let summary = Summary::read(DiagnosticResult::Status {
            last_event_age_ms: age,
            active_captures: 3,
            subscriptions: 2,
        })?;
        assert_eq!(summary.observation(), Observation::NoFaultEstablished);
        let view = summary.project(None);
        assert!(view["stalled"].is_null());
        assert_eq!(view["automatic_retry"], false);
        assert_eq!(view["provider_contacted"], false);
        assert_eq!(view["session_changed"], false);
        assert_eq!(view["recovery_verified"], false);
        assert!(!view.to_string().contains("active_captures"));
    }
    for result in [
        DiagnosticResult::Busy,
        DiagnosticResult::Unavailable,
        DiagnosticResult::Conflict,
        DiagnosticResult::Unsubscribed { id: 1 },
    ] {
        assert!(Summary::read(result).is_err());
    }
    Ok(())
}

#[test]
fn progress_uses_only_latest_returned_marker_and_reports_gaps() -> TestResult {
    let summary = |gap| {
        Summary::read(DiagnosticResult::Events {
            cursor: 7,
            dropped: 0,
            gap,
            remaining_secs: None,
            events: vec![
                DiagnosticEvent {
                    sequence: 6,
                    elapsed_ms: 392011,
                    stage: DiagnosticStage::ReasoningProgress,
                },
                DiagnosticEvent {
                    sequence: 7,
                    elapsed_ms: 392012,
                    stage: DiagnosticStage::ProtocolError,
                },
            ],
        })
    };
    let issue = summary(false)?;
    assert_eq!(issue.observation(), Observation::ConnectionIssue);
    let text = issue.project(None).to_string();
    assert!(!text.contains("392011") && !text.contains("392012") && !text.contains("reasoning"));
    assert_eq!(summary(true)?.observation(), Observation::LimitedCoverage);
    let pending = Summary::read(DiagnosticResult::Inspection {
        session: SessionId::try_from_str("sensitive-session")?,
        state: HostedState::WaitingForApproval,
        last_event_age_ms: Some(99191),
    })?;
    assert_eq!(pending.observation(), Observation::ApprovalRequested);
    assert!(
        !pending
            .project(None)
            .to_string()
            .contains("sensitive-session")
    );
    Ok(())
}

fn ticket() -> TestResult<Ticket> {
    Ok(Ticket {
        id: ContentDigest::of(b"approval"),
        scope: ContentDigest::of(b"exact enrollment, viewer, scope and grant"),
        binding: Binding {
            device: DeviceId::try_from_str("owner")?,
            enrollment: 4,
            grant_revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"current binding"),
        },
        lessons: true,
        only_alerts: false,
        retain: true,
        expires: Timestamp::from_second(200)?,
    })
}

#[test]
fn only_live_historical_retained_observations_can_inform_the_exact_owner() -> TestResult {
    let mut store = History::default();
    let t = ticket()?;
    let now = Timestamp::from_second(100)?;
    store.reserve(t.clone(), now)?;
    assert!(store.reserve(t.clone(), now).is_err());
    assert!(store.valid(std::slice::from_ref(&t.binding)));
    assert!(!store.valid(&[]));
    let observation = Summary::read(DiagnosticResult::Status {
        last_event_age_ms: None,
        active_captures: 0,
        subscriptions: 0,
    })?;
    store.get_mut(t.id, &t.binding, now)?.result = Delivery::Retained {
        summary: observation,
        observed_at: now,
        lesson: Some(Lesson::Inconclusive),
    };
    // A replay or a later grant cannot consume a lesson.
    assert!(store.previous(&t, observation, now).is_none());
    let mut fresh = t.clone();
    fresh.id = ContentDigest::of(b"new approval");
    assert_eq!(
        store.previous(&fresh, observation, now),
        Some((t.id, Lesson::Inconclusive))
    );
    for change in 0..4 {
        let mut other = fresh.clone();
        match change {
            0 => other.lessons = false,
            1 => other.scope = ContentDigest::of(b"new grant"),
            2 => other.binding.enrollment += 1,
            _ => other.binding.device = DeviceId::try_from_str("foreign")?,
        }
        assert!(store.previous(&other, observation, now).is_none());
    }
    assert!(store.get_mut(t.id, &t.binding, t.expires).is_err());
    assert!(store.previous(&fresh, observation, t.expires).is_none());
    store.withdraw(&t.binding);
    assert!(store.empty());
    store.reserve(t.clone(), now)?;
    store.prune(t.expires);
    assert!(store.empty());
    Ok(())
}
