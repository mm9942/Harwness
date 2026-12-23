//! Tests for the project conversations, and the fixture with two hosted
//! assistants of one owner that the project management tests share.

mod memory;

use std::{fs, os::unix::fs::PermissionsExt as _};

use harw_home::project_registry::{
    PendingWork, begin_delete, confirm_part_teardown, finish_delete, pending_operations,
};
use harw_node_listener::{DeviceRecord, DeviceRegistry};
use harw_protocol::uia::{AssistantInstanceId, AssistantScope};
use harw_session_store::{RecordKind, TranscriptRecord};
use harw_types::{DeviceId, NodeId, PermissionTier, TenantId, ThreadRef};
use serde_json::{Value, json};

use super::*;
use crate::{
    personal_uia_provision::STORE,
    runtime_entry::memory_fixture::World,
    session_serve_remote::{
        personal_uia::{CONFIG_FILE, FLEET_FILE, StoreSlot},
        remote_state_dir,
    },
    test_support::{TestError, TestResult, ctx, some_or},
};

const OWNER: &str = "u_00000000000000000000000000000001";
const OTHER: &str = "u_00000000000000000000000000000002";

/// Two assistants of [`OWNER`] in one home: `first` has the legacy directory,
/// `second` one of its own.
pub(crate) struct Hosted {
    home: PathBuf,
    pub(crate) remote: PathBuf,
    pub(crate) tenant: TenantId,
    pub(crate) first: PersonalUiaRecord,
    pub(crate) second: PersonalUiaRecord,
}

fn private_dir(path: &Path) -> TestResult {
    use std::os::unix::fs::DirBuilderExt as _;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(ctx("private directory"))
}

