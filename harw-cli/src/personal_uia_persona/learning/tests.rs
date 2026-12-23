use super::super::store::tests::{fixture, private_fixture_dir};
use super::*;
use crate::personal_uia_provision::open_private;
type TestResult = Result<(), Box<dyn std::error::Error>>;

fn policy() -> Policy {
    Policy {
        slot: Slot {
            field: PreferenceField::CommunicationStyle,
            scope: PreferenceScope::Converse,
        },
        code: ContentDigest::of(b"grant"),
        binding: ContentDigest::of(b"owner and current send policy"),
        mode: Mode::Automatic,
        expires_at: Timestamp::MAX,
        remaining: 3,
        interval_seconds: 1,
        allow_model: false,
        processor: None,
        remote: None,
    }
}

fn message(sequence: u64) -> Observation {
    let message = ContentDigest::of(&sequence.to_be_bytes());
    Observation {
        id: message,
        witness: ContentDigest::of(b"verified source"),
        slot: policy().slot,
        evidence: Evidence::OwnerMessage { sequence, message },
        value: Some(PreferenceValue::Concise),
        replaces: None,
    }
}

fn check(event: Observation, before: u64, now: Timestamp, verdict: Verdict) -> Check {
    Check {
        id: event.id,
        witness: event.witness,
        evidence: event.evidence,
        slot: event.slot,
        policy: policy().code,
        checked_at: now,
        before,
        after: before + u64::from(verdict == Verdict::Applied),
        verdict,
        receipt: ContentDigest::of(b"verified observation"),
        processor: None,
        reservation: None,
        message: None,
    }
}

#[test]
fn cursor_receipt_and_fields_survive_reopen_without_churn_or_cross_instance_replay() -> TestResult {
    let directory = private_fixture_dir()?;
    let instance = open_private(directory.path())?;
    let record = fixture()?;
    let (initial, mut state) = store::load_learning(&instance, &record)?;
    let policy = policy();
    state.policies.push(policy);
    let first = message(3);
    let checked = check(first, 0, Timestamp::UNIX_EPOCH, Verdict::Applied);
    let fields = state.record(&initial, first, policy, checked.clone(), false)?;
    let active = store::commit_learning(
        &instance,
        directory.path(),
        &record,
        &initial,
        state,
        fields,
        checked.receipt,
    )?;
    assert_eq!(active.revision, 1);
    let reopened = open_private(directory.path())?;
    let (before, mut state) = store::load_learning(&reopened, &record)?;
    assert!(active == before);
    assert_eq!(
        before.fields.preferences()[0].value,
        PreferenceValue::Concise
    );
    assert!(before.fields.owner().communication_style.is_none());
    let mut sibling = record.clone();
    sibling.instance.instance_id = harw_protocol::uia::AssistantInstanceId::parse("second")?;
    let (other, isolated) = store::load_learning(&reopened, &sibling)?;
    assert!(isolated.is_empty() && other.fields.preferences().is_empty());
    let now = Timestamp::UNIX_EPOCH.checked_add(SignedDuration::from_secs(2))?;
    let grant = state.policy(policy.slot, policy.binding, now)?;
    assert_eq!(grant.remaining, 2);
    assert_eq!(state.preflight(first, grant, now)?, Some(&checked));
    let mut changed = first;
    changed.witness = ContentDigest::of(b"other receipt");
    assert!(state.preflight(changed, grant, now).is_err());
    assert!(state.preflight(message(2), grant, now).is_err());
    let second = message(7);
    assert!(
        state
            .preflight(second, grant, Timestamp::UNIX_EPOCH)
            .is_err()
    );
    assert!(state.preflight(second, grant, now)?.is_none());
    let stale = state.clone();
    let same = check(second, before.revision, now, Verdict::Unchanged);
    let fields = state.record(&before, second, grant, same.clone(), false)?;
    let unchanged = store::commit_learning(
        &reopened,
        directory.path(),
        &record,
        &before,
        state,
        fields,
        same.receipt,
    )?;
    assert!(unchanged == active);
    assert!(
        store::commit_learning(
            &reopened,
            directory.path(),
            &record,
            &before,
            stale,
            before.fields.clone(),
            same.receipt
        )
        .is_err()
    );
    let (latest, mut state) = store::load_learning(&reopened, &record)?;
    assert_eq!(state.checks.len(), 2);
    assert_eq!(state.preflight(second, grant, now)?, Some(&same));
    let baseline = state.forget(&latest, policy.slot);
    let forgotten = store::commit_learning(
        &reopened,
        directory.path(),
        &record,
        &latest,
        state,
        baseline,
        ContentDigest::of(b"forget"),
    )?;
    assert_eq!(forgotten.revision, 2);
    assert!(forgotten.fields.preferences().is_empty());
    assert!(
        store::fields_at(&reopened, &record, 1)?
            .preferences()
            .is_empty()
    );
    let (_, state) = store::load_learning(&reopened, &record)?;
    assert!(state.policies.is_empty());
    assert_eq!(state.preflight(first, grant, now)?, Some(&checked));
    assert!(!serde_json::to_string(&state)?.contains("concise"));
    Ok(())
}

