use std::{fs, os::unix::fs::PermissionsExt as _};

use harw_protocol::uia::{AssistantInstanceId, AssistantScope, DefinitionRef};
use harw_session_host::uia_catalog::PersonalUiaLifecycle;
use harw_types::{NodeId, SessionId, TenantId};

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub(in crate::personal_uia_lifecycle) fn paused_record(
    name: &str,
) -> TestResult<PersonalUiaRecord> {
    let node = NodeId::try_from_str("coordinator")?;
    Ok(PersonalUiaRecord {
        created_at: None,
        lifecycle: PersonalUiaLifecycle {
            state: PersonalUiaState::Paused,
            ..Default::default()
        },
        profile_policy: None,
        instance: AssistantInstanceKey {
            instance_id: AssistantInstanceId::parse(name)?,
            scope: AssistantScope {
                issuer: node.clone(),
                issuer_key_fingerprint: [1; 32],
                tenant: TenantId::try_from_str("tenant")?,
                user_id: "owner".to_owned(),
            },
        },
        coordinator_node: node,
        coordinator_key: [1; 32],
        canonical_session: SessionId::try_from_str("session")?,
        definition: DefinitionRef {
            id: "harwness.agent.fixture-uia@1".to_owned(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"definition"),
        },
        config_revision: NonZeroU64::MIN,
        model_route: None,
    })
}

fn empty<T>() -> Source<T> {
    Source::Known { items: Vec::new() }
}

fn nothing() -> RetirementInventory {
    RetirementInventory {
        jobs: empty(),
        device_grants: empty(),
        peer_grants: empty(),
        groups: empty(),
        triggers: empty(),
        outreach: empty(),
        defense: empty(),
        shared: empty(),
        exports: empty(),
        recovery: empty(),
    }
}

fn item(work: &str, settleable: bool) -> WorkItem {
    WorkItem {
        work: work.to_owned(),
        kind: WorkKind::Cycle,
        state: OpenWorkState::Running,
        attempt: 1,
        settleable,
    }
}

fn with_work(items: Vec<WorkItem>) -> RetirementInventory {
    RetirementInventory {
        jobs: Source::Known { items },
        ..nothing()
    }
}

type AreaOf = fn(&mut RetirementInventory) -> &mut Source<Holding>;

const AREAS: [(&str, AreaOf); 9] = [
    ("device_grants", |all| &mut all.device_grants),
    ("peer_grants", |all| &mut all.peer_grants),
    ("groups", |all| &mut all.groups),
    ("triggers", |all| &mut all.triggers),
    ("outreach", |all| &mut all.outreach),
    ("defense", |all| &mut all.defense),
    ("shared", |all| &mut all.shared),
    ("exports", |all| &mut all.exports),
    ("recovery", |all| &mut all.recovery),
];

#[test]
fn an_unreadable_area_is_named_and_never_looks_empty() -> TestResult {
    let known = nothing();
    assert!(known.unreadable().is_empty());
    known.require_readable()?;
    assert_eq!(json!(known)["jobs"], json!({"state": "known", "items": []}));
    for (name, area) in AREAS {
        let mut inventory = nothing();
        *area(&mut inventory) = Source::Unknown;
        assert_eq!(inventory.unreadable(), [name]);
        assert_eq!(json!(inventory)[name], json!({"state": "unknown"}));
        assert_ne!(inventory.digest()?, known.digest()?);
        assert!(inventory.require_readable().is_err());
        assert!(inventory.require_ended(&BTreeSet::new()).is_err());
    }
    let mut inventory = nothing();
    inventory.jobs = Source::Unknown;
    assert_eq!(inventory.unreadable(), ["jobs"]);
    assert_eq!(open_work(&inventory, &BTreeMap::new()), Value::Null);
    let failed: Source<Holding> = Source::join([Some(Vec::new()), None]);
    assert!(failed.known().is_none());
    Ok(())
}

#[test]
fn every_area_and_claim_belongs_to_the_reviewed_digest() -> TestResult {
    let mut seen = BTreeSet::from([nothing().digest()?]);
    for (_, area) in AREAS {
        let mut inventory = nothing();
        *area(&mut inventory) = Source::Known {
            items: vec![Holding::ends("fixture", "one")],
        };
        assert!(seen.insert(inventory.digest()?));
    }
    let running = with_work(vec![item("one", true)]);
    assert!(seen.insert(running.digest()?));
    // A later claim is another review. A heartbeat has no field in this row.
    let mut claimed = item("one", true);
    claimed.attempt = 2;
    assert!(seen.insert(with_work(vec![claimed]).digest()?));

    let mut reordered = with_work(vec![item("two", true), item("one", true)]);
    reordered.sort();
    let sorted = with_work(vec![item("one", true), item("two", true)]);
    assert_eq!(reordered.digest()?, sorted.digest()?);
    let mut ambiguous = with_work(vec![item("one", true), item("one", false)]);
    ambiguous.sort();
    assert_eq!(ambiguous.unreadable(), ["jobs"]);
    Ok(())
}

