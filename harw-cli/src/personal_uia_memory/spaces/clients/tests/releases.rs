//! Use of a fact by one model of the device, through the real enrollment,
//! exact proposal proofs, project pins and the release check of the frame.

use harw_protocol::uia::{
    ASSISTANT_MEMORY_RELEASE_SECONDS, AssistantMemoryGrantAction as Rights,
    AssistantMemoryGrantResult as RightsView, AssistantMemoryGrantRight as WireRight,
    AssistantMemoryGrantState as Standing, AssistantMemoryReleaseAction as Release,
    AssistantMemoryReleaseOffer as Offer, AssistantMemoryReleaseProcessor as Processor,
    AssistantMemoryReleaseResult as View, AssistantMemoryReleaseRow as Row,
};
use jiff::SignedDuration;

use super::super::super::tests::{scope, selector};
use super::{
    grants::{permitted, sharing},
    projects::{project_fixture, project_get, share},
    *,
};

const ORIGIN: &str = "https://api.example.org";

fn remote(provider: &str, model: &str, origin: &str, binding: &[u8]) -> Processor {
    Processor::Remote {
        provider: provider.into(),
        model: model.into(),
        origin: origin.into(),
        binding: ContentDigest::of(binding),
    }
}

fn cloud() -> Processor {
    remote("cloud", "large", ORIGIN, b"route")
}

fn offer(space: &str, processor: Processor) -> Offer {
    Offer {
        space: space.into(),
        fact: "label".into(),
        expected: 1,
        processor,
    }
}

fn enroll(f: &Fixture, id: &str, spaces: &[&str], view: bool, may: bool) -> TestResult {
    let mut action = ending(policy(f, spaces, view, true)?, None);
    if let Action::Clients(Command::Share { grant, .. }) = &mut action {
        *grant = may;
    }
    f.change(id, action, None)?;
    Ok(())
}

fn send(f: &Fixture, action: Release) -> TestResult<ResultView> {
    let sharing = sharing(f)?;
    Ok(visit(f, Some(sharing), Request::Release { action })?.result)
}

fn view(f: &Fixture, action: Release) -> TestResult<View> {
    let ResultView::Release { result } = send(f, action)? else {
        return Err("no release".into());
    };
    Ok(*result)
}

/// End, replaced right and proof of the proposal for this offer.
fn propose(
    f: &Fixture,
    offer: &Offer,
) -> TestResult<(Option<Timestamp>, Option<u64>, ContentDigest)> {
    let action = Release::Propose {
        offer: offer.clone(),
    };
    match view(f, action)? {
        View::Proposal {
            expires_at,
            replaces,
            proof,
            ..
        } => Ok((expires_at, replaces, proof)),
        _ => Err("wrong proposal".into()),
    }
}

fn approval(offer: &Offer, proof: ContentDigest) -> Release {
    Release::Approve {
        offer: offer.clone(),
        acknowledged: offer.processor.leaves_device(),
        proof,
    }
}

/// Revision of the new right.
fn approve(f: &Fixture, offer: &Offer) -> TestResult<u64> {
    let (_, _, proof) = propose(f, offer)?;
    match send(f, approval(offer, proof))? {
        ResultView::Changed {
            revision,
            replay: false,
        } => Ok(revision),
        _ => Err("not approved".into()),
    }
}

fn withdrawal(offer: &Offer, expected: u64) -> Release {
    Release::Withdraw {
        space: offer.space.clone(),
        fact: offer.fact.clone(),
        processor: offer.processor.clone(),
        expected,
    }
}

fn take(f: &Fixture, offer: &Offer) -> TestResult<String> {
    let action = Release::Take {
        offer: offer.clone(),
    };
    let reply = visit(f, Some(sharing(f)?), Request::Release { action })?;
    let ResultView::Release { result } = reply.result else {
        return Err("no release".into());
    };
    let View::Released {
        row,
        text,
        expires_at,
        ..
    } = *result
    else {
        return Err("no text".into());
    };
    let longest = SignedDuration::from_secs(ASSISTANT_MEMORY_RELEASE_SECONDS);
    assert_eq!(expires_at, reply.expires_at);
    assert!(expires_at.duration_since(reply.checked_at) <= longest);
    assert_eq!((&row.space, &row.fact), (&offer.space, &offer.fact));
    Ok(text)
}