#[test]
fn learning_keeps_the_anniversary_wish_and_records_what_it_did() -> TestResult {
    use harw_agent_dsl::persona::AnniversaryPreference::Notify;
    let directory = private_fixture_dir()?;
    let instance = open_private(directory.path())?;
    let record = fixture()?;
    let owner = store::append_transition(
        &instance,
        directory.path(),
        &record,
        (&Snapshot::default(), None),
        store::Transition {
            fields: PersonalPersonaOverrides::new(Some("Mira".to_owned()), None, None)?,
            anniversary: Some(Notify),
            receipt: ContentDigest::of(b"wish"),
            restored_revision: None,
            source: Some(store::Recorded::OwnerEdit),
            request: None,
        },
        &|| true,
    )?;
    let (_, mut state) = store::load_learning(&instance, &record)?;
    let policy = policy();
    state.policies.push(policy);
    let first = message(3);
    let checked = check(first, 1, Timestamp::UNIX_EPOCH, Verdict::Applied);
    let fields = state.record(&owner, first, policy, checked.clone(), false)?;
    let commit = |expected: &Snapshot, state, fields, receipt| {
        store::commit_learning(
            &instance,
            directory.path(),
            &record,
            expected,
            state,
            fields,
            receipt,
        )
    };
    let learned = commit(&owner, state, fields, checked.receipt)?;
    let (_, mut state) = store::load_learning(&instance, &record)?;
    let fields = state.forget(&learned, policy.slot);
    let removed = commit(&learned, state, fields, ContentDigest::of(b"forget"))?;
    assert_eq!(removed.revision, 3);
    let ledger = store::peek(&instance, &record)?;
    assert_eq!(
        [1, 2, 3].map(|revision| ledger.anniversary_at(revision)),
        [Some(Notify); 3]
    );
    let (rows, _) = store::history::entries(&ledger, None, 2)?;
    assert_eq!(
        rows.iter().map(|row| row.source).collect::<Vec<_>>(),
        [
            store::history::Source::LearnedRemoved,
            store::history::Source::Learned
        ]
    );
    // The removed value is gone from the older revision as well.
    assert!(rows[1].learned_changes.is_empty() && rows[1].learned_value_forgotten);
    Ok(())
}

#[test]
fn learning_never_changes_owner_fields_and_cannot_self_grant() -> TestResult {
    let mut state = State::default();
    let mut grant = policy();
    let now = Timestamp::UNIX_EPOCH;
    state.policies.push(grant);
    assert!(
        state
            .policy(grant.slot, ContentDigest::of(b"other device"), now)
            .is_err()
    );
    assert!(
        state
            .policy(grant.slot, grant.binding, Timestamp::MAX)
            .is_err()
    );
    state.paused = true;
    assert!(state.policy(grant.slot, grant.binding, now).is_err());
    state.paused = false;
    state.pins.insert(grant.slot.field);
    assert!(state.policy(grant.slot, grant.binding, now).is_err());
    state.pins.clear();
    let before = Snapshot {
        revision: 0,
        fields: PersonalPersonaOverrides::new(None, None, Some("owner".into()))?,
    };
    let event = message(1);
    assert!(
        state
            .record(
                &before,
                event,
                grant,
                check(event, 0, now, Verdict::Applied),
                false
            )
            .is_err()
    );
    grant.remaining = 0;
    assert!(state.preflight(event, grant, now).is_err());
    grant.slot = Slot {
        field: PreferenceField::SelfDescription,
        scope: PreferenceScope::Instance,
    };
    state.policies.push(grant);
    assert!(state.validate(0).is_err());
    Ok(())
}

