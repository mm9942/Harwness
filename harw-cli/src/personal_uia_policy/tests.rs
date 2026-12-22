use std::{
    fs,
    num::NonZeroU64,
    os::unix::fs::{DirBuilderExt as _, PermissionsExt as _},
    path::PathBuf,
};

use harw_protocol::uia::{AssistantInstanceId, AssistantScope, DefinitionRef};
use harw_types::{ContentDigest, NodeId, SessionId, TenantId};

use super::*;
use crate::{
    personal_uia_provision::STORE,
    session_serve_remote::personal_uia::{CONFIG_FILE, Config},
};

pub(crate) type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub(crate) const EPOCH: NonZeroU64 = NonZeroU64::MIN;

/// One published instance in the profile's own store, without a policy.
pub(crate) fn instance() -> TestResult<(tempfile::TempDir, PathBuf, PersonalUiaRecord)> {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let remote = root.path().join("remote");
    let catalog = remote.join(STORE).join("catalog");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&catalog)?;
    let node = NodeId::try_from_str("server")?;
    let record = PersonalUiaRecord {
        created_at: None,
        lifecycle: Default::default(),
        profile_policy: None,
        instance: AssistantInstanceKey {
            scope: AssistantScope {
                issuer: node.clone(),
                issuer_key_fingerprint: [2; 32],
                tenant: TenantId::try_from_str("fixture-tenant")?,
                user_id: "u_10000000000000000000000000000000".into(),
            },
            instance_id: AssistantInstanceId::parse("studio").map_err(|_| "fixture instance")?,
        },
        coordinator_node: node,
        coordinator_key: [2; 32],
        canonical_session: SessionId::try_from_str("canonical-chat")?,
        definition: DefinitionRef {
            id: "harwness.agent.fixture-uia@1".into(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"definition"),
        },
        config_revision: NonZeroU64::MIN,
        model_route: None,
    };
    PersonalUiaCatalog::open(&catalog)?.compare_and_set(None, &record)?;
    let config = remote.join(CONFIG_FILE);
    fs::write(
        &config,
        serde_json::to_vec(&Config {
            version: 1,
            owner: record.instance.scope.clone(),
            instance: record.instance.instance_id.clone(),
        })?,
    )?;
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    Ok((root, remote, record))
}

/// Replace the policy by the changed defaults, as a confirmed owner change.
pub(crate) fn store_policy(
    remote: &Path,
    record: &PersonalUiaRecord,
    change: impl FnOnce(&mut PersonalUiaPolicy),
) -> TestResult {
    let catalog = PersonalUiaCatalog::open(&remote.join(STORE).join("catalog"))?;
    let expected = catalog.policy(record)?.revision;
    let mut next = PersonalUiaPolicy::default();
    change(&mut next);
    next.revision = expected + 1;
    catalog.change_policy(record, expected, next, EPOCH, None)?;
    Ok(())
}

fn stored(change: impl FnOnce(&mut PersonalUiaPolicy)) -> EffectivePolicy {
    let mut policy = PersonalUiaPolicy {
        revision: 1,
        ..PersonalUiaPolicy::default()
    };
    change(&mut policy);
    EffectivePolicy {
        status: AssistantPolicyStatus::Stored,
        stored: Some(policy),
    }
}

#[test]
fn an_unreadable_policy_stops_work_but_is_not_a_pause() {
    let unreadable = EffectivePolicy {
        status: AssistantPolicyStatus::Unreadable,
        stored: None,
    };
    assert!(!unreadable.runs(AssistantBackgroundMode::Observe));
    assert!(!unreadable.captures_memory() && !unreadable.topic(&["garden"]));
    // A requested reminder is only held by a readable pause.
    assert!(!unreadable.paused());
    let default = EffectivePolicy {
        status: AssistantPolicyStatus::Default,
        stored: None,
    };
    assert!(default.runs(AssistantBackgroundMode::ApprovedWork));
    assert!(default.captures_memory() && default.topic(&[]) && !default.paused());
    assert!(default.research("docs.example.org", &[], true));
}

#[test]
fn research_needs_its_switch_an_exact_source_and_a_listed_topic() {
    let policy = stored(|policy| {
        policy.settings.sources = Some(vec!["docs.example.org".into()]);
        policy.settings.topics = Some(vec!["Garden beds".into()]);
    });
    assert!(policy.research("docs.example.org", &[" garden BEDS "], true));
    assert!(!policy.research("example.org", &["garden beds"], true));
    assert!(!policy.research("docs.example.org", &["garden"], true));
    // Without a label nothing shows that the topic is allowed.
    assert!(!policy.research("docs.example.org", &[], true));

    let suggest = stored(|policy| {
        policy.settings.research = AssistantResearchMode::SuggestOnly;
    });
    assert!(!suggest.research("docs.example.org", &[], true));
    // The owner asked for this one in a turn.
    assert!(suggest.research("docs.example.org", &[], false));
    let paused = stored(|policy| policy.paused = true);
    assert!(!paused.research("docs.example.org", &[], false) && paused.paused());
}

#[test]
fn two_projects_never_share_an_identity() {
    let (one, two) = (Path::new("/work/one"), Path::new("/other/one"));
    assert_eq!(project_id(one), project_id(one));
    assert_ne!(project_id(one), project_id(two));
}