fn listed(f: &Fixture) -> TestResult<Vec<Row>> {
    match view(f, Release::List { offset: 0 })? {
        View::List { rows, .. } => Ok(rows),
        _ => Err("no list".into()),
    }
}

fn stored(state: &State) -> usize {
    let grants = state.grants.values();
    grants.filter(|grant| grant.release.is_some()).count()
}

#[test]
fn viewing_a_fact_never_releases_it_and_an_approval_holds_until_withdrawn() -> TestResult {
    let f = permitted()?;
    let phone = offer("a", Processor::OnDevice);
    assert!(visit(&f, Some(sharing(&f)?), get()).is_ok());
    assert!(take(&f, &phone).is_err());
    // The right of the host model is another one.
    f.allow("infer-a", Right::Inference, "a")?;
    assert!(take(&f, &phone).is_err());

    let before = f.state()?.revision;
    let (end, replaces, _) = propose(&f, &phone)?;
    assert_eq!((end, replaces), (None, None));
    assert_eq!(f.state()?.revision, before);
    assert!(listed(&f)?.is_empty());
    let revision = approve(&f, &phone)?;
    for _ in 0..2 {
        assert_eq!(take(&f, &phone)?, DIRECT);
    }
    let rows = listed(&f)?;
    let [row] = rows.as_slice() else {
        return Err("one release".into());
    };
    assert!(row.offer == phone && !row.project);
    assert_eq!(
        (row.state, row.expires_at, row.revision),
        (Standing::Active, None, revision)
    );
    // A new approval replaces the earlier one.
    assert_eq!(propose(&f, &phone)?.1, Some(revision));
    Ok(())
}

#[test]
fn every_destination_and_revision_needs_its_own_approval() -> TestResult {
    let f = permitted()?;
    let phone = offer("a", Processor::OnDevice);
    let away = offer("a", cloud());
    let first = approve(&f, &away)?;
    assert_eq!(take(&f, &away)?, DIRECT);
    for other in [
        Processor::OnDevice,
        remote("other", "large", ORIGIN, b"route"),
        remote("cloud", "small", ORIGIN, b"route"),
        remote("cloud", "large", "https://api.example.net", b"route"),
        remote("cloud", "large", ORIGIN, b"another route"),
    ] {
        assert!(take(&f, &offer("a", other)).is_err());
    }
    let mut later = away.clone();
    later.expected = 2;
    assert!(take(&f, &later).is_err());
    assert!(propose(&f, &later).is_err());

    let second = approve(&f, &phone)?;
    assert_eq!(listed(&f)?.len(), 2);
    assert!(matches!(
        send(&f, withdrawal(&away, second))?,
        ResultView::Conflict { current_revision: Some(revision) } if revision == first
    ));
    assert!(matches!(
        send(&f, withdrawal(&away, first))?,
        ResultView::Changed { replay: false, .. }
    ));
    assert!(take(&f, &away).is_err());
    assert_eq!(take(&f, &phone)?, DIRECT);
    assert!(matches!(
        send(&f, withdrawal(&phone, second))?,
        ResultView::Changed { replay: false, .. }
    ));
    assert!(listed(&f)?.is_empty());
    Ok(())
}

