use super::*;
use harw_protocol::dod::{AssignedIncident, AssignmentAdvice, QuestionTicket};

fn source(label: &str) -> Source {
    Source {
        node: format!("node-{label}"),
        key: format!("key-{label}"),
        locator: format!("locator-{label}"),
        port: 7443,
    }
}

#[test]
fn reservations_count_pending_requests_and_reject_key_node_and_locator_aliases()
-> Result<(), MobileError> {
    let visits = Visits::default();
    let first = visits.reserve(source("one"))?;
    for candidate in [
        Source {
            node: source("one").node,
            ..source("two")
        },
        Source {
            key: source("one").key,
            ..source("two")
        },
        Source {
            locator: source("one").locator,
            port: 8443,
            ..source("two")
        },
    ] {
        assert!(matches!(
            visits.reserve(candidate),
            Err(MobileError::Busy { .. })
        ));
    }
    let second = visits.reserve(source("two"))?;
    let _third = visits.reserve(source("three"))?;
    assert!(matches!(
        visits.reserve(source("four")),
        Err(MobileError::Busy { .. })
    ));
    // A forged release handle cannot abort an unfinished request.
    visits.close(&first.id);
    assert!(visits.reserve(source("one")).is_err());
    drop(second);
    let _replacement = visits.reserve(source("four"))?;
    assert!(visits.reserve(source("two")).is_err());
    Ok(())
}

#[test]
fn time_cap_includes_publication_age_and_the_earliest_advisory() {
    let mut snapshot = Snapshot::no_assignments();
    assert_eq!(lifetime(&snapshot, 5), Some(MAX_AGE));
    assert!(lifetime(&snapshot, 0).is_none());
    snapshot.as_of_unix = 300;
    snapshot.health_written_unix =
        Some(300 - harw_types::dod_health::MAX_HEALTH_AGE_SECS as i64 + 8);
    snapshot.health_stale = Some(false);
    assert_eq!(lifetime(&snapshot, 5), Some(Duration::from_secs(8)));
    snapshot.assignments.push(AssignedIncident {
        finding_id: SessionId::new().as_str().to_owned(),
        record_digest: "aa".repeat(32),
        rule: "rule".into(),
        assistant_instance: "assistant".into(),
        assistant_name: "Assistant".into(),
        source: "bc".repeat(32),
        coordinator_epoch: 5,
        sentinel: SessionId::new().as_str().to_owned(),
        sequence: 1,
        assignment_revision: 3,
        grant_revision: 4,
        expires_unix: 304,
        advice: AssignmentAdvice::AwaitingOwner,
        ticket: None,
    });
    assert_eq!(lifetime(&snapshot, 5), Some(Duration::from_secs(4)));
    assert!(lifetime(&snapshot, 4).is_none());
    snapshot.assignments[0].ticket = Some(QuestionTicket {
        owner_epoch: SessionId::new().as_str().to_owned(),
        finding_id: SessionId::new().as_str().to_owned(),
        record_digest: "aa".repeat(32),
        revision: 2,
    });
    assert!(lifetime(&snapshot, 5).is_none());
    snapshot.assignments[0].ticket = None;
    snapshot.as_of_unix = 304;
    assert!(lifetime(&snapshot, 5).is_none());
    snapshot.health_written_unix = Some(305);
    snapshot.assignments.clear();
    assert!(lifetime(&snapshot, 5).is_none());
}
