//! Rights from the client, through the real enrollment, exact proposal
//! proofs and the release check. The fixture has no confirmed model, so only
//! the host grants a disclosure here.

use harw_protocol::uia::{
    AssistantMemoryGrantAction as Rights, AssistantMemoryGrantOffer as Offer,
    AssistantMemoryGrantResult as View, AssistantMemoryGrantRight as WireRight,
    AssistantMemoryGrantRow as Row, AssistantMemoryGrantState as Standing,
};
use jiff::SignedDuration;

use super::super::super::tests::scope;
use super::*;

fn permitting(f: &Fixture, spaces: &[&str]) -> TestResult<Action> {
    let mut action = ending(policy(f, spaces, true, true)?, None);
    if let Action::Clients(Command::Share { grant, .. }) = &mut action {
        *grant = true;
    }
    Ok(action)
}

/// A device with an endless grant that may give itself rights on `a`.
pub(super) fn permitted() -> TestResult<Fixture> {
    let f = prepared(Fixture::until_revoked(Mode::Hosted)?)?;
    let shared = f.change("rights", permitting(&f, &["a"])?, None)?;
    assert_eq!(shared["details"]["disclosure_grants"], true);
    Ok(f)
}

pub(super) fn sharing(f: &Fixture) -> TestResult<NonZeroU64> {
    let slot = f.context(true).identity.slot()?;
    let state = f.state()?;
    Ok(state.clients.get(&slot).ok_or("enrollment")?.revision)
}

fn send(f: &Fixture, action: Rights) -> TestResult<ResultView> {
    let sharing = sharing(f)?;
    Ok(visit(f, Some(sharing), Request::Rights { action })?.result)
}

fn offer(space: &str, right: WireRight) -> Offer {
    Offer {
        space: space.into(),
        fact: (right != WireRight::Write).then(|| "label".into()),
        right,
        device: None,
        expires_at: None,
    }
}

fn approve(right: WireRight, proof: ContentDigest) -> Rights {
    Rights::Approve {
        offer: offer("a", right),
        acknowledged: right.discloses(),
        proof,
    }
}

fn withdraw(right: WireRight, expected: u64) -> Rights {
    let Offer { space, fact, .. } = offer("a", right);
    Rights::Withdraw {
        space,
        fact,
        right,
        expected,
    }
}

fn proposed(f: &Fixture, right: WireRight) -> TestResult<ContentDigest> {
    let action = Rights::Propose {
        offer: offer("a", right),
    };
    let ResultView::Rights { result } = send(f, action)? else {
        return Err("missing proposal".into());
    };
    match *result {
        View::Proposal {
            expires_at: None,
            provider: None,
            proof,
            ..
        } => Ok(proof),
        _ => Err("wrong proposal".into()),
    }
}

fn rows(f: &Fixture) -> TestResult<Vec<Row>> {
    let ResultView::Rights { result } = send(f, Rights::List { offset: 0 })? else {
        return Err("missing rights".into());
    };
    match *result {
        View::List { rows, .. } => Ok(rows),
        View::Proposal { .. } => Err("wrong rights".into()),
    }
}

/// State and revision of one held right on `a`.
fn held(rows: &[Row], right: WireRight) -> Option<(Standing, u64)> {
    rows.iter()
        .filter(|row| row.space == "a")
        .flat_map(|row| &row.held)
        .find(|held| held.right == right)
        .map(|held| (held.state, held.revision))
}

fn changed(result: &ResultView, replayed: bool) -> bool {
    matches!(result, ResultView::Changed { replay, .. } if *replay == replayed)
}

#[test]
fn a_device_without_the_switch_lists_and_withdraws_but_grants_nothing() -> TestResult {
    let f = fixture()?;
    f.change("plain", policy(&f, &["a"], false, true)?, None)?;
    // An enrollment of an earlier version reads the same way.
    let slot = f.context(true).identity.slot()?;
    let text = serde_json::to_string(f.state()?.clients.get(&slot).ok_or("enrollment")?)?;
    for added in ["\"grant\":", "\"proposals\":", "\"retired\":"] {
        assert!(!text.contains(added));
    }
    assert!(!serde_json::from_str::<Enrollment>(&text)?.grant);

    let ResultView::Rights { result } = send(&f, Rights::List { offset: 0 })? else {
        return Err("missing rights".into());
    };
    let View::List {
        can_grant: false,
        rows,
        next_offset: None,
        ..
    } = *result
    else {
        return Err("wrong rights".into());
    };
    assert!(rows.iter().all(|row| row.available.is_empty()));
    let (state, revision) = held(&rows, WireRight::Write).ok_or("write right")?;
    assert_eq!(state, Standing::Active);
    for right in [WireRight::Read, WireRight::Write] {
        let propose = Rights::Propose {
            offer: offer("a", right),
        };
        assert!(send(&f, propose).is_err());
        assert!(send(&f, approve(right, ContentDigest::of(b"guess"))).is_err());
    }
    assert!(changed(
        &send(&f, withdraw(WireRight::Write, revision))?,
        false
    ));
    let state = f.state()?;
    assert!(
        state
            .grants
            .values()
            .all(|grant| grant.scope.right != Right::Write)
    );
    Ok(())
}