#[test]
fn an_approval_needs_the_switch_the_view_and_the_proof_of_its_proposal() -> TestResult {
    let f = permitted()?;
    let phone = offer("a", Processor::OnDevice);
    let (_, _, proof) = propose(&f, &phone)?;
    for (id, view, may) in [("no-switch", true, false), ("no-view", false, true)] {
        enroll(&f, id, &["a"], view, may)?;
        assert!(propose(&f, &phone).is_err());
        assert!(send(&f, approval(&phone, proof)).is_err());
        assert!(take(&f, &phone).is_err());
        let View::List {
            can_release: false, ..
        } = self::view(&f, Release::List { offset: 0 })?
        else {
            return Err("offered".into());
        };
    }
    enroll(&f, "both", &["a"], true, true)?;
    // A proof of an earlier enrollment is worth nothing now.
    for stale in [proof, ContentDigest::of(b"guess")] {
        assert!(matches!(
            send(&f, approval(&phone, stale))?,
            ResultView::Conflict {
                current_revision: None
            }
        ));
    }
    let (_, _, proof) = propose(&f, &phone)?;
    // The same proof never fits another destination.
    assert!(matches!(
        send(&f, approval(&offer("a", cloud()), proof))?,
        ResultView::Conflict { .. }
    ));
    let ResultView::Changed {
        revision,
        replay: false,
    } = send(&f, approval(&phone, proof))?
    else {
        return Err("not approved".into());
    };
    let count = f.state()?.revision;
    let again = || -> TestResult<bool> {
        Ok(matches!(
            send(&f, approval(&phone, proof))?,
            ResultView::Changed { replay: true, .. }
        ))
    };
    assert!(again()?);
    assert_eq!(f.state()?.revision, count);
    send(&f, withdrawal(&phone, revision))?;
    assert!(again()?);
    assert_eq!(stored(&f.state()?), 0);
    assert!(take(&f, &phone).is_err());
    Ok(())
}

#[test]
fn a_release_ends_with_its_read_right_record_and_selection() -> TestResult {
    let phone = offer("a", Processor::OnDevice);
    let cases: [(&str, Action, Option<&str>, bool); 6] = [
        ("read", Action::Revoke(scope(Right::Read, "a")), None, false),
        ("edit", write("a", 1, None), Some(HIDDEN), false),
        (
            "forget",
            Action::Forget {
                selector: selector("a"),
                expected_revision: 1,
            },
            None,
            false,
        ),
        (
            "selection",
            Action::Select {
                read: Vec::new(),
                write: Some("a".into()),
                expected_revision: 1,
            },
            None,
            true,
        ),
        (
            "offline",
            Action::Availability {
                space: "a".into(),
                online: false,
            },
            None,
            true,
        ),
        (
            "host",
            Action::Revoke(GrantScope::release(
                &selector("a").checked()?,
                &Processor::OnDevice,
            )?),
            None,
            false,
        ),
    ];
    for (id, change, body, kept) in cases {
        let f = permitted()?;
        let revision = approve(&f, &phone)?;
        f.change(id, change, body)?;
        assert!(take(&f, &phone).is_err(), "{id}");
        assert_eq!(stored(&f.state()?), usize::from(kept), "{id}");
        assert_eq!(listed(&f)?.len(), usize::from(kept), "{id}");
        if kept {
            // The owner can still take it back.
            assert!(matches!(
                send(&f, withdrawal(&phone, revision))?,
                ResultView::Changed { replay: false, .. }
            ));
            assert_eq!(stored(&f.state()?), 0);
        }
    }
    // A renewed read right is another one.
    let f = permitted()?;
    approve(&f, &phone)?;
    f.allow("read-again", Right::Read, "a")?;
    assert!(take(&f, &phone).is_err());
    assert_eq!(stored(&f.state()?), 0);
    Ok(())
}

#[test]
fn a_withdrawal_stops_a_prepared_text_before_its_frame() -> TestResult {
    let f = permitted()?;
    let phone = offer("a", Processor::OnDevice);
    let revision = approve(&f, &phone)?;
    let c = f.context(true);
    let action = Release::Take {
        offer: phone.clone(),
    };
    let req = request(&f, Some(sharing(&f)?), Request::Release { action })?;
    let until = c.send.ok_or("grant")?.expires_at;
    let (reply, snapshot) = provider::review(&c, digest(c.record())?, until, &req, || Ok(()))?;
    send(&f, withdrawal(&phone, revision))?;
    let sent = Cell::new(false);
    let released = provider::release(
        &c,
        &f.namespace()?,
        &snapshot,
        reply.expires_at,
        || Ok(()),
        &mut || {
            sent.set(true);
            Ok(())
        },
    );
    assert!(released.is_err() && !sent.get());
    Ok(())
}