#[test]
fn only_an_owner_policy_may_stand_until_its_device_grant_ends() -> TestResult {
    let now = Timestamp::UNIX_EPOCH;
    let day = now.checked_add(SignedDuration::from_hours(24))?;
    let month = now.checked_add(SignedDuration::from_hours(30 * 24))?;
    let past = now.checked_sub(SignedDuration::from_secs(1))?;
    let instant = SignedDuration::from_nanos(1);
    for grant in [Timestamp::MAX, month] {
        assert_eq!(policy_expiry(true, None, grant, now)?, grant);
        assert_eq!(policy_expiry(true, Some(month), grant, now)?, month);
        assert!(matches!(
            policy_expiry(false, None, grant, now),
            Err(HostError::Denied(_))
        ));
        assert_eq!(policy_expiry(false, Some(day), grant, now)?, day);
        assert!(policy_expiry(false, Some(day.checked_add(instant)?), grant, now).is_err());
        for owner in [false, true] {
            assert!(policy_expiry(owner, Some(past), grant, now).is_err());
            assert!(policy_expiry(owner, Some(now), grant, now).is_err());
        }
    }
    // An explicit date past the grant is refused, not shortened.
    assert!(policy_expiry(true, Some(month.checked_add(instant)?), month, now).is_err());
    assert!(policy_expiry(true, Some(Timestamp::MAX), month, now).is_err());
    assert!(policy_expiry(true, None, now, now).is_err());
    Ok(())
}

#[test]
fn status_names_a_standing_policy_without_changing_its_stored_deadline() -> TestResult {
    let standing = policy();
    let mut timed = policy();
    timed.slot.scope = PreferenceScope::Explain;
    timed.expires_at = Timestamp::UNIX_EPOCH;
    let mut state = State::default();
    state.policies.extend([standing, timed]);
    let status = state.status(&Snapshot::default());
    let rows = &status["policies"];
    assert!(rows[0]["expires_at"].is_null());
    assert_eq!(rows[0]["until_revoked"], true);
    // A timed row keeps exactly its stored form.
    assert_eq!(rows[1], serde_json::to_value(timed)?);
    assert!(rows[1].get("until_revoked").is_none());
    let stored = serde_json::to_value(standing)?;
    assert!(stored["expires_at"].is_string() && stored.get("until_revoked").is_none());
    assert_eq!(serde_json::from_value::<Policy>(stored)?, standing);
    Ok(())
}

#[test]
fn purpose_and_revision_each_bind_an_independent_disclosure() {
    use crate::personal_uia_persona::{disclosure_digest, purpose, purpose_disclosure_digest};
    use harw_core::turn_loop::PersonalTurnPurpose::{Converse, Plan};
    let fields = ContentDigest::of(b"same visible data");
    use crate::personal_uia_persona::checked_purpose;
    assert_eq!(
        checked_purpose("/persona --purpose=converse hi"),
        Some(Converse)
    );
    assert_eq!(checked_purpose("/persona --purpose=plan"), None);
    assert_eq!(checked_purpose("/persona --purpose=shutdown hi"), None);
    assert_eq!(purpose("/persona --purpose=plan draft it"), Plan);
    assert_eq!(purpose("/persona please quote --purpose=plan"), Converse);
    assert_eq!(
        purpose("/recall+persona tea --purpose=plan draft"),
        Converse
    );
    assert_eq!(purpose_disclosure_digest(Converse, 0, fields), fields);
    assert_ne!(
        purpose_disclosure_digest(Plan, 0, fields),
        disclosure_digest(0, fields)
    );
    assert_ne!(
        purpose_disclosure_digest(Plan, 1, fields),
        purpose_disclosure_digest(Plan, 2, fields)
    );
}