#[test]
fn an_approved_right_has_no_end_and_its_proof_works_only_once() -> TestResult {
    let f = permitted()?;
    let before = sharing(&f)?;
    let (_, revision) = held(&rows(&f)?, WireRight::Read).ok_or("read right")?;
    assert!(changed(
        &send(&f, withdraw(WireRight::Read, revision))?,
        false
    ));
    assert!(changed(
        &send(&f, withdraw(WireRight::Read, revision))?,
        true
    ));
    assert!(held(&rows(&f)?, WireRight::Read).is_none());
    // A model right needs the read right first.
    let infer = Rights::Propose {
        offer: offer("a", WireRight::Inference),
    };
    assert!(send(&f, infer).is_err());

    let proof = proposed(&f, WireRight::Read)?;
    assert!(held(&rows(&f)?, WireRight::Read).is_none());
    let guess = approve(WireRight::Read, ContentDigest::of(b"guess"));
    assert!(matches!(
        send(&f, guess)?,
        ResultView::Conflict {
            current_revision: None
        }
    ));
    let other = NonZeroU64::new(before.get() + 1);
    let action = approve(WireRight::Read, proof);
    assert!(visit(&f, other, Request::Rights { action }).is_err());
    assert!(changed(&send(&f, approve(WireRight::Read, proof))?, false));
    let count = f.state()?.revision;
    assert!(changed(&send(&f, approve(WireRight::Read, proof))?, true));
    assert_eq!(f.state()?.revision, count);
    let listed = rows(&f)?;
    let read = listed
        .iter()
        .flat_map(|row| &row.held)
        .find(|held| held.right == WireRight::Read)
        .ok_or("read right")?;
    assert_eq!((read.state, read.expires_at), (Standing::Active, None));
    // Rights never change the enrollment itself.
    assert_eq!(sharing(&f)?, before);
    Ok(())
}

#[test]
fn a_change_after_the_proposal_needs_another_one() -> TestResult {
    let f = permitted()?;
    let (_, revision) = held(&rows(&f)?, WireRight::Write).ok_or("write right")?;
    send(&f, withdraw(WireRight::Write, revision))?;
    let proof = proposed(&f, WireRight::Write)?;
    f.allow("read-again", Right::Read, "a")?;
    assert!(matches!(
        send(&f, approve(WireRight::Write, proof))?,
        ResultView::Conflict { .. }
    ));
    assert!(held(&rows(&f)?, WireRight::Write).is_none());
    let proof = proposed(&f, WireRight::Write)?;
    assert!(changed(&send(&f, approve(WireRight::Write, proof))?, false));
    assert!(held(&rows(&f)?, WireRight::Write).is_some());
    Ok(())
}

#[test]
fn foreign_derived_and_offline_records_are_never_offered() -> TestResult {
    let f = prepared(Fixture::until_revoked(Mode::Hosted)?)?;
    f.create("c")?;
    f.select(&["a", "c"], "c", 1)?;
    f.allow("write-c", Right::Write, "c")?;
    f.allow("derive-c", Right::Derive, "a")?;
    f.change("derived", write("c", 0, Some("a:label")), Some(HIDDEN))?;
    let read = |space| Rights::Propose {
        offer: offer(space, WireRight::Read),
    };
    f.change("only-a", permitting(&f, &["a"])?, None)?;
    assert!(rows(&f)?.iter().all(|row| row.space == "a"));
    assert!(send(&f, read("c")).is_err());
    f.change("both", permitting(&f, &["a", "c"])?, None)?;
    assert!(
        rows(&f)?
            .iter()
            .all(|row| row.space == "a" || row.fact.is_none())
    );
    assert!(send(&f, read("c")).is_err());
    assert!(send(&f, read("a")).is_ok());

    let offline = Action::Availability {
        space: "a".into(),
        online: false,
    };
    f.change("offline", offline, None)?;
    assert!(send(&f, read("a")).is_err());
    let listed = rows(&f)?;
    assert!(
        listed
            .iter()
            .filter(|row| row.space == "a")
            .all(|row| row.available.is_empty())
    );
    // The owner can still take a right back.
    let (_, revision) = held(&listed, WireRight::Read).ok_or("read right")?;
    assert!(changed(
        &send(&f, withdraw(WireRight::Read, revision))?,
        false
    ));
    Ok(())
}

