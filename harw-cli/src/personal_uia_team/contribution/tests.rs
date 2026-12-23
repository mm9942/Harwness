use std::{
    fs::{self, File},
    num::{NonZeroU32, NonZeroU64},
    os::unix::fs::PermissionsExt as _,
};

use harw_fsutil::open_dir_nofollow;
use harw_plan::{PlanId, RevisionId, TaskId};
use harw_plan_bridge::team_contribution::{
    ApprovedArtifact, PeerReadGrant, ReturnSchema, TeamPeer, WorkTerms,
};
use harw_protocol::{
    TurnItem,
    uia::{AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, CoordinatorRef},
};
use harw_types::{Clock, NodeId, SystemClock, TenantId};

use super::*;
use crate::personal_uia_team::with_team_epoch;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn artifact(content: &[u8]) -> TestResult<ApprovedArtifact> {
    Ok(ApprovedArtifact {
        digest: ContentDigest::of(content),
        max_bytes: NonZeroU32::new(64).ok_or("limit")?,
    })
}

fn request(artifacts: &[&[u8]], max_tokens: u64) -> TestResult<ContributionRequest> {
    let peer = |name: &str| -> TestResult<TeamPeer> {
        Ok(TeamPeer {
            instance: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    scope: AssistantScope {
                        issuer: NodeId::try_from_str("owner-authority")?,
                        issuer_key_fingerprint: [1; 32],
                        tenant: TenantId::try_from_str("tenant")?,
                        user_id: "operator".into(),
                    },
                    instance_id: AssistantInstanceId::parse(name)?,
                },
                coordinator: CoordinatorRef {
                    node: NodeId::try_from_str("coordinator")?,
                    key_fingerprint: [2; 32],
                    epoch: NonZeroU64::MIN,
                },
            },
            config_revision: NonZeroU64::MIN,
        })
    };
    let (first, rest) = artifacts.split_first().ok_or("artifact")?;
    Ok(ContributionRequest {
        team_id: "secret-team".into(),
        project: "secret-project".into(),
        plan_id: PlanId::parse("secret-plan")?,
        plan_revision: RevisionId::new(4),
        step: TaskId::new("secret-step"),
        contribution_revision: NonZeroU64::MIN,
        occurrence: NonZeroU64::MIN,
        issuer: peer("first-assistant")?,
        recipient: peer("second-assistant")?,
        grant_revision: NonZeroU64::MIN,
        artifact: artifact(first)?,
        work: Some(Box::new(ContributionSpec {
            request_id: "secret-request".into(),
            kind: AssistantContributionKind::Review,
            return_schema: ReturnSchema::FindingsV1,
            brief: "Compare both notes.".into(),
            criteria: vec!["Dates agree".into(), "Names agree".into()],
            dependencies: vec![WorkId::from_str("secret-work")],
            artifacts: rest
                .iter()
                .map(|content| artifact(content))
                .collect::<TestResult<_>>()?,
            max_tokens: NonZeroU64::new(max_tokens).ok_or("tokens")?,
            wall_secs: NonZeroU32::new(60).ok_or("wall")?,
            deadline: Timestamp::from_second(4_000_000_000)?,
        })),
    })
}

/// A private directory that holds these artifacts.
fn published(artifacts: &[&[u8]]) -> TestResult<(tempfile::TempDir, File)> {
    let temp = tempfile::tempdir()?;
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700))?;
    for content in artifacts {
        let path = temp.path().join(ContentDigest::of(content).to_string());
        fs::write(&path, content)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    }
    let directory = File::from(open_dir_nofollow(temp.path())?);
    Ok((temp, directory))
}

fn spec(request: &ContributionRequest) -> TestResult<&ContributionSpec> {
    Ok(request.work.as_deref().ok_or("work")?)
}

