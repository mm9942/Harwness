use std::num::NonZeroU64;

use clap::Parser as _;
use harw_protocol::uia::{
    AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, AssistantScope, CoordinatorRef,
};
use harw_types::{HostId, NodeId, TenantId};

use super::state::Principal;
use super::*;

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(clap::Parser)]
struct Command {
    #[command(flatten)]
    assistant: DodAssistantArgs,
}

fn parse(arguments: &[&str]) -> std::result::Result<Command, clap::Error> {
    Command::try_parse_from(
        [
            "assistant",
            "--owner-device",
            "device",
            "--instance",
            "a",
            "--rule",
            "exec",
        ]
        .into_iter()
        .chain(arguments.iter().copied()),
    )
}

pub(super) fn principal() -> TestResult<Principal> {
    Ok(Principal {
        scope_key: None,
        assistant: AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: NodeId::try_from_str("issuer")?,
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("tenant")?,
                    user_id: "owner".into(),
                },
                instance_id: AssistantInstanceId::parse("assistant-a")?,
            },
            coordinator: CoordinatorRef {
                node: NodeId::try_from_str("node")?,
                key_fingerprint: [2; 32],
                epoch: NonZeroU64::MIN,
            },
        },
        catalog: ContentDigest::of(b"published"),
        device: DeviceId::try_from_str("my-device")?,
        membership: ContentDigest::of(b"member"),
        rule: "exec".to_owned(),
    })
}

pub(super) fn occurrence() -> DodOccurrence {
    DodOccurrence {
        finding_id: "919e0f2a-e61c-4330-b937-2ff06d707dce".into(),
        sentinel: "0b4dac99-8300-42da-bb65-c44740a638d4".into(),
        sequence: 7,
        record_digest: "ab".repeat(32),
    }
}

#[test]
fn explicit_human_grammar_carries_no_answer_or_privileged_actions() -> TestResult {
    let value = parse(&["grant", "--expires-at", "2026-10-10T12:00:00Z", "--analyze"])?;
    assert!(matches!(
        value.assistant.action,
        Action::Grant {
            analyze: true,
            learn: false,
            recommend: false,
            orient: false,
            recover: false,
            ..
        }
    ));
    // Without a date both last until revoked.
    let value = parse(&["assign"])?;
    assert!(matches!(
        value.assistant.action,
        Action::Assign {
            expires_at: None,
            ..
        }
    ));
    let value = parse(&["grant", "--orient"])?;
    assert!(matches!(
        value.assistant.action,
        Action::Grant {
            expires_at: None,
            orient: true,
            analyze: false,
            ..
        }
    ));
    let value = parse(&["preferences", "enable", "--field", "decision-pattern"])?;
    assert!(matches!(
        value.assistant.action,
        Action::Preferences {
            action: Preference::Enable {
                expires_at: None,
                ..
            }
        }
    ));
    let value = parse(&["incident", "--id", "X"])?;
    assert!(matches!(value.assistant.action, Action::Incident { id } if id == "X"));
    assert!(parse(&["incident"]).is_err());
    assert!(parse(&["incident", "--id", "X", "--confirm", "Y"]).is_err());
    for forbidden in [
        "answer", "freeze", "thaw", "kill", "resume", "isolate", "command", "execute",
    ] {
        assert!(parse(&[forbidden]).is_err());
    }
    assert!(parse(&["analyze", "--program", "/bin/sh"]).is_err());
    assert!(parse(&["show", "--socket", "/tmp/foreign"]).is_err());
    Ok(())
}

#[test]
fn only_commands_which_take_something_back_count_as_withdrawal() -> TestResult {
    let withdraws = |line: &str| -> TestResult<bool> {
        let arguments: Vec<_> = line.split(' ').collect();
        Ok(withdrawal(&parse(&arguments)?.assistant.action))
    };
    for line in [
        "forget",
        "unassign",
        "revoke",
        "decision --receipt R --usage forget",
        "preferences disable --field decision-pattern",
        "preferences clear --field decision-pattern",
        "preferences remove --lesson X",
        "share --access off",
        "checks withdraw",
    ] {
        assert!(withdraws(line)?, "{line}");
    }
    for line in [
        "show",
        "assign",
        "grant --orient",
        "share --access read",
        "share --access manage",
        "incident --id X",
        "recovery verify --incident X",
        "decision --receipt R --usage pin",
        "decision --receipt R --usage normal",
        "decision --receipt R --usage ignore",
        "preferences show",
        "preferences enable --field decision-pattern",
        "preferences pin --field decision-pattern",
        "preferences unpin --field decision-pattern",
        "preferences review",
        "preferences accept --incident X --candidate Y",
        "preferences reject --incident X --candidate Y",
        "preferences reword --lesson X",
        "preferences annotate --receipt R",
        "checks show",
        "checks allow --permission 1 --source 1 --status",
    ] {
        assert!(!withdraws(line)?, "{line}");
    }
    assert!(!withdrawal(&Action::Observe(occurrence())));
    Ok(())
}

