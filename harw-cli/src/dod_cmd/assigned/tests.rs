use super::*;
use crate::cli::{Cli, Command, DodAction};
use clap::Parser as _;
use harw_protocol::dod::QuestionTicket;
use harwness_sdk::AssignmentAdvice;

#[test]
fn assignments_accept_only_explicit_aliases_and_no_action_flags() -> Result<(), clap::Error> {
    let cli = Cli::try_parse_from([
        "harw", "--json", "dod", "assigned", "--host", "east", "--host", "west",
    ])?;
    assert!(matches!(
        cli.command,
        Some(Command::Dod { action: DodAction::Assigned { hosts } }) if hosts == ["east", "west"]
    ));
    for extra in [
        &[][..],
        &["--host", "127.0.0.1:7777"],
        &["--host", "/tmp/chat.sock"],
        &["--host", "one,two"],
        &["--host", "east", "--all"],
        &["--host", "east", "--answer", "yes"],
        &["--host", "east", "--direct"],
        &["--host", "east", "west"],
    ] {
        let args = ["harw", "dod", "assigned"]
            .into_iter()
            .chain(extra.iter().copied());
        assert!(Cli::try_parse_from(args).is_err());
    }
    Ok(())
}

fn incident(sequence: u64) -> AssignedIncident {
    let finding_id = "00000000-0000-4000-8000-000000000001".to_owned();
    let record_digest = "ab".repeat(32);
    AssignedIncident {
        ticket: Some(QuestionTicket {
            owner_epoch: "00000000-0000-4000-8000-000000000003".into(),
            finding_id: finding_id.clone(),
            record_digest: record_digest.clone(),
            revision: 5,
        }),
        finding_id,
        record_digest,
        rule: "unexpected-worker".into(),
        assistant_instance: "personal-01".into(),
        assistant_name: "Mira".into(),
        source: "cd".repeat(32),
        coordinator_epoch: 7,
        sentinel: "00000000-0000-4000-8000-000000000002".into(),
        sequence,
        assignment_revision: 3,
        grant_revision: 6,
        expires_unix: 200,
        advice: AssignmentAdvice::AwaitingOwner,
    }
}

#[test]
fn recheck_binds_the_complete_set_even_across_reordering_and_expiry() {
    let first = incident(1);
    let next = incident(2);
    let expected = evidence([&first, &next].into_iter(), 2);
    assert!(expected.is_some());
    assert_eq!(expected, evidence([&next, &first].into_iter(), 2));
    assert!(evidence([&first, &first].into_iter(), 2).is_none());
    assert!(evidence([&first].into_iter(), 2).is_none());
    assert!(evidence([&first, &next].into_iter(), 1).is_none());
    assert!(evidence(std::iter::empty(), 0).is_none());
    let oversized: Vec<_> = (1..=17).map(incident).collect();
    assert!(evidence(oversized.iter(), oversized.len()).is_none());
    let mut same_location = first.clone();
    same_location.record_digest = "11".repeat(32);
    assert!(evidence([&first, &same_location].into_iter(), 2).is_none());

    for change in 0..10 {
        let mut row = next.clone();
        match change {
            0 => row.assignment_revision += 1,
            1 => row.grant_revision += 1,
            2 => row.coordinator_epoch += 1,
            3 => row.record_digest = "11".repeat(32),
            4 => row.sequence += 1,
            5 => row.source = "aa".repeat(32),
            6 => row.assistant_instance = "other".into(),
            7 => row.ticket = None,
            8 => row.expires_unix -= 1,
            _ => {
                if let Some(ticket) = &mut row.ticket {
                    ticket.revision += 1;
                }
            }
        }
        assert_ne!(expected, evidence([&first, &row].into_iter(), 2));
    }
    let until = Instant::now() + RECHECK_BUDGET;
    assert!(matches!(
        Sample::Unavailable.confirms(Sample::Empty(until)),
        Sample::Unavailable
    ));
    assert!(matches!(
        Sample::Empty(until).confirms(Sample::Unavailable),
        Sample::Empty(value) if value == until
    ));
    assert!(matches!(
        Sample::Empty(Instant::now()).confirms(Sample::Unavailable),
        Sample::Unavailable
    ));
}