#[test]
fn a_dated_read_right_ends_the_release_and_the_proposal_says_so() -> TestResult {
    let f = permitted()?;
    let end = Timestamp::now().checked_add(SignedDuration::from_hours(1))?;
    let short = f.expiring(scope(Right::Read, "a"), Some(end));
    f.change("short", short, None)?;
    let phone = offer("a", Processor::OnDevice);
    assert_eq!(propose(&f, &phone)?.0, Some(end));
    approve(&f, &phone)?;
    assert!(take(&f, &phone).is_ok());
    let rows = listed(&f)?;
    assert!(rows.len() == 1 && rows[0].expires_at == Some(end));

    let mut later = f.context(true);
    later.now = end.checked_add(SignedDuration::from_hours(1))?;
    let until = later.send.ok_or("grant")?.expires_at;
    let ask = |action| -> TestResult<ResultView> {
        let req = request(&f, Some(sharing(&f)?), Request::Release { action })?;
        let binding = digest(later.record())?;
        Ok(provider::review(&later, binding, until, &req, || Ok(()))?
            .0
            .result)
    };
    let expired = Release::Take {
        offer: phone.clone(),
    };
    assert!(ask(expired).is_err());
    let ResultView::Release { result } = ask(Release::List { offset: 0 })? else {
        return Err("no release".into());
    };
    let View::List { rows, .. } = *result else {
        return Err("no list".into());
    };
    assert!(rows.len() == 1 && rows[0].state == Standing::Expired);
    Ok(())
}

#[test]
fn a_derived_record_is_never_released() -> TestResult {
    let f = permitted()?;
    f.create("c")?;
    f.select(&["a", "c"], "c", 1)?;
    f.allow("write-c", Right::Write, "c")?;
    f.allow("derive-c", Right::Derive, "a")?;
    f.change("derived", write("c", 0, Some("a:label")), Some(HIDDEN))?;
    f.allow("read-c", Right::Read, "c")?;
    enroll(&f, "both", &["a", "c"], true, true)?;
    let derived = offer("c", Processor::OnDevice);
    assert!(propose(&f, &derived).is_err());
    assert!(send(&f, approval(&derived, ContentDigest::of(b"guess"))).is_err());
    assert!(take(&f, &derived).is_err());
    // Also not below the enrollment.
    let state = f.state()?;
    let next = NonZeroU64::new(state.revision + 1).ok_or("revision")?;
    let context = f.context(true);
    let review = |space: &str| -> TestResult<bool> {
        let selector = selector(space).checked()?;
        Ok(state
            .review_release(&context, &selector, &Processor::OnDevice, next)
            .is_ok())
    };
    assert!(review("a")? && !review("c")?);
    Ok(())
}

fn granting_project() -> TestResult<(Fixture, std::path::PathBuf)> {
    let (f, repo) = project_fixture()?;
    let mut action = share(&f, true)?;
    if let Action::Clients(Command::Share { grant, .. }) = &mut action {
        *grant = true;
    }
    f.change("share-project", action, None)?;
    Ok((f, repo))
}