#[test]
fn operator_flags_cannot_turn_into_session_overrides() -> TestResult {
    use crate::cli::Cli;
    use clap::Parser as _;
    let parse = |arguments: &[&str]| {
        Cli::try_parse_from(
            [
                "harw",
                "uia",
                "persona",
                "--device",
                "first",
                "--instance",
                "assistant",
                "learning",
            ]
            .into_iter()
            .chain(arguments.iter().copied()),
        )
    };
    let configure = [
        "configure",
        "--scope",
        "explain",
        "--field",
        "communication-style",
        "--expires-at",
        "2030-01-01T10:00:00Z",
        "--learning-mode",
        "propose",
    ];
    // Without a date the owner check decides, not the argument parser.
    let standing = [&configure[..5], &configure[7..]].concat();
    assert!(!standing.contains(&"--expires-at"));
    parse(&standing)?;
    let configure = parse(&configure)?;
    assert!(configure.global.model.is_none() && configure.global.mode.is_none());
    let eval = [
        "evaluate",
        "--scope",
        "plan",
        "--field",
        "working-style",
        "--trigger",
        "work-source",
        "--work",
        "approved-work",
        "--outcome",
        "useful",
        "--use-model",
    ];
    let evaluated = parse(&eval)?;
    assert!(evaluated.global.model.is_none() && evaluated.global.mode.is_none());
    assert!(parse(&[eval.as_slice(), &["--reject"]].concat()).is_err());
    assert!(
        parse(&[
            "configure",
            "--scope",
            "explain",
            "--field",
            "communication-style",
            "--expires-at",
            "2030-01-01T10:00:00Z",
            "--mode",
            "explore"
        ])
        .is_err()
    );
    assert!(parse(&["pin", "--field", "initiative"]).is_err());
    assert!(parse(&["resolve", "--scope", "plan", "--once", "launch-a-tool"]).is_err());
    assert!(parse(&["status", "--source", "private.json"]).is_err());
    for memory in ["on", "off"] {
        parse(&["conversation", "--memory", memory])?;
        parse(&["conversation", "--memory", memory, "--confirm", "token"])?;
    }
    assert!(parse(&["conversation"]).is_err());
    assert!(parse(&["conversation", "--memory", "maybe"]).is_err());
    assert!(parse(&["conversation", "--memory", "off", "--thread", "other"]).is_err());
    Ok(())
}

#[test]
fn independent_review_needs_local_opt_in_and_checked_head_publication() -> TestResult {
    let directory = private_fixture_dir()?;
    let instance = open_private(directory.path())?;
    let record = fixture()?;
    let (initial, mut state) = store::load_learning(&instance, &record)?;
    let mut policy = policy();
    let legacy = serde_json::to_value(policy)?;
    assert!(legacy.get("remote").is_none());
    assert!(serde_json::from_value::<Policy>(legacy)?.remote.is_none());
    policy.remote = Some(ContentDigest::of(b"exact proposal review"));
    state.policies.push(policy);
    assert!(
        state.validate(initial.revision).is_err(),
        "automatic policy cannot grant review"
    );
    state.policies[0].mode = Mode::Propose;
    state.validate(initial.revision)?;
    let fields = initial.fields.clone();
    let current = store::commit_learning(
        &instance,
        directory.path(),
        &record,
        &initial,
        state,
        fields,
        ContentDigest::of(b"owner approved"),
    )?;
    let (snapshot, previous) = store::peek_learning(&instance, &record)?;
    assert!(snapshot == current);
    let mut next = previous.clone();
    next.paused = true;
    assert!(
        store::commit_learning_guarded(
            &instance,
            directory.path(),
            &record,
            &snapshot,
            next,
            snapshot.fields.clone(),
            ContentDigest::of(b"expired before atomic swap"),
            &|| false
        )
        .is_err()
    );
    let (persisted, after) = store::peek_learning(&instance, &record)?;
    assert!(persisted == current && after == previous);
    Ok(())
}

#[test]
fn added_journal_members_stay_out_of_older_entries() -> TestResult {
    let mut state = State::default();
    assert!(state.is_empty());
    let stored = serde_json::to_value(&state)?;
    assert!(stored.get("requests").is_none());
    let checked = check(message(3), 0, Timestamp::UNIX_EPOCH, Verdict::Applied);
    assert!(serde_json::to_value(&checked)?.get("message").is_none());

    state.generation = 40;
    let request = |revision: u64| state::Request {
        id: ContentDigest::of(&revision.to_be_bytes()),
        content: ContentDigest::of(b"content"),
        revision,
        receipt: ContentDigest::of(b"receipt"),
    };
    for revision in 1..=40 {
        state.remember_request(request(revision));
    }
    state.validate(0)?;
    assert!(state.request(request(8).id).is_none());
    assert_eq!(state.request(request(9).id), Some(&request(9)));
    let mut future = state.clone();
    future.remember_request(request(41));
    assert!(future.validate(0).is_err());
    state.remember_request(request(40));
    assert!(state.validate(0).is_err(), "one ID names one request");
    Ok(())
}