#[test]
fn partial_result_cannot_reveal_hidden_metadata_or_join_questions_across_hosts() {
    let mut left = incident(u64::MAX);
    left.assistant_name = "Mira\x1b[2J\n\u{202e}".into();
    left.coordinator_epoch = u64::MAX;
    let mut right = incident(7);
    right.source = "11".repeat(32);
    right.grant_revision = u64::MAX;
    let mut report = report::Report::default();
    assert!(
        report
            .current("east", 30, [(&left, 2)].into_iter())
            .is_some()
    );
    report.missing("unknown");
    report.empty("empty");
    assert!(
        report
            .current("west", 50, [(&right, 2)].into_iter())
            .is_some()
    );
    let result = report.finish();
    assert_eq!(result.code, EXIT_FAILURE);
    assert_eq!(result.json["state"], "partial");
    assert_eq!(result.json["advisory_only"], true);
    let hosts = &result.json["hosts"];
    assert_eq!(hosts[0]["host"], "east");
    assert_eq!(
        hosts[1],
        json!({"host":"unknown","state":"unavailable","assignments":[]})
    );
    assert_eq!(
        hosts[2],
        json!({"host":"empty","state":"empty","assignments":[]})
    );
    assert_eq!(hosts[3]["host"], "west");
    let left_view = &hosts[0]["assignments"][0];
    let right_view = &hosts[3]["assignments"][0];
    assert_eq!(left_view["sequence"], u64::MAX.to_string());
    assert_eq!(left_view["coordinator_epoch"], u64::MAX.to_string());
    assert_eq!(right_view["grant_revision"], u64::MAX.to_string());
    assert_eq!(left_view["sources_for_rule"], 2);
    assert_eq!(right_view["sequence"], "7");
    assert_eq!(
        left_view["assistant"]["name"],
        "Mira\\u{1b}[2J\\u{a}\\u{202e}"
    );
    assert!(result.text.contains("Ein Zusammenhang ist ungeklärt"));
    for body in [&result.text, &result.json.to_string()] {
        for forbidden in [
            &left.source[..],
            &right.source[..],
            "00000000-0000-4000-8000-000000000003",
            "ticket",
            "owner_epoch",
            "\x1b",
            "\u{202e}",
            ".onion",
        ] {
            assert!(!body.contains(forbidden));
        }
    }
}

#[test]
fn absent_and_failed_sources_are_distinct_and_neither_can_add_a_count() {
    let mut report = report::Report::default();
    report.empty("east");
    let empty = report.finish();
    assert_eq!(empty.code, EXIT_OK);
    assert_eq!(empty.json["state"], "empty");
    let mut report = report::Report::default();
    report.missing("west");
    let missing = report.finish();
    assert_eq!(missing.code, EXIT_FAILURE);
    assert_eq!(missing.json["state"], "unavailable");
    assert_eq!(unavailable().code, EXIT_REFUSED);
    assert_eq!(unavailable().json["hosts"], json!([]));

    let row = incident(4);
    for (count, time) in [(0, 100), (9, 100), (1, 200), (1, 201)] {
        let mut report = report::Report::default();
        assert!(
            report
                .current("east", time, [(&row, count)].into_iter())
                .is_none()
        );
    }
    let mut report = report::Report::default();
    assert!(
        report
            .current("east", 199, [(&row, 1)].into_iter())
            .is_some()
    );
    report.empty("west");
    let accepted = report.finish();
    assert_eq!(accepted.code, EXIT_OK);
    assert_eq!(accepted.json["state"], "current");
    assert!(!accepted.text.contains("Zusammenhang"));
}