#[test]
fn the_recipient_gets_only_the_brief_the_criteria_and_the_artifacts() -> TestResult {
    let notes: [&[u8]; 2] = [b"first note", b"second note"];
    let request = request(&notes, 20_000)?;
    let (_temp, directory) = published(&notes)?;
    let prompt = prompt(&request, &EvidenceDirectory::new(&directory)?)?;
    let user: serde_json::Value = serde_json::from_str(&prompt.user)?;
    assert_eq!(
        user,
        json!({
            "brief": "Compare both notes.",
            "criteria": [
                {"number": 1, "text": "Dates agree"},
                {"number": 2, "text": "Names agree"},
            ],
            "artifacts": [
                {"digest": ContentDigest::of(notes[0]), "text": "first note"},
                {"digest": ContentDigest::of(notes[1]), "text": "second note"},
            ],
        })
    );
    let sent = prompt.request();
    assert!(sent.tools.is_empty() && sent.context.is_empty());
    assert!(sent.instruction_fragments.is_empty() && sent.data_block.is_none());
    assert_eq!(sent.history.items().len(), 1);
    assert!(matches!(
        sent.history.items().first(),
        Some(TurnItem::UserMessage(_))
    ));
    assert_eq!(sent.max_output_tokens, Some(16_384));
    let everything = format!("{}{}", sent.system_prompt, prompt.user);
    for hidden in ["secret-", "first-assistant", "second-assistant", "operator"] {
        assert!(!everything.contains(hidden), "{hidden}");
    }
    Ok(())
}

#[test]
fn changed_binary_or_too_large_input_is_refused() -> TestResult {
    let note: &[u8] = b"first note";
    let (temp, directory) = published(&[note])?;
    let evidence = EvidenceDirectory::new(&directory)?;
    // Too little is left for an answer.
    assert!(matches!(
        prompt(&request(&[note], 1100)?, &evidence),
        Err(TeamError::Budget)
    ));
    let small = prompt(&request(&[note], 5000)?, &evidence)?;
    assert!((1024..5000).contains(&small.max_output));
    fs::write(
        temp.path().join(ContentDigest::of(note).to_string()),
        "changed note",
    )?;
    assert!(matches!(
        prompt(&request(&[note], 5000)?, &evidence),
        Err(TeamError::Evidence)
    ));

    let binary: &[u8] = &[0xff, 0xfe, 0x00];
    let (_temp, directory) = published(&[binary])?;
    assert!(matches!(
        prompt(
            &request(&[binary], 5000)?,
            &EvidenceDirectory::new(&directory)?
        ),
        Err(TeamError::Evidence)
    ));
    Ok(())
}

#[test]
fn a_reply_must_answer_exactly_the_numbered_criteria() -> TestResult {
    let request = request(&[b"first note"], 5000)?;
    let spec = spec(&request)?;
    let reply = |checks: serde_json::Value| {
        json!({"findings": ["The dates differ."], "checks": checks}).to_string()
    };
    let complete = reply(json!([
        {"criterion": 2, "outcome": "met", "note": " "},
        {"criterion": 1, "outcome": "not_met", "note": "May and June"},
    ]));
    for text in [
        complete.clone(),
        format!("```json\n{complete}\n```"),
        format!("\n{complete}\n"),
    ] {
        let result = parse(spec, &text).ok_or("accepted reply")?;
        let checks: Vec<_> = result
            .checks
            .iter()
            .map(|check| (check.criterion.as_str(), check.note.as_deref()))
            .collect();
        assert_eq!(
            checks,
            [("Names agree", None), ("Dates agree", Some("May and June"))]
        );
    }
    let met = |number: usize| json!({"criterion": number, "outcome": "met"});
    for refused in [
        reply(json!([met(1)])),
        reply(json!([met(1), met(1)])),
        reply(json!([met(1), met(2), met(2)])),
        reply(json!([met(1), met(3)])),
        reply(json!([met(0), met(1)])),
        reply(json!([met(1), {"criterion": 2, "outcome": "passed"}])),
        json!({"checks": [met(1), met(2)]}).to_string(),
        json!({"findings": ["x"], "checks": [met(1), met(2)], "action": "send"}).to_string(),
        format!("Here is the result: {complete}"),
        format!("```json\n{complete}"),
        String::new(),
    ] {
        assert!(parse(spec, &refused).is_none(), "{refused}");
    }

    let mut answer = ModelResponse::text(complete);
    assert!(accepted(spec, &answer).is_some());
    answer.stop = StopReason::MaxTokens;
    assert!(accepted(spec, &answer).is_none());
    answer.stop = StopReason::EndTurn;
    answer.message = None;
    assert!(accepted(spec, &answer).is_none());
    Ok(())
}

/// The epoch rules of the local owner, without its assistants.
struct Epochs<'a> {
    remote: &'a Path,
    records: RecordStore,
    /// Whether this only acts for work which the ledger already has.
    admitted: bool,
}

