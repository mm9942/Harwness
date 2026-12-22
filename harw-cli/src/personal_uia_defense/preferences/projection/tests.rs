use super::*;
use crate::personal_uia_defense::{Grant, Installation, tests::principal};
use harw_protocol::dod::{AnswerDisposition, AnswerRequest, QuestionTicket};
use harw_types::HostId;
use std::num::NonZeroU64;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

const DISPATCHER: &str = "0b4dac99-8300-42da-bb65-c44740a638d4";
const SENTINEL: &str = "0b4dac99-8300-42da-bb65-c44740a638d5";

fn event(i: u64, answer: TriageAnswer) -> Decision {
    let request = AnswerRequest {
        request_id: format!("01234567-89ab-4cde-afe1-{i:012}"),
        ticket: QuestionTicket {
            owner_epoch: DISPATCHER.into(),
            finding_id: format!("01234567-89ab-4cde-aed1-{i:012}"),
            record_digest: ContentDigest::of(&i.to_be_bytes()).to_string(),
            revision: i,
        },
        answer,
    };
    Decision {
        context: ContentDigest::of(b"exact asset, process, risk and sensor"),
        actor: Some(ContentDigest::of(b"owner operator")),
        receipt: AnswerReceipt {
            request,
            accepted_unix: 10 + i as i64,
            disposition: if answer == TriageAnswer::TreatNormally {
                AnswerDisposition::TriageQueued
            } else {
                AnswerDisposition::SkippedCurrentTriage
            },
        },
        position: FeedCursor {
            instance: SENTINEL.into(),
            sequence: i,
        },
        expires_unix: 80,
        usage: DodDecisionUse::Normal,
        rationale: None,
        outcome: None,
    }
}

fn assignment() -> TestResult<Assignment> {
    Ok(Assignment {
        terms: None,
        principal: principal()?,
        source: Installation {
            host: HostId::try_from_str("host")?,
            identity: (1, 2),
            dispatcher: DISPATCHER.into(),
        },
        revision: NonZeroU64::MIN,
        expires_unix: 90,
        execution: None,
        grant: Some(Grant {
            duties: Vec::new(),
            revision: NonZeroU64::new(2).ok_or("revision")?,
            expires_unix: 80,
            orient: false,
            recommend: true,
            analyze: false,
            recover: false,
            learn: true,
        }),
        decisions: vec![
            event(1, TriageAnswer::AllowCurrent),
            event(2, TriageAnswer::AllowCurrent),
            event(3, TriageAnswer::TreatNormally),
        ],
    })
}

fn changes(field: Field, value: Choice, d: &Decision, replaces: Option<String>) -> Change {
    Change::Record {
        field,
        value,
        receipt: d.receipt.request.request_id.clone(),
        replaces,
        review: DodReview { confirm: None },
    }
}

fn populated(a: &Assignment, expires_unix: i64) -> TestResult<Preferences> {
    let mut store = Preferences::default();
    for field in [Field::DecisionPattern, Field::WorkingStyle] {
        store.fields.push(Policy {
            field,
            enrollment: enrollment(a)?,
            expires_unix,
            pinned: false,
            rows: vec![],
            lessons: Vec::new(),
        });
    }
    for (i, d) in a.decisions.iter().enumerate() {
        assert!(d.valid(a));
        store.record(
            10 + i as u64,
            d,
            &changes(Field::DecisionPattern, Choice::Observed, d, None),
            30,
        )?;
    }
    Ok(store)
}

fn holdout(d: &Decision) -> TestResult<Holdout<'_>> {
    Ok(Holdout {
        context: d.context,
        actor: d.actor.ok_or("owner")?,
        position: &d.position,
        finding: &d.receipt.request.ticket.finding_id,
        record: &d.receipt.request.ticket.record_digest,
        observed_unix: d.receipt.accepted_unix,
        now: 50,
    })
}