#[test]
fn an_edit_ends_the_rights_and_only_offers_them_again() -> TestResult {
    let f = permitted()?;
    let save = Request::Save {
        space: "a".into(),
        fact: "label".into(),
        expected: 1,
        text: "The new color is red.".into(),
    };
    assert!(changed(&visit(&f, Some(sharing(&f)?), save)?.result, false));
    let label = |rows: Vec<Row>| rows.into_iter().find(|row| row.fact.is_some());
    let row = label(rows(&f)?).ok_or("record")?;
    assert_eq!(row.revision, Some(2));
    assert!(row.held.iter().all(|held| held.state != Standing::Active));
    assert_eq!(row.available, [WireRight::Read]);
    assert_eq!(row.renew, [WireRight::Read]);
    assert!(visit(&f, Some(sharing(&f)?), get()).is_err());

    let proof = proposed(&f, WireRight::Read)?;
    assert!(changed(&send(&f, approve(WireRight::Read, proof))?, false));
    let row = label(rows(&f)?).ok_or("record")?;
    assert!(row.available.is_empty() && row.renew.is_empty());
    assert!(visit(&f, Some(sharing(&f)?), get()).is_ok());
    Ok(())
}

#[test]
fn an_expired_right_stays_listed_until_it_is_withdrawn() -> TestResult {
    let f = permitted()?;
    let hour = SignedDuration::from_hours(1);
    let end = Timestamp::now().checked_add(hour)?;
    let short = f.expiring(scope(Right::Read, "a"), Some(end));
    f.change("short", short, None)?;
    let mut later = f.context(true);
    later.now = end.checked_add(hour)?;
    let until = later.send.ok_or("grant")?.expires_at;
    let ask = |action| -> TestResult<ResultView> {
        let req = request(&f, Some(sharing(&f)?), Request::Rights { action })?;
        let binding = digest(later.record())?;
        Ok(provider::review(&later, binding, until, &req, || Ok(()))?
            .0
            .result)
    };
    let ResultView::Rights { result } = ask(Rights::List { offset: 0 })? else {
        return Err("missing rights".into());
    };
    let View::List { rows, .. } = *result else {
        return Err("wrong rights".into());
    };
    let (state, revision) = held(&rows, WireRight::Read).ok_or("read right")?;
    assert_eq!(state, Standing::Expired);
    assert!(rows.iter().any(|row| row.available == [WireRight::Read]));
    assert!(changed(&ask(withdraw(WireRight::Read, revision))?, false));
    assert!(held(&self::rows(&f)?, WireRight::Read).is_none());
    Ok(())
}

#[test]
fn a_disclosure_without_the_approved_model_is_no_active_right() -> TestResult {
    let f = permitted()?;
    f.allow("infer-a", Right::Inference, "a")?;
    let (state, revision) = held(&rows(&f)?, WireRight::Inference).ok_or("model right")?;
    assert_eq!(state, Standing::ModelChanged);
    let propose = Rights::Propose {
        offer: offer("a", WireRight::Inference),
    };
    assert!(send(&f, propose).is_err());
    let guess = approve(WireRight::Inference, ContentDigest::of(b"guess"));
    assert!(send(&f, guess).is_err());
    assert!(changed(
        &send(&f, withdraw(WireRight::Inference, revision))?,
        false
    ));
    assert!(held(&rows(&f)?, WireRight::Read).is_some());
    Ok(())
}

#[test]
fn a_proposal_for_another_device_grants_nothing_and_lapses() -> TestResult {
    let f = permitted()?;
    let context = f.context(true);
    let slot = context.identity.slot()?;
    let mut member = context.holder().clone();
    member.device = DeviceId::try_from_str("other-device")?;
    let other = Identity::from_member(&member);
    let hour = SignedDuration::from_hours(1);
    let valid_until = context.now.checked_add(hour)?;
    let mut state = f.state()?;
    let own = state.clients.get_mut(&slot).ok_or("enrollment")?;
    let slots = own.cleanup_slots();
    own.proposals.push(super::super::grants::Proposal {
        target: other.clone(),
        scope: scope(Right::Read, "a"),
        expires_at: None,
        valid_until,
    });
    assert_eq!(own.cleanup_slots(), slots + 1);
    assert!(state.valid(&f.namespace()?));
    assert!(
        state
            .grants
            .values()
            .all(|grant| grant.identity == context.identity)
    );

    let there = |now| Context {
        owner: MemoryOwner::Installed {
            catalog: context.record(),
            member: &member,
        },
        identity: other.clone(),
        now,
        ..f.context(true)
    };
    let own = state.clients.get(&slot).ok_or("enrollment")?;
    assert!(own.proposed_to(&context).is_empty());
    assert_eq!(own.proposed_to(&there(context.now)).len(), 1);
    assert!(own.proposed_to(&there(valid_until)).is_empty());
    let status = state.client_status(&there(context.now))?;
    let command = status["proposals"][0]["command"].as_str();
    let command = command.ok_or("command")?;
    assert!(command.contains("--device other-device") && command.contains("--right read"));

    // The grant of the operator settles exactly this proposal.
    state.settle_proposal(&other, &scope(Right::Write, "a"));
    let left = |state: &State| state.clients.get(&slot).map(|own| own.proposals.len());
    assert_eq!(left(&state), Some(1));
    state.settle_proposal(&other, &scope(Right::Read, "a"));
    assert_eq!(left(&state), Some(0));
    Ok(())
}