#[test]
fn a_grant_shows_its_term_without_a_clock_label() -> TestResult {
    let expired = Holding {
        term: Some(GrantTerm::new(Some(Timestamp::UNIX_EPOCH))),
        ..Holding::ends("device_grant", "phone")
    };
    let value = json!(expired);
    assert_eq!(value["expires_at"], json!(Timestamp::UNIX_EPOCH));
    assert_eq!(value["after"], "ends");
    assert!(value.get("state").is_none());
    let permanent = Holding {
        term: Some(GrantTerm::new(Some(Timestamp::MAX))),
        ..Holding::ends("device_grant", "laptop")
    };
    assert_eq!(json!(permanent)["until_revoked"], true);
    Ok(())
}

#[test]
fn open_work_needs_an_exact_decision() -> TestResult {
    let inventory = with_work(vec![item("local", true), item("remote", false)]);
    let resolve = |open_work, decisions: &[(&str, OpenWork)]| {
        RetirementChoices {
            open_work,
            decisions: decisions
                .iter()
                .map(|(work, choice)| ((*work).to_owned(), *choice))
                .collect(),
        }
        .resolve(&inventory)
    };
    assert_eq!(resolve(None, &[])?.undecided, ["local", "remote"]);
    // The default cannot end work of another host.
    let settled = resolve(Some(OpenWork::Settle), &[])?;
    assert_eq!(settled.undecided, ["remote"]);
    assert_eq!(settled.decided["local"], OpenWork::Settle);
    let mixed = resolve(Some(OpenWork::Keep), &[("local", OpenWork::Settle)])?;
    assert!(mixed.undecided.is_empty());
    assert_eq!(mixed.decided["local"], OpenWork::Settle);
    assert_eq!(mixed.decided["remote"], OpenWork::Keep);
    assert!(resolve(None, &[("other", OpenWork::Keep)]).is_err());
    let refused = resolve(None, &[("remote", OpenWork::Settle)]);
    assert!(matches!(refused, Err(HostError::Denied(text)) if text.contains("remote")));
    assert_eq!(resolve(None, &[])?.decided, BTreeMap::new());
    Ok(())
}

#[test]
fn only_the_schedule_of_kept_work_may_remain() -> TestResult {
    let row = || Holding {
        work: Some("one".to_owned()),
        ..Holding::ends("fixture", "row")
    };
    let keep = BTreeSet::from(["one".to_owned()]);
    let mut inventory = with_work(vec![item("one", true)]);
    inventory.triggers = Source::Known { items: vec![row()] };
    inventory.require_ended(&keep)?;
    assert!(inventory.require_ended(&BTreeSet::new()).is_err());
    inventory.peer_grants = Source::Known { items: vec![row()] };
    assert!(inventory.require_ended(&keep).is_err());
    inventory.peer_grants = empty();
    inventory.outreach = Source::Known {
        items: vec![Holding::kept("outreach_event", "uncertain")],
    };
    inventory.require_ended(&keep)?;
    // A release works only through an active assistant.
    inventory.groups = Source::Known {
        items: vec![Holding::ends("group_release", "phone")],
    };
    inventory.require_ended(&keep)?;
    Ok(())
}

#[test]
fn protection_and_memory_rights_must_be_gone_before_the_tombstone() -> TestResult {
    let row = |end| right("defense_assignment", "a".to_owned(), 2, end);
    let permanent = json!(row(Timestamp::MAX));
    assert_eq!(permanent["revision"], 2);
    assert_eq!(permanent["until_revoked"], true);
    assert_eq!(permanent["expires_at"], Value::Null);
    assert_eq!(permanent["after"], "ends");
    // Its own end does not hide a right that is still stored.
    let past = json!(row(Timestamp::UNIX_EPOCH));
    assert_eq!(past["expires_at"], json!(Timestamp::UNIX_EPOCH));
    assert_eq!(past["after"], "ends");

    let areas: [AreaOf; 2] = [|all| &mut all.defense, |all| &mut all.shared];
    let keep = BTreeSet::from(["a".to_owned()]);
    for area in areas {
        for end in [Timestamp::MAX, Timestamp::UNIX_EPOCH] {
            let mut inventory = nothing();
            inventory.require_ended(&keep)?;
            *area(&mut inventory) = Source::Known {
                items: vec![row(end)],
            };
            assert!(inventory.require_ended(&BTreeSet::new()).is_err());
            assert!(inventory.require_ended(&keep).is_err());
            *area(&mut inventory) = Source::Unknown;
            assert!(inventory.require_ended(&keep).is_err());
        }
    }
    Ok(())
}

