use harw_cloud_gateway::fleet::{Member, RoleGrant};

use super::*;
use crate::fleet_hub_publisher::rotation::tests::Fixture;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

fn peer(name: &str) -> PeerBinding {
    PeerBinding {
        node: name.into(),
        fingerprint: [9; 32],
        onion: "peer".into(),
    }
}

fn status(change: &Change) -> std::result::Result<MobileFleetHubAddress, &'static str> {
    change.status().ok_or("status")
}

#[test]
fn revoked_peers_and_this_hub_are_not_required_but_the_predecessor_always_is() {
    let row = |name: &str, role, revoked| Membership {
        grant: RoleGrant {
            role,
            host: Member {
                tenant: "tenant".into(),
                user: "user".into(),
                device: "phone".into(),
                node: "owner-phone".into(),
                fingerprint: [3; 32],
                issued_revision: 1,
            },
            endpoint: peer(name),
            worker_epoch: None,
        },
        issued: 1,
        revoked,
        retirement: None,
    };
    let rows = [
        row("worker", Role::Worker, None),
        row("former-worker", Role::Worker, Some(2)),
        row("other-hub", Role::HubCandidate, None),
        row("this-hub", Role::HubCandidate, None),
    ];
    let peers = required(&rows, &peer("this-hub"), &peer("predecessor"));
    assert_eq!(
        peers,
        BTreeMap::from([
            (peer("worker"), Role::Worker),
            (peer("other-hub"), Role::HubCandidate),
            (peer("predecessor"), Role::HubCandidate),
        ])
    );
}

#[test]
fn an_unknown_peer_count_stays_apart_from_zero_through_a_whole_change() -> TestResult {
    use MobileFleetHubAddressPhase as Phase;
    let fixture = Fixture::new(true)?;
    let change = Change::new(fixture.open()?.ok_or("address")?);
    let shown = status(&change)?;
    assert_eq!((shown.generation, shown.phase), (1, Phase::Current));
    assert_eq!((shown.ready_peers, shown.required_peers), (None, None));

    let book = change.book()?;
    book.prepare()?;
    let shown = status(&change)?;
    assert_eq!((shown.generation, shown.phase), (1, Phase::Preparing));
    assert_eq!((shown.ready_peers, shown.required_peers), (None, None));
    assert_eq!(shown.candidate_generation, Some(2));
    assert!(shown.expires_at_ms.is_some() && shown.drain_until_ms.is_none());

    // The list was read, but the candidate is not published yet.
    change.progress(|progress| {
        progress.running = Some(LocatorGeneration::FIRST);
        progress.required = Some(BTreeSet::from([peer("worker")]));
    });
    let shown = status(&change)?;
    assert_eq!(shown.phase, Phase::Preparing);
    assert_eq!((shown.ready_peers, shown.required_peers), (None, Some(1)));

    let id = shown.change_id.ok_or("id")?;
    assert!(matches!(
        confirmed(&book, &"0".repeat(64)),
        Err(Error::StaleReview)
    ));
    let (_, digest) = confirmed(&book, &id)?;
    let revision = book.controller.snapshot()?.revision();
    book.controller.commit(revision, digest, DRAIN)?;
    let shown = status(&change)?;
    assert_eq!((shown.generation, shown.phase), (2, Phase::Committed));
    assert_eq!((shown.ready_peers, shown.required_peers), (Some(0), Some(1)));
    assert!(shown.change_id.is_none() && shown.drain_until_ms.is_some());
    assert!(matches!(confirmed(&book, &id), Err(Error::StaleReview)));

    let second = LocatorGeneration::new(2)?;
    change.progress(|progress| progress.running = Some(second));
    assert_eq!(status(&change)?.phase, Phase::Draining);
    // No peer reported the change, so the old address keeps draining.
    let drained = wanted(&change, &book, second)?.ok_or("drain")?;
    assert_eq!(drained.0, LocatorGeneration::FIRST);

    drop(book);
    change.close();
    let shown = status(&change)?;
    assert_eq!(shown.generation, 2);
    assert_eq!((shown.ready_peers, shown.required_peers), (None, None));
    // The next role can open the same journal now.
    assert!(fixture.open()?.is_some());
    Ok(())
}

#[test]
fn an_early_end_of_the_drain_needs_the_answer_of_every_required_peer() -> TestResult {
    let fixture = Fixture::new(true)?;
    let change = Change::new(fixture.open()?.ok_or("address")?);
    let book = change.book()?;
    book.prepare()?;
    let offer = book.controller.pending()?.ok_or("offer")?;
    let staged = book.controller.staged_checkpoint(&offer)?;
    let before = book.controller.snapshot()?;
    book.controller
        .commit(before.revision(), offer.offer.commitment()?, DRAIN)?;
    let after = book.controller.snapshot()?;
    let second = LocatorGeneration::new(2)?;
    let answer = |lineage, active_generation| Report {
        reply: HubAddressReply {
            lineage,
            active_generation,
            high_water: 2,
            staged_checkpoint: Some(staged),
        },
        launch: None,
    };
    change.progress(|progress| {
        progress.required = Some(BTreeSet::from([peer("a"), peer("b")]));
        progress
            .reports
            .insert(peer("a"), answer(after.lineage(), 2));
        progress
            .reports
            .insert(peer("b"), answer(before.lineage(), 1));
    });
    assert!(wanted(&change, &book, second)?.is_some());
    // A checkpoint without the launch it was reached on proves nothing.
    assert!(!reached(&answer(before.lineage(), 1), staged, |_| true));

    change.progress(|progress| {
        progress
            .reports
            .insert(peer("b"), answer(after.lineage(), 2));
    });
    assert!(wanted(&change, &book, second)?.is_none());
    assert!(book.is_retired(LocatorGeneration::FIRST)?);
    Ok(())
}
