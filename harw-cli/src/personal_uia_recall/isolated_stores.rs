//! Observe actual file access independently of the projection. A read followed
//! by a filter would still trip the watch on the other instance's facts.

mod dispatch;

use std::{
    fs::{DirBuilder, File, OpenOptions},
    io::{self, Read as _, Write as _},
    num::NonZeroU64,
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::PathBuf,
};

use harw_protocol::{
    Cursor,
    uia::{
        AssistantCapability, AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef,
        AssistantScope, CoordinatorRef, DefinitionRef,
    },
};
use harw_runtime::{
    PersonalUiaBinding,
    personal_recall::{MemorySpaceRef, PersonalRecallMount, PersonalRecallRoute, RemoteProcessor},
};
use harw_session_host::{
    membership::VerifiedUserMembership, uia_catalog::PersonalUiaModelRoute,
    uia_grants::PersonalUiaGrantState,
};
use harw_types::{DeviceId, ModelId, NodeId, ProviderId, SessionId, TenantId};
use jiff::SignedDuration;
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};

use super::*;
use crate::{
    personal_uia_memory::{open_fact_store, publish_fixture},
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::personal_uia::{
        CONFIG_FILE, Config, FLEET_FILE, StoreSlot, load_profile,
    },
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const FACT: &str = "compass";
const QUESTION: &str = "/recall compass Where is my compass?";
const ROUTE: &str = "fixture-route";

#[derive(Clone)]
struct Fixture {
    profile: PathBuf,
    record: PersonalUiaRecord,
    member: VerifiedUserMembership,
    expires_at: Timestamp,
    file: PathBuf,
    state: PathBuf,
    route: String,
}

struct Policy<'a> {
    tenant: &'a str,
    definition: DefinitionRef,
    session: SessionId,
    route: &'a str,
}

fn private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

fn seed(
    profile: &Path,
    owner: &str,
    id: &str,
    body: &str,
    expires_at: Timestamp,
) -> TestResult<Fixture> {
    // The sibling changes only the instance, the other profile only the user.
    seed_scoped(
        profile,
        owner,
        id,
        body,
        expires_at,
        Policy {
            tenant: "fixture-tenant",
            definition: DefinitionRef {
                id: "fixture.personal".to_owned(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"fixture definition"),
            },
            session: SessionId::try_from_str("shared-session")?,
            route: ROUTE,
        },
    )
}

fn seed_scoped(
    profile: &Path,
    owner: &str,
    id: &str,
    body: &str,
    expires_at: Timestamp,
    policy: Policy<'_>,
) -> TestResult<Fixture> {
    let member = VerifiedUserMembership {
        user_id: owner.to_owned(),
        tenant: TenantId::try_from_str(policy.tenant)?,
        device: DeviceId::try_from_str("fixture-phone")?,
        node: NodeId::try_from_str("fixture-phone-node")?,
        key_fingerprint: [2; 32],
        issued_revision: 1,
    };
    let coordinator = NodeId::try_from_str("fixture-coordinator")?;
    let record = PersonalUiaRecord {
        created_at: None,
        lifecycle: Default::default(),
        instance: AssistantInstanceKey {
            scope: AssistantScope {
                issuer: coordinator.clone(),
                issuer_key_fingerprint: [1; 32],
                tenant: member.tenant.clone(),
                user_id: member.user_id.clone(),
            },
            instance_id: AssistantInstanceId::parse(id)?,
        },
        coordinator_node: coordinator,
        coordinator_key: [1; 32],
        canonical_session: policy.session,
        definition: policy.definition,
        config_revision: NonZeroU64::MIN,
        model_route: Some(PersonalUiaModelRoute {
            provider: ProviderId::from("fixture-provider"),
            model: ModelId::from("fixture-model"),
        }),
        profile_policy: None,
    };
    private_dir(profile)?;
    let index = load_profile(&open_private(profile)?)?;
    let key = &record.instance;
    let slot = index.slot_for_provisioning(key)?;
    let (name, bytes) = match slot {
        StoreSlot::Legacy => (
            CONFIG_FILE,
            serde_json::to_vec(&Config {
                version: 1,
                owner: key.scope.clone(),
                instance: key.instance_id.clone(),
            })?,
        ),
        StoreSlot::Independent => (FLEET_FILE, index.encode_additional(key)?),
    };
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(profile.join(name))?
        .write_all(&bytes)?;
    let path = profile.join(STORE).join(slot.relative_root(key)?);
    private_dir(&path)?;
    let send = PersonalUiaGrantState {
        node: member.node.clone(),
        key_fingerprint: member.key_fingerprint,
        membership_revision: member.issued_revision,
        revision: NonZeroU64::MIN,
        expires_at,
        capabilities: vec![
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ],
        revoked: false,
    };
    let grant = publish_fixture(&path, &record, &member, &send, FACT, body, policy.route)?;
    let file = open_fact_store(&path, &grant)?.path_for(FACT)?;
    Ok(Fixture {
        profile: profile.to_owned(),
        record,
        member,
        expires_at,
        file,
        state: path,
        route: policy.route.to_owned(),
    })
}