#[test]
fn only_a_pinned_fact_of_an_ordinary_project_is_released() -> TestResult {
    let phone = offer("repo", Processor::OnDevice);
    let (f, repo) = granting_project()?;
    assert!(take(&f, &phone).is_err());
    let revision = approve(&f, &phone)?;
    let ResultView::Record { text: shown, .. } =
        visit(&f, Some(sharing(&f)?), project_get())?.result
    else {
        return Err("no record".into());
    };
    assert_eq!(take(&f, &phone)?, shown);
    let rows = listed(&f)?;
    assert!(rows.len() == 1 && rows[0].project && rows[0].state == Standing::Active);
    // Another mounted and readable fact without a pin stays unknown.
    let mut sibling = phone.clone();
    sibling.fact = "sibling".into();
    assert!(propose(&f, &sibling).is_err());
    assert!(take(&f, &sibling).is_err());
    let home = f.context(true).home;
    harw_home::untrust_project(home, &repo)?;
    harw_home::trust_project(home, &repo)?;
    assert!(take(&f, &phone).is_err());
    assert!(propose(&f, &phone).is_err());
    let rows = listed(&f)?;
    assert!(rows.len() == 1 && rows[0].state == Standing::Ended);
    assert!(matches!(
        send(&f, withdrawal(&phone, revision))?,
        ResultView::Changed { replay: false, .. }
    ));
    assert_eq!(stored(&f.state()?), 0);

    // Without the registry nothing proves that the project has no memory of
    // its own.
    let (f, _) = granting_project()?;
    approve(&f, &phone)?;
    assert!(take(&f, &phone).is_ok());
    let registry = harw_home::project_registry_path(f.context(true).home);
    std::fs::create_dir_all(registry.parent().ok_or("parent")?)?;
    std::fs::write(&registry, "not a registry")?;
    assert!(take(&f, &phone).is_err());
    assert!(listed(&f)?.iter().all(|row| row.state == Standing::Ended));
    Ok(())
}

#[test]
fn older_lists_and_binaries_never_meet_an_unknown_right() -> TestResult {
    let f = permitted()?;
    let text = serde_json::to_string(&f.state()?)?;
    assert!(!text.contains("device_inference") && !text.contains("\"release\""));

    approve(&f, &offer("a", Processor::OnDevice))?;
    let action = Request::Rights {
        action: Rights::List { offset: 0 },
    };
    let ResultView::Rights { result } = visit(&f, Some(sharing(&f)?), action)?.result else {
        return Err("no rights".into());
    };
    let RightsView::List { rows, .. } = *result else {
        return Err("no list".into());
    };
    let held: Vec<_> = rows
        .iter()
        .filter(|row| row.fact.is_some())
        .flat_map(|row| row.held.iter().map(|held| held.right))
        .collect();
    assert_eq!(held, [WireRight::Read]);

    // An older binary knows neither the right nor its field.
    let state = f.state()?;
    let text = serde_json::to_string(&state)?;
    assert!(serde_json::from_str::<State>(&text)?.valid(&f.namespace()?));
    let unknown = text.replace("device_inference", "later_right");
    assert_ne!(unknown, text);
    assert!(serde_json::from_str::<State>(&unknown).is_err());

    for processor in [None, Some(cloud())] {
        let mut state = f.state()?;
        assert!(state.valid(&f.namespace()?));
        let mut grants = state.grants.values_mut();
        let grant = grants
            .find(|grant| grant.release.is_some())
            .ok_or("release")?;
        grant.release = processor;
        assert!(!state.valid(&f.namespace()?));
    }
    Ok(())
}

#[test]
fn the_host_withdraws_a_release_but_never_grants_one() -> TestResult {
    let f = permitted()?;
    let target = || -> TestResult<GrantScope> {
        Ok(GrantScope::release(
            &selector("a").checked()?,
            &Processor::OnDevice,
        )?)
    };
    assert!(matches!(
        f.prepare(f.grant(target()?), None),
        Err(HostError::Denied(text)) if text.contains("nur das Gerät")
    ));
    let phone = offer("a", Processor::OnDevice);
    approve(&f, &phone)?;
    let report = f.prepare(Action::Inspect(selector("a")), None)?;
    let row = report["grants"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["right"] == "device_inference"))
        .ok_or("release")?;
    assert_eq!(row["processor"], json!({"kind": "on_device"}));
    let scope = GrantScope {
        destination: row["destination"].as_str().map(str::to_owned),
        ..target()?
    };
    f.change("host-revoke", Action::Revoke(scope), None)?;
    assert!(take(&f, &phone).is_err());
    assert!(listed(&f)?.is_empty());
    Ok(())
}