impl TeamAuthority for Epochs<'_> {
    fn with_current_owner<T>(
        &self,
        grant: &PeerReadGrant,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        let epoch = grant.issuer.instance.coordinator.epoch;
        with_team_epoch(self.remote, &self.records, epoch, false, || Ok(()))
            .map_err(|_| TeamError::Denied)?;
        operation(&SystemClock)
    }

    fn with_current_peer<T>(
        &self,
        request: &ContributionRequest,
        operation: impl FnOnce(&dyn Clock) -> TeamResult<T>,
    ) -> TeamResult<T> {
        let epoch = request.issuer.instance.coordinator.epoch;
        with_team_epoch(self.remote, &self.records, epoch, self.admitted, || Ok(()))
            .map_err(|_| TeamError::Denied)?;
        operation(&SystemClock)
    }
}

#[test]
fn accepted_work_begins_once_after_a_restart_and_new_work_does_not() -> TestResult {
    let temp = tempfile::tempdir()?;
    let workspace = temp.path().join("evidence");
    fs::create_dir(&workspace)?;
    fs::set_permissions(&workspace, fs::Permissions::from_mode(0o700))?;
    let authority = |admitted| Epochs {
        remote: temp.path(),
        records: RecordStore::new(&temp.path().join("host")),
        admitted,
    };
    let epoch = NonZeroU64::new(authority(false).records.next_epoch()?).ok_or("epoch")?;
    let store = TeamContributionStore::open(&temp.path().join("ledger"))?;

    // Two approved requests, of which only the first is accepted.
    let expires_at = Timestamp::now().checked_add(SignedDuration::from_secs(600))?;
    let mut asked = Vec::new();
    for number in 1..=2 {
        let mut request = request(&[b"first note"], 5000)?;
        request.occurrence = NonZeroU64::new(number).ok_or("occurrence")?;
        for peer in [&mut request.issuer, &mut request.recipient] {
            peer.instance.coordinator.epoch = epoch;
        }
        let spec = request.work.as_deref_mut().ok_or("work")?;
        spec.request_id = format!("request-{number}");
        spec.dependencies.clear();
        spec.deadline = expires_at;
        let grant = PeerReadGrant {
            team_id: request.team_id.clone(),
            project: request.project.clone(),
            plan_id: request.plan_id.clone(),
            plan_revision: request.plan_revision,
            step: request.step.clone(),
            contribution_revision: request.contribution_revision,
            occurrence: request.occurrence,
            issuer: request.issuer.clone(),
            recipient: request.recipient.clone(),
            artifact: request.artifact,
            revision: request.grant_revision,
            expires_at,
            team_bytes: NonZeroU64::new(256).ok_or("bytes")?,
            revoked: false,
            work: Some(WorkTerms {
                kind: spec.kind,
                artifacts: Vec::new(),
                max_tokens: spec.max_tokens,
                wall_secs: spec.wall_secs,
            }),
        };
        store.replace_grant(&authority(false), None, &grant)?;
        asked.push(request);
    }
    let submit = |request, admitted| {
        let authority = authority(admitted);
        store.submit_work(&authority, &workspace, request, None)
    };
    submit(&asked[0], false)?;

    authority(false).records.next_epoch()?;
    assert!(matches!(submit(&asked[1], false), Err(TeamError::Denied)));
    let begin = |admitted| {
        store.begin_work(&authority(admitted), &asked[0], || {
            Ok(ContentDigest::of(b"destination"))
        })
    };
    assert!(matches!(begin(false), Err(TeamError::Denied)));
    assert!(begin(true)?.is_some());
    // The model call may have happened now, so it never starts again.
    authority(false).records.next_epoch()?;
    assert!(!matches!(begin(true), Ok(Some(_))));
    let scope = &asked[0].issuer.instance.key.scope;
    let views = store.ledgers(scope, Timestamp::now())?;
    let rows = &views[0].contributions;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].receipt.status == ContributionStatus::Pending);
    Ok(())
}

#[test]
fn only_a_brief_that_leaves_room_for_an_answer_is_accepted() -> TestResult {
    let note = "first note";
    let mut request = request(&[note.as_bytes()], 5000)?;
    assert!(leaves_room(&request, note));
    request.work.as_deref_mut().ok_or("work")?.brief = "x".repeat(20_000);
    assert!(!leaves_room(&request, note));
    Ok(())
}

#[test]
fn a_provider_that_reports_no_use_leaves_it_unknown() {
    let usage = |input_tokens, output_tokens| TokenUsage {
        input_tokens,
        output_tokens,
        ..TokenUsage::default()
    };
    assert_eq!(measured(&usage(0, 0)), None);
    assert_eq!(measured(&usage(30, 12)), Some(42));
    assert_eq!(measured(&usage(u64::MAX, 1)), None);
}