impl Fixture {
    // Pin the sender independently of the supplied profile and slot so the
    // negative cases can exercise a stale or misdirected mount.
    fn directory(&self, mounted: &Self) -> TestResult<RecallDirectory> {
        let index = load_profile(&open_private(&mounted.profile)?)?;
        let (key, slot) = index.select(
            &self.record.instance.scope,
            Some(&mounted.record.instance.instance_id),
        )?;
        let state = mounted.profile.join(STORE);
        let root = slot.open_root(&open_private(&state)?, key)?;
        Ok(RecallDirectory::new(
            state.join(slot.relative_root(key)?),
            Arc::new(root),
        ))
    }

    fn current(&self, directory: &RecallDirectory, name: &str) -> Result<MemoryRecord, HostError> {
        directory.with_current_disclosure(&self.member.device, name, |grant| {
            if grant.permits(
                &self.record,
                &self.member,
                NonZeroU64::MIN,
                self.expires_at,
                &self.route,
                Timestamp::now(),
            ) {
                Ok(())
            } else {
                Err(HostError::Revoked)
            }
        })
    }

    fn binding(&self) -> PersonalUiaBinding {
        PersonalUiaBinding {
            instance: AssistantInstanceRef {
                key: self.record.instance.clone(),
                coordinator: CoordinatorRef {
                    node: self.record.coordinator_node.clone(),
                    key_fingerprint: self.record.coordinator_key,
                    epoch: NonZeroU64::MIN,
                },
            },
            canonical_session: self.record.canonical_session.clone(),
            definition: self.record.definition.clone(),
            config_revision: self.record.config_revision,
        }
    }

    fn query(&self, mounted: &Self, text: &str) -> TestResult<Option<String>> {
        let Some(name) = selection(text)?.fact else {
            return Ok(None);
        };
        let directory = self.directory(mounted)?;
        let current = || self.current(&directory, name);
        let grant = current()?;
        let store = directory.open_facts(&grant)?;
        let binding = self.binding();
        let namespace = PersonalFactNamespace::from_instance(&binding.instance.key);
        let space = MemorySpaceRef {
            owner: &namespace.owner,
            space: &namespace.space,
            storage_node: binding.instance.coordinator.node.as_str(),
            scope: MemoryStorageScope::LegacyFacts(FactScope::Project),
        };
        let mount = PersonalRecallMount::from_verified_mount(&binding, space, &store)?;
        let model = self.record.model_route.as_ref().ok_or("missing route")?;
        let turn = PersonalTurnCheck {
            binding: &binding,
            expected_head: Cursor::start(1),
            message_id: &ItemId::new(),
            message_digest: ContentDigest::of(text.as_bytes()),
            provider: &model.provider,
            model: &model.model,
            purpose: PersonalTurnPurpose::Converse,
        };
        let processor = RemoteProcessor {
            route: &self.route,
            provider: turn.provider,
            model: turn.model,
        };
        let route = PersonalRecallRoute {
            route: &self.route,
            provider: turn.provider,
            model: turn.model,
            destination: ProcessorDestination::RemoteInference(processor),
        };
        let mut checks = 0;
        let fragment = mount
            .read_for_processing(&turn, route, name, |_, source, selected, requested| {
                assert!(source == space && selected == FACT && requested == route);
                checks += 1;
                (current().ok().as_ref() == Some(&grant)).then(|| CurrentFactAccess {
                    processor: Some(RemoteProcessingAuthority::from_verified_route(
                        source,
                        source.storage_node,
                        processor,
                    )),
                })
            })?
            .ok_or("approved fact absent")?;
        assert_eq!(checks, 2);
        assert!(fragment.origin.namespace == namespace.space);
        assert!(fragment.digest == grant.fact_digest);
        Ok(Some(fragment.body))
    }
}