#[test]
fn separate_holdout_never_changes_a_proposal_or_implies_an_answer() -> TestResult {
    let a = assignment()?;
    let policies = populated(&a, 70)?;
    let inherited = a.grant.clone();
    // Event 3 is held out. Its distinct answer cannot leak into this estimate.
    let (prior, summary) = project(&a, &policies, holdout(&a.decisions[2])?);
    assert_eq!(prior.as_array().ok_or("history")?.len(), 2);
    assert_eq!(summary["fields"][0]["confidence"], "tentative_pattern");
    assert_eq!(summary["fields"][0]["historical_choice"], "allow_current");
    assert_eq!(summary["fields"][0]["valid_until_unix"], 70);
    assert_eq!(summary["fields"][0]["until_revoked"], false);
    assert_eq!(prior[0]["expires_unix"], 80);
    assert_eq!(summary["automatic_answer"], false);
    assert_eq!(summary["changes_proposal"], false);
    assert_eq!(summary["requires_independent_review"], true);
    assert_eq!(summary["authority_changed"], false);
    assert!(
        !summary
            .to_string()
            .contains(&a.decisions[2].receipt.request.request_id)
    );
    let (_, single) = project(&a, &policies, holdout(&a.decisions[1])?);
    assert_eq!(single["fields"][0]["confidence"], "single_decision");
    assert!(single["fields"][0].get("historical_choice").is_none());
    let fourth = event(4, TriageAnswer::TreatAsLow);
    let (_, conflict) = project(&a, &policies, holdout(&fourth)?);
    assert_eq!(conflict["fields"][0]["confidence"], "conflicting_evidence");
    assert!(conflict["fields"][0].get("historical_choice").is_none());
    assert!(inherited == a.grant);
    Ok(())
}

#[test]
fn an_end_until_revoked_is_shown_without_a_date() -> TestResult {
    let end = crate::personal_uia_defense::unlimited();
    let mut a = assignment()?;
    a.expires_unix = end;
    a.grant.as_mut().ok_or("grant")?.expires_unix = end;
    for decision in &mut a.decisions {
        decision.expires_unix = end;
    }
    let policies = populated(&a, end)?;
    let (prior, summary) = project(&a, &policies, holdout(&a.decisions[2])?);
    for (view, key) in [
        (&prior[0], "expires_unix"),
        (&summary["fields"][0], "valid_until_unix"),
    ] {
        assert_eq!(view.get(key), Some(&Value::Null));
        assert_eq!(view["until_revoked"], true);
    }
    // The stored form keeps the exact end.
    assert_eq!(json!(a.decisions[0])["expires_unix"], end);
    Ok(())
}

#[test]
fn mismatched_actor_asset_epoch_time_or_field_never_produces_a_precedent() -> TestResult {
    let a = assignment()?;
    let policies = populated(&a, 70)?;
    for change in 0..6 {
        let mut d = event(4, TriageAnswer::TreatNormally);
        match change {
            0 => d.actor = Some(ContentDigest::of(b"another operator")),
            1 => d.context = ContentDigest::of(b"another asset"),
            2 => d.position.instance = DISPATCHER.into(),
            3 => d.receipt.accepted_unix = 1,
            4 => d.position.sequence = 1,
            _ => {}
        }
        let mut held = holdout(&d)?;
        if change == 5 {
            held.now = 70;
        }
        let (_, summary) = project(&a, &policies, held);
        assert_eq!(summary["fields"], json!([]));
    }
    assert!(!accepts(Field::DecisionPattern, Choice::ExplainImpact));
    assert!(!accepts(Field::WorkingStyle, Choice::Observed));
    assert!(!accepts(Field::ReviewFocus, Choice::SummaryFirst));
    Ok(())
}

#[test]
fn pinned_rows_exact_corrections_and_retractions_preserve_original_human_receipt() -> TestResult {
    let a = assignment()?;
    let mut data = populated(&a, 70)?;
    let d = &a.decisions[0];
    let request = d.receipt.clone();
    let field = Field::DecisionPattern;
    let id = data.active_mut(field, 30)?.rows[0].id.to_string();
    let replace = changes(field, Choice::OneOff, d, Some(id.clone()));
    assert!(
        data.record(20, d, &changes(field, Choice::Observed, d, None), 30)
            .is_err()
    );
    data.active_mut(field, 30)?.pinned = true;
    assert!(data.record(20, d, &replace, 30).is_err());
    data.active_mut(field, 30)?.pinned = false;
    data.record(20, d, &replace, 30)?;
    assert!(data.record(21, d, &replace, 30).is_err());
    let (prior, summary) = project(&a, &data, holdout(&a.decisions[2])?);
    assert_eq!(prior.as_array().ok_or("history")?.len(), 1);
    assert_eq!(summary["fields"][0]["confidence"], "single_decision");
    data.clear(field, &a.decisions, false)?;
    assert!(
        data.record(22, d, &changes(field, Choice::Observed, d, None), 40)
            .is_err()
    );
    data.record(
        23,
        d,
        &changes(Field::WorkingStyle, Choice::EvidenceFirst, d, None),
        40,
    )?;
    data.withdraw(d, true)?;
    data.reset();
    assert!(data.permits(&d.receipt, Some(Field::WorkingStyle)).is_err());
    assert_eq!(request, d.receipt);
    Ok(())
}