#[test]
fn a_journal_continues_only_its_own_reviewed_record() -> TestResult {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let directory = open_private(root.path())?;
    let record = paused_record("first")?;
    let member = ContentDigest::of(b"member");
    let epoch = NonZeroU64::new(3).ok_or("epoch")?;
    let inventory = with_work(vec![item("one", true)]);
    let choices = RetirementChoices {
        open_work: Some(OpenWork::Keep),
        decisions: BTreeMap::new(),
    };
    let begin = |choices: &RetirementChoices, expected| {
        Journal::begin(
            &record,
            member,
            epoch,
            None,
            (expected, choices),
            &inventory,
        )
    };
    assert!(Journal::read(&directory, &record.instance)?.is_none());
    assert!(begin(&choices, ContentDigest::of(b"another review")).is_err());
    assert!(begin(&RetirementChoices::default(), inventory.digest()?).is_err());

    let mut journal = begin(&choices, inventory.digest()?)?;
    journal.plan(&inventory)?;
    journal.write(&directory)?;
    let stored = Journal::read(&directory, &record.instance)?.ok_or("missing journal")?;
    assert!(stored.receipt == journal.receipt);
    assert_eq!(stored.receipt.state, RetirementState::Pending);
    assert_eq!(stored.receipt.kept, ["one"]);
    assert_eq!(
        stored.receipt.id,
        begin(&choices, inventory.digest()?)?.receipt.id
    );
    stored.require_current(&record, member, epoch, None)?;
    let later = NonZeroU64::new(4).ok_or("later epoch")?;
    stored.require_current(&record, member, later, None)?;
    let earlier = NonZeroU64::new(2).ok_or("earlier epoch")?;
    assert!(
        stored
            .require_current(&record, member, earlier, None)
            .is_err()
    );
    let other = ContentDigest::of(b"other");
    assert!(stored.require_current(&record, other, epoch, None).is_err());
    assert!(
        stored
            .require_current(&record, member, epoch, Some(other))
            .is_err()
    );

    // The tombstone is the same after a later start of the coordinator.
    let retired = record.lifecycle_successor(LifecycleChange::Retire, later, None)?;
    stored.require_current(&retired, member, later, None)?;
    assert_eq!(stored.receipt.revision, retired.config_revision);
    let resumed = record.lifecycle_successor(LifecycleChange::Resume, epoch, None)?;
    assert!(
        stored
            .require_current(&resumed, member, epoch, None)
            .is_err()
    );
    let paused = resumed.lifecycle_successor(LifecycleChange::Pause, epoch, None)?;
    assert!(
        stored
            .require_current(&paused, member, epoch, None)
            .is_err()
    );

    let added = with_work(vec![item("one", true), item("two", true)]);
    let refused = journal.plan(&added).err().ok_or("undecided work")?;
    let text = unfinished(refused).to_string();
    assert!(text.contains(NEW_WORK) && !text.contains("Wiederhole"));
    let busy = unfinished(HostError::Busy("fixture".into())).to_string();
    assert!(busy.contains("Wiederhole") && busy.contains("fixture"));

    let second = paused_record("second")?;
    assert!(Journal::read(&directory, &second.instance).is_err());
    let path = root.path().join(JOURNAL);
    fs::write(&path, b"{\"version\":1}")?;
    assert!(Journal::read(&directory, &record.instance).is_err());
    Ok(())
}

#[test]
fn restored_work_that_had_started_is_never_reported_as_cancelled() {
    let queued = WorkItem {
        state: OpenWorkState::Queued,
        attempt: 0,
        ..item("a", true)
    };
    let row = |item: &WorkItem, outcome| restored_outcome(item, outcome);
    assert_eq!(row(&queued, Some(Outcome::Cancelled)), "cancelled");
    assert_eq!(row(&queued, None), "outcome_unknown");
    let started = item("b", true);
    for outcome in [Outcome::Cancelled, Outcome::Stopped, Outcome::Uncertain] {
        assert_eq!(row(&started, Some(outcome)), "outcome_unknown");
    }
    assert_eq!(row(&started, Some(Outcome::Completed)), "completed");
    let uncertain = WorkItem {
        state: OpenWorkState::Uncertain,
        attempt: 0,
        ..started
    };
    assert_eq!(row(&uncertain, Some(Outcome::Cancelled)), "outcome_unknown");
}