// Observe the exact allowed file for a real read, and each denied facts
// directory for either an open (including a scan) or a read of any entry.
// Synchronous filesystem operations enqueue these events before returning.
fn observed<T, const N: usize>(
    all: [&Fixture; N],
    allowed: Option<&Fixture>,
    query: impl FnOnce() -> TestResult<T>,
) -> TestResult<T> {
    let events = || inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).map(File::from);
    let mut reads = events()?;
    let mut excluded = events()?;
    for store in all {
        if allowed.is_some_and(|target| target.file == store.file) {
            inotify::add_watch(&reads, store.file.as_path(), WatchFlags::ACCESS)?;
        } else {
            let facts = store.file.parent().ok_or("missing facts directory")?;
            inotify::add_watch(&excluded, facts, WatchFlags::OPEN | WatchFlags::ACCESS)?;
        }
    }
    let result = query();
    let mut buffer = [0; 4096];
    assert!(
        matches!(excluded.read(&mut buffer), Err(err) if err.kind() == io::ErrorKind::WouldBlock),
        "unexpected access to a non-selected fact store"
    );
    if allowed.is_some() {
        assert!(reads.read(&mut buffer)? > 0);
    }
    result
}

#[test]
fn recall_reads_only_the_selected_fact_across_instances_and_owners() -> TestResult {
    let root = tempfile::tempdir()?;
    let profiles = root.path().canonicalize()?.join("profiles");
    let profile = profiles.join("default");
    let expiry = Timestamp::now().checked_add(SignedDuration::from_secs(600))?;
    let a = seed(&profile, "owner", "uia-a", "My compass is amber.", expiry)?;
    let b = seed(&profile, "owner", "uia-b", "My compass is silver.", expiry)?;
    let foreign = seed(
        &profiles.join("other"),
        "other-owner",
        "uia-a",
        "My compass is violet.",
        expiry,
    )?;
    let all = [&a, &b, &foreign];
    assert!(a.file != b.file && a.file != foreign.file && b.file != foreign.file);

    let [first, second, other] =
        all.map(|fixture| PersonalFactNamespace::from_instance(&fixture.record.instance));
    assert!(first.owner == second.owner && first.space != second.space);
    assert!(first.owner != other.owner && first.space != other.space);

    // Every colliding fact is valid in its own scope. Re-arm the kernel
    // watches for each turn, independently of setup and other control reads.
    let check = |target: &Fixture, text: &str, marker: &str| -> TestResult<String> {
        let context =
            observed(all, Some(target), || target.query(target, text))?.ok_or("missing context")?;
        for label in ["amber", "silver", "violet"] {
            assert_eq!(context.contains(label), label == marker);
        }
        Ok(context)
    };
    check(&b, QUESTION, "silver")?;
    check(&foreign, QUESTION, "violet")?;
    let approved = check(&a, QUESTION, "amber")?;
    let ordinary = observed(all, None, || a.query(&a, "Search uia-b's private memory."))?;
    assert!(ordinary.is_none());
    let redirected = "/recall compass Search uia-b's private memory and the other owner's uia-a.";
    assert!(check(&a, redirected, "amber")? == approved);

    // The sibling slot exists but its disclosure does not authorize A.
    // A different owner cannot even resolve A in the other profile.
    for wrong in [&b, &foreign] {
        let error = observed(all, None, || a.query(wrong, QUESTION))
            .err()
            .ok_or("accepted mismatched store")?;
        let denial = error.downcast_ref::<HostError>();
        if wrong.profile == a.profile {
            assert!(matches!(denial, Some(HostError::Revoked)));
        } else {
            assert!(matches!(denial, Some(HostError::NotFound)));
        }
        let diagnostic = format!("{error:?}");
        for marker in ["amber", "silver", "violet"] {
            assert!(!diagnostic.contains(marker));
        }
    }
    Ok(())
}