#[test]
fn readback_expiry_preserves_only_independently_current_controls() -> TestResult {
    let mut observation = dod::LiveContainment {
        target_digest: "ab".repeat(32),
        observed_unix: 60,
        freeze_requested: Some(true),
        kernel_frozen: Some(true),
        warden_marker_present: Some(true),
        warden_hold_checked_unix: Some(51),
        warden_thaw_at_unix: Some(80),
        network_observed_unix: Some(30),
        network_generation: Some(3),
        network_ingress: Some(true),
        network_egress: Some(false),
    };
    let project = |sample: &dod::LiveContainment, at: i64| {
        assessment::current_sample(sample, at).ok_or("missing current observation")
    };
    let current = project(&observation, 61)?;
    assert_eq!(current.warden_thaw_at_unix, Some(80));
    assert_eq!(current.network_ingress, None);
    assert_eq!(current.network_egress, None);
    assert_eq!(current.network_generation, None);
    assert_eq!(current.network_observed_unix, None);
    observation.network_observed_unix = Some(60);
    let current = project(&observation, 62)?;
    assert_eq!(current.warden_hold_checked_unix, None);
    assert_eq!(current.warden_thaw_at_unix, None);
    assert_eq!(current.warden_marker_present, Some(true));
    assert_eq!(current.kernel_frozen, Some(true));
    assert_eq!(current.network_egress, Some(false));
    observation.warden_hold_checked_unix = Some(60);
    observation.warden_thaw_at_unix = Some(62);
    assert_eq!(project(&observation, 62)?.warden_thaw_at_unix, None);
    assert!(assessment::current_sample(&observation, 59).is_none());
    assert!(assessment::current_sample(&observation, 91).is_none());
    Ok(())
}

#[test]
fn assignment_and_grant_never_implicitly_enable_other_duties() -> TestResult {
    let principal = principal()?;
    let read = Action::Observe(occurrence());
    let mut assignment = Assignment {
        terms: None,
        principal: principal.clone(),
        source: Installation {
            host: HostId::try_from_str("host")?,
            identity: (1, 2),
            dispatcher: occurrence().sentinel,
        },
        revision: NonZeroU64::MIN,
        expires_unix: 100,
        grant: None,
        decisions: Vec::new(),
        execution: None,
    };
    assert!(assignment.authorize(&principal, &read, 10).is_err());
    assignment.grant = Some(Grant {
        duties: Vec::new(),
        revision: NonZeroU64::new(2).ok_or("revision")?,
        expires_unix: 90,
        orient: false,
        recommend: false,
        analyze: false,
        recover: false,
        learn: false,
    });
    assert!(assignment.authorize(&principal, &read, 89).is_ok());
    assert!(assignment.authorize(&principal, &read, 90).is_err());
    for duty in [
        Action::Orient(occurrence()),
        Action::Recover(occurrence()),
        Action::Recommend(occurrence()),
        Action::Analyze {
            occurrence: occurrence(),
            review: DodReview { confirm: None },
        },
        Action::Learn {
            occurrence: occurrence(),
            receipt: occurrence().finding_id,
            review: DodReview { confirm: None },
        },
    ] {
        assert!(assignment.authorize(&principal, &duty, 10).is_err());
    }
    for mutation in 0..6 {
        let mut changed = principal.clone();
        match mutation {
            0 => changed.assistant.coordinator.epoch = NonZeroU64::new(3).ok_or("epoch")?,
            1 => changed.catalog = ContentDigest::of(b"changed"),
            2 => changed.device = DeviceId::try_from_str("another")?,
            3 => changed.rule = "different".into(),
            4 => changed.assistant.key.instance_id = AssistantInstanceId::parse("b")?,
            _ => changed.membership = ContentDigest::of(b"reenrolled"),
        }
        assert!(assignment.authorize(&changed, &read, 10).is_err());
    }
    assignment.grant = None;
    assert!(assignment.authorize(&principal, &read, 20).is_err());
    Ok(())
}

#[test]
fn selectors_and_absolute_lifetimes_fail_closed() {
    assert!(exact_incident(&occurrence()).is_ok());
    for mutation in 0..4 {
        let mut changed = occurrence();
        match mutation {
            0 => changed.sequence = 0,
            1 => changed.record_digest = "AB".repeat(32),
            2 => changed.finding_id.clear(),
            _ => changed.sentinel = "some-name".into(),
        }
        assert!(exact_incident(&changed).is_err());
    }
    assert!(expiry("1970-01-02T00:00:00Z", 0).is_ok());
    assert!(expiry("1970-01-02T00:00:01Z", 0).is_ok());
    assert!(expiry("1970-01-01T00:00:01Z", 1).is_err());
    assert!(expiry("forever", 0).is_err());
    // A date never selects the value reserved for a right until revoked.
    assert!(expiry("9999-12-30T22:00:00.999999999Z", 0).is_err());
    assert_eq!(shown_end(unlimited()), None);
    assert_eq!(shown_end(90), Some(90));
}

#[test]
fn a_hint_and_a_confirmation_end_with_their_windows() -> TestResult {
    let start = 40_000 * WINDOW_SECS;
    for at in [start, start + 1, start + WINDOW_SECS - 1] {
        assert_eq!(horizon(at), horizon(start));
        assert!((WINDOW_SECS + 1..=86_400).contains(&(horizon(at) - at)));
    }
    assert!(horizon(start + WINDOW_SECS) > horizon(start));

    let token = |slot: i64| digest(&slot);
    let given = token(40_000)?.to_string();
    let until = horizon(start);
    for (at, accepted) in [
        (start, true),
        (start + WINDOW_SECS, true),
        (until - 1, true),
        (until, false),
        // A preview is never confirmed before its own window.
        (start - 1, false),
    ] {
        assert_eq!(confirms(&given, at, token)?, accepted);
    }
    assert!(!confirms("other", start, token)?);
    Ok(())
}