fn private_file(path: &Path, bytes: &[u8]) -> TestResult {
    fs::write(path, bytes).map_err(ctx("private file"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(ctx("file mode"))
}

fn private_json(path: &Path, value: &Value) -> TestResult {
    private_file(path, &serde_json::to_vec(value).map_err(ctx("encode"))?)
}

fn record(tenant: &TenantId, id: &str) -> TestResult<PersonalUiaRecord> {
    serde_json::from_value(json!({
        "instance": {
            "scope": {
                "issuer": "host",
                "issuer_key_fingerprint": vec![1_u8; 32],
                "tenant": tenant,
                "user_id": OWNER,
            },
            "instance_id": id,
        },
        "coordinator_node": "host",
        "coordinator_key": vec![1_u8; 32],
        "canonical_session": format!("conversation-{id}"),
        "definition": {
            "id": "fixture.agent.personal@1",
            "revision": 1,
            "digest": "ab".repeat(32),
        },
        "config_revision": 1,
    }))
    .map_err(ctx("catalog record"))
}

/// Enrolls one owner device for each entry. Without a user it has no membership.
fn enroll(remote: &Path, tenant: &TenantId, devices: &[(&str, Option<&str>)]) -> TestResult {
    let mut pins = String::new();
    let mut bindings = Vec::new();
    for (number, (device, user)) in (1_u8..).zip(devices) {
        let node = NodeId::try_from_str(format!("node-{device}")).map_err(ctx("node"))?;
        DeviceRegistry::new(remote)
            .enroll(&DeviceRecord {
                node_id: node.clone(),
                device: DeviceId::try_from_str(*device).map_err(ctx("device"))?,
                tenant: tenant.clone(),
                tier: PermissionTier::Owner,
                revoked: false,
                approve_optin: false,
                label: (*device).to_owned(),
            })
            .map_err(ctx("enroll device"))?;
        let key = [number; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
        let hex: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
        pins.push_str(&format!("{node} | {hex}\n"));
        let Some(user) = user else { continue };
        let fingerprint = harw_node_transport::node_key_fingerprint(&key);
        bindings.push(json!({
            "user": user,
            "device": {
                "device": device,
                "node": node,
                "tenant": tenant,
                "fingerprint": some_or(fingerprint, "device key")?,
            },
            "issued_revision": bindings.len() + 1,
            "revoked_revision": null,
        }));
    }
    private_file(
        &remote.join(crate::session_listener::PEERS_FILE),
        pins.as_bytes(),
    )?;
    private_file(&remote.join("user-device-membership-v1.lock"), b"")?;
    private_json(
        &remote.join("user-device-membership-v1.json"),
        &json!({"version": 1, "revision": bindings.len(), "bindings": bindings}),
    )
}

impl Hosted {
    pub(crate) fn install(home: &Path) -> TestResult<Self> {
        Self::with_devices(home, &[("phone", Some(OWNER))])
    }

    fn with_devices(home: &Path, devices: &[(&str, Option<&str>)]) -> TestResult<Self> {
        let remote = remote_state_dir(home).map_err(TestError::Unexpected)?;
        let tenant = TenantId::try_from_str("tenant").map_err(ctx("tenant"))?;
        private_dir(&remote.join(STORE).join("catalog"))?;
        enroll(&remote, &tenant, devices)?;
        let hosted = Self {
            home: home.to_path_buf(),
            first: record(&tenant, "assistant-a")?,
            second: record(&tenant, "assistant-b")?,
            remote,
            tenant,
        };
        let (first, second) = (&hosted.first.instance, &hosted.second.instance);
        private_json(
            &hosted.remote.join(CONFIG_FILE),
            &json!({"version": 1, "owner": first.scope, "instance": first.instance_id}),
        )?;
        private_json(
            &hosted.remote.join(FLEET_FILE),
            &json!({"version": 1, "legacy": first, "additional": [second]}),
        )?;
        let catalog = hosted.catalog()?;
        for record in [&hosted.first, &hosted.second] {
            private_dir(&hosted.transcripts(record)?)?;
            catalog
                .compare_and_set(None, record)
                .map_err(ctx("publish assistant"))?;
        }
        Ok(hosted)
    }

    fn catalog(&self) -> TestResult<PersonalUiaCatalog> {
        PersonalUiaCatalog::open(&self.remote.join(STORE).join("catalog"))
            .map_err(ctx("open catalog"))
    }

    fn assistants(&self) -> HostedAssistants {
        HostedAssistants::new(&self.home, self.remote.clone(), self.tenant.clone())
    }

    pub(crate) fn directory(&self, record: &PersonalUiaRecord) -> TestResult<PathBuf> {
        let store = self.remote.join(STORE);
        if *record == self.first {
            return Ok(store);
        }
        StoreSlot::Independent
            .relative_root(&record.instance)
            .map(|relative| store.join(relative))
            .map_err(ctx("instance directory"))
    }

    pub(crate) fn transcripts(&self, record: &PersonalUiaRecord) -> TestResult<PathBuf> {
        Ok(self.directory(record)?.join(HOSTED_TRANSCRIPTS))
    }

    /// The opened conversation of `record` in `project` with one message.
    pub(crate) fn conversation(
        &self,
        record: &PersonalUiaRecord,
        project: &ProjectId,
    ) -> TestResult<ProjectConversation> {
        let (assistants, member) = (self.assistants(), member(record));
        let visit = visit(&assistants, record, &member);
        let opened = visit
            .open(&self.catalog()?, project, &|| true)
            .map_err(ctx("open conversation"))?;
        let opened = ready(opened)?;
        if !kept(&opened.transcripts, &opened.session) {
            say(&opened.transcripts, &opened.session)?;
        }
        Ok(opened)
    }
}

/// The local owner: a member without an enrolled device.
pub(crate) fn member(record: &PersonalUiaRecord) -> VerifiedUserMembership {
    let scope = &record.instance.scope;
    VerifiedUserMembership {
        user_id: scope.user_id.clone(),
        tenant: scope.tenant.clone(),
        device: DeviceId::from_str("local-owner"),
        node: scope.issuer.clone(),
        key_fingerprint: scope.issuer_key_fingerprint,
        issued_revision: 1,
    }
}

fn visit<'a>(
    assistants: &'a HostedAssistants,
    record: &'a PersonalUiaRecord,
    member: &'a VerifiedUserMembership,
) -> ProjectVisit<'a> {
    ProjectVisit {
        assistants,
        share_roots: &[],
        record,
        member,
    }
}

fn say(transcripts: &Path, session: &SessionId) -> TestResult {
    TranscriptStore::new(transcripts)
        .append(&TranscriptRecord::new(
            session.clone(),
            ThreadRef::from_str("root"),
            0,
            jiff::Timestamp::now(),
            RecordKind::Item,
            json!({"type": "user_message", "content": [{"type": "text", "text": "Hallo"}]}),
        ))
        .map_err(ctx("append message"))
}

fn ready<T>(outcome: ProjectOutcome<T>) -> TestResult<T> {
    match outcome {
        ProjectOutcome::Ready(value) => Ok(value),
        ProjectOutcome::Conflict(_) => Err(TestError::Unexpected("conflict".into())),
        ProjectOutcome::Refused(reason) => Err(TestError::Unexpected(format!("{reason:?}"))),
    }
}

fn refused<T>(outcome: Result<ProjectOutcome<T>, HostError>) -> Option<ProjectRefusal> {
    match outcome {
        Ok(ProjectOutcome::Refused(reason)) => Some(reason),
        _ => None,
    }
}

/// Lets the host share its projects with the tenant of [`Hosted`].
pub(crate) fn share(home: &Path) -> TestResult {
    let config = home.join("config.toml");
    let existing = fs::read_to_string(&config).map_err(ctx("read config"))?;
    fs::write(
        &config,
        format!(
            "{existing}\n[session_listener]\nnode_id = \"host\"\n\
             share_profile_sessions = \"continue\"\nshare_tenant = \"tenant\"\n"
        ),
    )
    .map_err(ctx("share projects"))
}

/// A home with the isolated project "Garden" and both assistants.
pub(crate) struct Case {
    pub(crate) world: World,
    pub(crate) hosted: Hosted,
    assistants: HostedAssistants,
    pub(crate) catalog: PersonalUiaCatalog,
    folder: PathBuf,
}

impl Case {
    pub(crate) fn new() -> TestResult<Self> {
        Self::with_devices(&[("phone", Some(OWNER))])
    }

    fn with_devices(devices: &[(&str, Option<&str>)]) -> TestResult<Self> {
        let world = World::new()?;
        let folder = world.isolated("garden")?;
        let hosted = Hosted::with_devices(&world.home, devices)?;
        Ok(Self {
            assistants: hosted.assistants(),
            catalog: hosted.catalog()?,
            world,
            hosted,
            folder,
        })
    }

    fn scope(&self, record: &PersonalUiaRecord) -> TestResult<ProjectScope> {
        let member = member(record);
        let own = visit(&self.assistants, record, &member)
            .own()
            .map_err(ctx("own scope"))?;
        some_or(own, "own scope")
    }

    fn project(&self) -> TestResult<ProjectRecord> {
        let records = self
            .scope(&self.hosted.first)?
            .records()
            .map_err(ctx("read registry"))?;
        some_or(records.into_iter().next(), "project")
    }

    pub(crate) fn project_id(&self) -> TestResult<ProjectId> {
        some_or(wire_project(&self.project()?.id), "project id")
    }

    fn thread(&self, record: &PersonalUiaRecord) -> TestResult<AssistantThreadId> {
        ProjectEntry::of(&self.scope(record)?, &self.project()?)
            .map(|entry| entry.thread)
            .map_err(ctx("project entry"))
    }

    fn open(
        &self,
        record: &PersonalUiaRecord,
    ) -> Result<ProjectOutcome<ProjectConversation>, HostError> {
        let project = self
            .project_id()
            .map_err(|error| HostError::Driver(error.to_string()))?;
        let member = member(record);
        visit(&self.assistants, record, &member).open(&self.catalog, &project, &|| true)
    }

    fn resolve(
        &self,
        record: &PersonalUiaRecord,
        thread: &AssistantThreadId,
        access: ProjectAccess,
    ) -> Result<ProjectConversation, HostError> {
        let member = member(record);
        visit(&self.assistants, record, &member).resolve(thread, access)
    }

    /// Deletes the part of `record` and keeps its conversation. `closing` runs
    /// between the decision and the last step.
    fn delete(
        &self,
        record: &PersonalUiaRecord,
        closing: impl FnOnce() -> TestResult,
    ) -> TestResult {
        let (scope, project) = (self.scope(record)?, self.project()?);
        let (home, owner) = (&scope.home, &scope.principal);
        let operation = begin_delete(home, &project.id, owner, project.revision, "Garden", false)
            .map_err(ctx("begin delete"))?;
        closing()?;
        let part =
            harw_memory::PartId::parse(project.part_id(owner).as_str()).map_err(ctx("part id"))?;
        let id = harw_memory::ProjectId::parse(project.id.as_str()).map_err(ctx("project id"))?;
        let store = scope.part_store();
        store
            .begin_delete(&part, &id)
            .map_err(ctx("close the part"))?;
        store.finish_delete(&part).map_err(ctx("empty the part"))?;
        confirm_part_teardown(home, &project.id, owner, &operation)
            .map_err(ctx("confirm teardown"))?;
        finish_delete(home, &project.id, owner, &operation, &scope.part_base)
            .map_err(ctx("finish delete"))?;
        Ok(())
    }
}

#[test]
fn the_principal_is_fixed_and_covers_the_complete_key() -> TestResult {
    let key = || -> TestResult<AssistantInstanceKey> {
        Ok(AssistantInstanceKey {
            scope: AssistantScope {
                issuer: NodeId::try_from_str("owner").map_err(ctx("issuer"))?,
                issuer_key_fingerprint: [1; 32],
                tenant: TenantId::try_from_str("tenant").map_err(ctx("tenant"))?,
                user_id: "maria".to_owned(),
            },
            instance_id: AssistantInstanceId::parse("assistant-a").map_err(ctx("instance"))?,
        })
    };
    let principal =
        |key: &AssistantInstanceKey| assistant_principal(key).map_err(ctx("derive principal"));
    let expected =
        UiaPrincipal::hosted("0719cf8b180c480850156e26c7572cc9d09deaaa8a027450da2f62fc4f1caa27")
            .map_err(ctx("expected principal"))?;
    assert!(principal(&key()?)? == expected);

    let mut others = [key()?, key()?, key()?, key()?, key()?];
    others[0].scope.issuer = NodeId::try_from_str("owne").map_err(ctx("issuer"))?;
    others[1].scope.issuer_key_fingerprint[31] = 2;
    others[2].scope.tenant = TenantId::try_from_str("tenant2").map_err(ctx("tenant"))?;
    others[3].scope.user_id = "marib".to_owned();
    others[4].instance_id = AssistantInstanceId::parse("assistant-b").map_err(ctx("instance"))?;
    for other in &others {
        assert!(principal(other)? != expected);
    }
    others[0].scope.issuer_key_fingerprint = [0; 32];
    assert!(assistant_principal(&others[0]).is_err());
    Ok(())
}

#[test]
fn only_a_readable_setting_shares_projects() -> TestResult {
    let case = Case::new()?;
    let (home, remote) = (&case.world.home, &case.hosted.remote);
    let first = &case.hosted.first;
    // The listener has no node ID yet, so nothing is known about its sharing.
    assert!(SharedProjects::current(home, remote).is_err());
    share(home)?;
    let shared = SharedProjects::current(home, remote).map_err(ctx("shared projects"))?;
    let shared = some_or(shared, "shared projects")?;
    let member = member(first);
    let listed = shared.visit(first, &member).list().map_err(ctx("list"))?;
    assert_eq!(listed.len(), 1);
    // The state of another profile is never answered for.
    assert!(SharedProjects::current(home, &home.join("other")).is_err());

    let config = home.join("config.toml");
    let text = fs::read_to_string(&config).map_err(ctx("read config"))?;
    fs::write(&config, text.replace("\"continue\"", "\"read\"")).map_err(ctx("read only"))?;
    let shared = SharedProjects::current(home, remote).map_err(ctx("read only sharing"))?;
    assert!(shared.is_none());
    fs::write(&config, "[session_listener").map_err(ctx("damage config"))?;
    assert!(matches!(
        SharedProjects::current(home, remote),
        Err(HostError::Storage(_))
    ));
    Ok(())
}

#[test]
fn opening_twice_gives_the_same_conversation_of_only_this_assistant() -> TestResult {
    let case = Case::new()?;
    let (first, second) = (&case.hosted.first, &case.hosted.second);
    let project = case.project_id()?;
    let owner = member(first);
    assert!(matches!(
        visit(&case.assistants, first, &owner).open(&case.catalog, &project, &|| false),
        Err(HostError::Revoked)
    ));
    let parts = harw_home::project_parts_dir(&case.hosted.directory(first)?);
    assert!(!parts.exists());

    let opened = ready(case.open(first).map_err(ctx("open"))?)?;
    let again = ready(case.open(first).map_err(ctx("open again"))?)?;
    assert_eq!(opened.session, again.session);
    assert!(opened.session != first.canonical_session);
    assert!(opened.label == "Garden" && opened.context.is_some());
    opened.recheck().map_err(ctx("recheck"))?;

    let other = ready(case.open(second).map_err(ctx("open the other"))?)?;
    assert!(other.session != opened.session && other.part_id != opened.part_id);
    let resolved = case
        .resolve(first, &opened.thread, ProjectAccess::Turn)
        .map_err(ctx("resolve"))?;
    assert!(resolved.session == opened.session && resolved.context.is_some());
    // The thread of the other assistant selects nothing here.
    assert!(matches!(
        case.resolve(first, &other.thread, ProjectAccess::Read),
        Err(HostError::NotFound)
    ));
    Ok(())
}

#[test]
fn an_interrupted_open_is_completed_by_the_next_one() -> TestResult {
    let case = Case::new()?;
    let project = case.project()?;
    for (record, bind) in [(&case.hosted.first, false), (&case.hosted.second, true)] {
        let scope = case.scope(record)?;
        let context = isolated_context(&scope, &project, SessionBinding::New);
        let context = some_or(context, "memory of the assistant")?;
        harw_runtime::prepare_project_home(&context).map_err(ctx("prepare part"))?;
        let thread = case.thread(record)?;
        if bind {
            let id = ThreadId::from_str(thread.as_str());
            let session = ThreadKey::of(record, &id)
                .map_err(ctx("thread session"))?
                .session();
            harw_runtime::bind_new_session(&context, &scope.hosted_transcripts(), &session)
                .map_err(ctx("bind session"))?;
        } else {
            assert!(matches!(
                case.resolve(record, &thread, ProjectAccess::Turn),
                Err(HostError::NotFound)
            ));
        }
        let opened = ready(case.open(record).map_err(ctx("open"))?)?;
        assert!(opened.thread == thread);
        case.resolve(record, &thread, ProjectAccess::Turn)
            .map_err(ctx("resolve"))?;
    }
    Ok(())
}

#[test]
fn a_deleted_memory_starts_empty_and_opens_again() -> TestResult {
    let case = Case::new()?;
    let id = case.project_id()?;
    for (record, whole) in [(&case.hosted.first, true), (&case.hosted.second, false)] {
        let member = member(record);
        let visit = visit(&case.assistants, record, &member);
        let start = |revision| visit.start_empty(&id, revision, &|| true);
        assert_eq!(
            refused(start(case.project()?.revision)),
            Some(ProjectRefusal::Unavailable)
        );
        let before = ready(case.open(record).map_err(ctx("open"))?)?;
        case.delete(record, || {
            assert_eq!(
                refused(start(case.project()?.revision)),
                Some(ProjectRefusal::Deleting)
            );
            Ok(())
        })?;
        assert_eq!(refused(case.open(record)), Some(ProjectRefusal::Deleted));

        let revision = case.project()?.revision;
        assert!(matches!(
            start(revision - 1),
            Ok(ProjectOutcome::Conflict(actual)) if actual == revision
        ));
        if whole {
            let entry = ready(start(revision).map_err(ctx("start empty"))?)?;
            assert!(entry.revision > revision);
            assert!(entry.state == ProjectMemoryState::Isolated);
            assert!(entry.settings.is_some_and(|settings| !settings.released));
        } else {
            // As after a crash: the part file is still the deleted one.
            let scope = case.scope(record)?;
            start_empty_part(&scope.home, &case.project()?.id, &scope.principal, revision)
                .map_err(ctx("start empty part"))?;
            assert!(matches!(
                case.resolve(record, &before.thread, ProjectAccess::Turn),
                Err(HostError::Denied(_))
            ));
        }
        let after = ready(case.open(record).map_err(ctx("open again"))?)?;
        assert_eq!(after.session, before.session);
        after.recheck().map_err(ctx("recheck"))?;
        case.resolve(record, &after.thread, ProjectAccess::Turn)
            .map_err(ctx("resolve"))?;
    }
    Ok(())
}

#[test]
fn only_a_kept_conversation_of_a_deleted_part_can_be_read() -> TestResult {
    let case = Case::new()?;
    let (first, second) = (&case.hosted.first, &case.hosted.second);
    let kept = ready(case.open(first).map_err(ctx("open"))?)?;
    say(&case.hosted.transcripts(first)?, &kept.session)?;
    // Opened, but never used.
    let unused = ready(case.open(second).map_err(ctx("open the other"))?)?;
    case.delete(first, || {
        for access in [ProjectAccess::Read, ProjectAccess::Turn] {
            assert!(matches!(
                case.resolve(first, &kept.thread, access),
                Err(HostError::Denied(_))
            ));
        }
        Ok(())
    })?;
    case.delete(second, || Ok(()))?;

    assert!(kept.recheck().is_err());
    let read = case
        .resolve(first, &kept.thread, ProjectAccess::Read)
        .map_err(ctx("read the kept conversation"))?;
    assert!(read.context.is_none() && read.session == kept.session);
    read.recheck().map_err(ctx("recheck"))?;
    assert!(matches!(
        case.resolve(first, &kept.thread, ProjectAccess::Turn),
        Err(HostError::Denied(_))
    ));
    assert!(matches!(
        case.resolve(second, &unused.thread, ProjectAccess::Read),
        Err(HostError::NotFound)
    ));
    Ok(())
}

#[test]
fn nothing_is_resolved_without_an_opened_verifiable_conversation() -> TestResult {
    let case = Case::new()?;
    let first = &case.hosted.first;
    let thread = case.thread(first)?;
    let named = AssistantThreadId::parse("plans").map_err(ctx("named thread"))?;
    for thread in [&thread, &named] {
        assert!(matches!(
            case.resolve(first, thread, ProjectAccess::Read),
            Err(HostError::NotFound)
        ));
    }
    ready(case.open(first).map_err(ctx("open"))?)?;
    let project = case.project_id()?;
    case.world.damage_registry()?;
    assert!(matches!(
        case.resolve(first, &thread, ProjectAccess::Read),
        Err(HostError::Denied(_))
    ));
    let member = member(first);
    let visit = visit(&case.assistants, first, &member);
    assert!(matches!(visit.list(), Err(HostError::Storage(_))));
    assert!(matches!(
        visit.open(&case.catalog, &project, &|| true),
        Err(HostError::Storage(_))
    ));
    Ok(())
}

#[test]
fn another_member_and_an_unshared_project_find_nothing() -> TestResult {
    let case = Case::new()?;
    let first = &case.hosted.first;
    let thread = ready(case.open(first).map_err(ctx("open"))?)?.thread;
    let project = case.project_id()?;
    let own = member(first);
    let listed = visit(&case.assistants, first, &own)
        .list()
        .map_err(ctx("list"))?;
    assert!(listed.len() == 1 && listed[0].thread == thread);

    let foreign = VerifiedUserMembership {
        user_id: OTHER.to_owned(),
        ..own.clone()
    };
    let elsewhere = [case.world.folder("elsewhere")?];
    let gone = [case.folder.join("missing")];
    let cases: [(&VerifiedUserMembership, &[PathBuf]); 3] =
        [(&foreign, &[]), (&own, &elsewhere), (&own, &gone)];
    for (member, share_roots) in cases {
        let visit = ProjectVisit {
            share_roots,
            ..visit(&case.assistants, first, member)
        };
        assert!(visit.list().map_err(ctx("list nothing"))?.is_empty());
        assert_eq!(
            refused(visit.open(&case.catalog, &project, &|| true)),
            Some(ProjectRefusal::Unknown)
        );
        assert!(matches!(
            visit.resolve(&thread, ProjectAccess::Read),
            Err(HostError::NotFound)
        ));
    }
    Ok(())
}

#[test]
fn an_unclear_owner_or_another_tenant_has_no_assistant() -> TestResult {
    let id = |hosted: &Hosted| hosted.first.instance.instance_id.clone();
    let several: [&[(&str, Option<&str>)]; 3] = [
        &[("phone", Some(OWNER)), ("tablet", Some(OTHER))],
        &[("phone", Some(OWNER)), ("tablet", None)],
        &[("phone", Some(OTHER))],
    ];
    for devices in several {
        let world = World::new()?;
        let hosted = Hosted::with_devices(&world.home, devices)?;
        assert!(matches!(
            hosted.assistants().find(&id(&hosted)),
            Err(HostError::NotFound)
        ));
    }
    let world = World::new()?;
    let both = [("phone", Some(OWNER)), ("tablet", Some(OWNER))];
    let hosted = Hosted::with_devices(&world.home, &both)?;
    let found = hosted
        .assistants()
        .find(&id(&hosted))
        .map_err(ctx("two devices of one owner"))?;
    assert_eq!(found.directory, hosted.directory(&hosted.first)?);

    let tenant = TenantId::try_from_str("tenant2").map_err(ctx("tenant"))?;
    let elsewhere = HostedAssistants::new(&world.home, hosted.remote.clone(), tenant);
    assert!(matches!(
        elsewhere.find(&id(&hosted)),
        Err(HostError::NotFound)
    ));
    let unknown = AssistantInstanceId::parse("assistant-c").map_err(ctx("instance"))?;
    assert!(matches!(
        hosted.assistants().find(&unknown),
        Err(HostError::NotFound)
    ));
    Ok(())
}

/// Whether the delete of a part of a hosted assistant is still open.
pub(crate) fn hosted_delete_open(home: &Path) -> TestResult<bool> {
    let pending = pending_operations(home).map_err(ctx("pending operations"))?;
    Ok(pending.iter().any(|work| {
        matches!(
            work,
            PendingWork::Delete { principal, .. } if principal.profile().is_none()
        )
    }))
}
