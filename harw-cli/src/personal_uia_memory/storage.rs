use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, OpenMode, ensure_owned_directory,
    ensure_private_regular, open_beneath, open_dir_at, same_file_at, write_atomic_at_with_outcome,
};
use harw_memory::{Fact, FactScope, FactStore, FactType};
use harw_protocol::uia::{AssistantInstanceKey, AssistantInstanceRef, CoordinatorRef, DefinitionRef};
use harw_runtime::{
    PersonalUiaBinding,
    personal_recall::{PersonalFactNamespace, fact_projection_digest},
};
use harw_session_host::{
    HostError,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaModelRoute, PersonalUiaRecord},
};
use harw_types::{ContentDigest, DeviceId, NodeId, SessionId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::personal_uia_provision::{open_private, private_child};

use super::{FACT_DESCRIPTION, PERSONA_DISCLOSURE_SLOT, valid_fact_name};

const DIR: &str = "memory-disclosures";
const LOCK: &str = ".disclosures.lock";
const MAX_RECORD_BYTES: usize = 16 * 1024;
const VERSION: u8 = 1;

/// One local-owner authorization for a named fact and exact device.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MemoryRecord {
    version: u8,
    pub(crate) revision: NonZeroU64,
    pub(crate) fact_name: String,
    pub(crate) fact_digest: ContentDigest,
    instance: AssistantInstanceKey,
    coordinator_node: NodeId,
    coordinator_key: [u8; 32],
    canonical_session: SessionId,
    definition: DefinitionRef,
    config_revision: NonZeroU64,
    model: PersonalUiaModelRoute,
    processor_route: String,
    device: DeviceId,
    device_node: NodeId,
    device_key: [u8; 32],
    membership_revision: u64,
    send_revision: NonZeroU64,
    send_expires_at: Timestamp,
    pub(crate) expires_at: Timestamp,
    allow_canonical_readership: bool,
    pub(crate) revoked: bool,
}

impl MemoryRecord {
    pub(super) fn grant(
        uia: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        send: &harw_session_host::uia_grants::PersonalUiaGrantState,
        requested: super::GrantDetails,
        revision: NonZeroU64,
    ) -> Result<Self, HostError> {
        let model = uia.model_route.clone().ok_or(HostError::Revoked)?;
        Ok(Self {
            version: VERSION,
            revision,
            fact_name: requested.fact_name,
            fact_digest: requested.fact_digest,
            instance: uia.instance.clone(),
            coordinator_node: uia.coordinator_node.clone(),
            coordinator_key: uia.coordinator_key,
            canonical_session: uia.canonical_session.clone(),
            definition: uia.definition.clone(),
            config_revision: uia.config_revision,
            model,
            processor_route: requested.processor_route,
            device: member.device.clone(),
            device_node: member.node.clone(),
            device_key: member.key_fingerprint,
            membership_revision: member.issued_revision,
            send_revision: send.revision,
            send_expires_at: send.expires_at,
            expires_at: requested.expires_at,
            allow_canonical_readership: true,
            revoked: false,
        })
    }

    pub(super) fn revoke(&self, revision: NonZeroU64) -> Self {
        Self {
            revision,
            revoked: true,
            ..self.clone()
        }
    }

    pub(crate) fn permits(
        &self,
        catalog: &PersonalUiaRecord,
        member: &VerifiedUserMembership,
        send_revision: NonZeroU64,
        send_expires_at: Timestamp,
        processor_route: &str,
        now: Timestamp,
    ) -> bool {
        !self.revoked
            && self.allow_canonical_readership
            && self.version == VERSION
            && now < self.expires_at
            && self.expires_at <= send_expires_at
            && self.instance == catalog.instance
            && self.coordinator_node == catalog.coordinator_node
            && self.coordinator_key == catalog.coordinator_key
            && self.canonical_session == catalog.canonical_session
            && self.definition == catalog.definition
            && self.config_revision == catalog.config_revision
            && Some(&self.model) == catalog.model_route.as_ref()
            && self.processor_route == processor_route
            && self.instance.scope.user_id == member.user_id
            && self.instance.scope.tenant == member.tenant
            && self.device == member.device
            && self.device_node == member.node
            && self.device_key == member.key_fingerprint
            && self.membership_revision == member.issued_revision
            && self.send_revision == send_revision
            && self.send_expires_at == send_expires_at
    }

    fn binding_for_local_check(&self) -> PersonalUiaBinding {
        PersonalUiaBinding {
            instance: AssistantInstanceRef {
                key: self.instance.clone(),
                coordinator: CoordinatorRef {
                    node: self.coordinator_node.clone(),
                    key_fingerprint: self.coordinator_key,
                    epoch: NonZeroU64::MIN,
                },
            },
            canonical_session: self.canonical_session.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
        }
    }

    fn slot(&self) -> Result<String, HostError> {
        slot_name(&self.device, &self.fact_name)
    }

    fn generation(&self) -> Result<String, HostError> {
        Ok(format!("{}-{}", self.slot()?, self.revision))
    }
}

/// The exact private instance directory opened during authorized mounting.
/// An ambient path is used by the legacy FactStore, so check it against that
/// pinned directory before admitting a memory row or opening its fact.
#[derive(Clone)]
pub(crate) struct RecallDirectory {
    path: PathBuf,
    instance: Arc<File>,
}

impl RecallDirectory {
    pub(crate) fn new(path: PathBuf, instance: Arc<File>) -> Self {
        Self { path, instance }
    }

    fn require_current(&self) -> Result<(), HostError> {
        if !same_identity(&open_private(&self.path)?, &self.instance)? {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    pub(crate) fn current_persona(
        &self,
        record: &PersonalUiaRecord,
    ) -> Result<crate::personal_uia_persona::Snapshot, HostError> {
        self.require_current()?;
        let persona = crate::personal_uia_persona::current(&self.instance, record)?;
        self.require_current()?;
        Ok(persona)
    }

    /// Check the exact Persona and disclosure row together, before model
    /// dispatch. Both stay read-locked while the caller checks its send grant.
    pub(crate) fn revalidate_persona_disclosure(
        &self,
        record: &PersonalUiaRecord,
        persona: &crate::personal_uia_persona::Snapshot,
        expected: &MemoryRecord,
        check: impl FnOnce(&MemoryRecord) -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if expected.fact_name != PERSONA_DISCLOSURE_SLOT || expected.revoked {
            return Err(HostError::Revoked);
        }
        self.require_current()?;
        crate::personal_uia_persona::with_current_snapshot(&self.instance, record, persona, || {
            self.with_current_disclosure(&expected.device, PERSONA_DISCLOSURE_SLOT, |grant| {
                if grant != expected {
                    return Err(HostError::Revoked);
                }
                check(grant)
            })?;
            self.require_current()
        })
    }

    /// Keep publication or revocation excluded while checking the precise
    /// host/send binding. The CLI's publisher tries the exclusive memory lock
    /// and never waits on it while holding membership or catalog policy.
    pub(crate) fn with_current_disclosure(
        &self,
        device: &DeviceId,
        name: &str,
        check: impl FnOnce(&MemoryRecord) -> Result<(), HostError>,
    ) -> Result<MemoryRecord, HostError> {
        self.require_current()?;
        let directory = open_disclosures(&self.instance)?.ok_or(HostError::NotFound)?;
        let lock = open_beneath(directory.as_fd(), Path::new(LOCK), OpenMode::read_only())?;
        ensure_private_regular(&lock)?;
        lock.try_lock_shared().map_err(|_| HostError::Revoked)?;
        if lock.metadata()?.nlink() != 1
            || !same_file_at(directory.as_fd(), Path::new(LOCK), &lock)?
        {
            return Err(HostError::Revoked);
        }
        let record = read_record(&directory, device, name)?.ok_or(HostError::NotFound)?;
        check(&record)?;
        self.require_current_disclosures(&directory)?;
        Ok(record)
    }

    fn require_current_disclosures(&self, directory: &File) -> Result<(), HostError> {
        self.require_current()?;
        let current = open_disclosures(&self.instance)?.ok_or(HostError::Revoked)?;
        if !same_identity(directory, &current)? {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    pub(crate) fn open_facts(&self, record: &MemoryRecord) -> Result<Arc<FactStore>, HostError> {
        self.require_current()?;
        let directory = open_disclosures(&self.instance)?.ok_or(HostError::NotFound)?;
        let store = open_fact_store(&self.path, record)?;
        self.require_current_disclosures(&directory)?;
        Ok(store)
    }
}

#[cfg(test)]
pub(crate) fn load(
    instance_dir: &Path,
    device: &DeviceId,
    fact_name: &str,
) -> Result<Option<MemoryRecord>, HostError> {
    load_at(&open_private(instance_dir)?, device, fact_name)
}

pub(super) fn load_at(
    instance: &File,
    device: &DeviceId,
    fact_name: &str,
) -> Result<Option<MemoryRecord>, HostError> {
    let Some(directory) = open_disclosures(instance)? else {
        return Ok(None);
    };
    read_record(&directory, device, fact_name)
}

pub(crate) fn open_fact_store(
    instance_dir: &Path,
    record: &MemoryRecord,
) -> Result<Arc<FactStore>, HostError> {
    if record.fact_name == PERSONA_DISCLOSURE_SLOT
        || record.revoked
        || Timestamp::now() >= record.expires_at
    {
        return Err(HostError::Revoked);
    }
    let instance = open_private(instance_dir)?;
    let directory = open_disclosures(&instance)?.ok_or(HostError::NotFound)?;
    if read_record(&directory, &record.device, &record.fact_name)?.as_ref() != Some(record) {
        return Err(HostError::Revoked);
    }
    let generation = record.generation()?;
    let generation_dir = open_private_child(&directory, &generation)?;
    let space = PersonalFactNamespace::from_instance(&record.instance).space;
    let root = open_private_child(&generation_dir, &space)?;
    open_private_child(&root, "facts")?;
    let path = instance_dir.join(DIR).join(generation).join(space);
    let store = FactStore::open_existing(path, FactScope::Project).map_err(|_| storage_error())?;
    Ok(Arc::new(store))
}

/// Publish the record last so stale policy cannot refer to incomplete content.
pub(super) fn publish(
    instance: &File,
    instance_path: &Path,
    expected: Option<&MemoryRecord>,
    next: &MemoryRecord,
    body: Option<&str>,
) -> Result<(), HostError> {
    let revision = expected.map_or(Some(NonZeroU64::MIN), |row| row.revision.checked_add(1));
    let body_required = !next.revoked && next.fact_name != PERSONA_DISCLOSURE_SLOT;
    if Some(next.revision) != revision || body.is_some() != body_required {
        return Err(HostError::Revoked);
    }
    let directory = private_child(instance, DIR)?;
    let lock = open_beneath(
        directory.as_fd(),
        Path::new(LOCK),
        OpenMode {
            create: true,
            ..OpenMode::read_write()
        },
    )?;
    ensure_private_regular(&lock)?;
    lock.try_lock()
        .map_err(|_| HostError::Busy("Personal-UIA-Faktfreigabe ist belegt.".into()))?;
    if lock.metadata()?.nlink() != 1
        || !same_file_at(directory.as_fd(), Path::new(LOCK), &lock)?
        || read_record(&directory, &next.device, &next.fact_name)?.as_ref() != expected
    {
        return Err(HostError::Revoked);
    }
    let reopened = open_private(instance_path)?;
    if !same_identity(instance, &reopened)? {
        return Err(HostError::Revoked);
    }
    if let Some(body) = body {
        write_fact(&directory, instance_path, next, body)?;
    }
    if !next.revoked && Timestamp::now() >= next.expires_at {
        return Err(HostError::Revoked);
    }
    let bytes = serde_json::to_vec(next).map_err(|_| storage_error())?;
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(storage_error());
    }
    let name = format!("{}.json", next.slot()?);
    match write_atomic_at_with_outcome(
        directory.as_fd(),
        OsStr::new(&name),
        &bytes,
        AtomicWriteOptions::private(),
    )? {
        AtomicWriteOutcome::Committed => Ok(()),
        AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
            "Schreibstatus der Personal-UIA-Faktfreigabe unklar. Prüfe den aktuellen Eintrag."
                .into(),
        )),
    }
}

fn write_fact(
    directory: &File,
    instance: &Path,
    record: &MemoryRecord,
    body: &str,
) -> Result<(), HostError> {
    let generation = record.generation()?;
    let generation_dir = private_child(directory, &generation)?;
    let space = PersonalFactNamespace::from_instance(&record.instance).space;
    let root_fd = private_child(&generation_dir, &space)?;
    let _facts = private_child(&root_fd, "facts")?;
    let root = instance.join(DIR).join(generation).join(space);
    if !same_identity(&open_private(&root)?, &root_fd)? {
        return Err(HostError::Revoked);
    }
    let store = FactStore::open_existing(&root, FactScope::Project).map_err(|_| storage_error())?;
    let time = time::OffsetDateTime::now_utc();
    store
        .write(&Fact {
            name: record.fact_name.clone(),
            description: FACT_DESCRIPTION.to_owned(),
            fact_type: FactType::Fact,
            scope: FactScope::Project,
            created: time,
            updated: time,
            confidence: 1.0,
            sources: Vec::new(),
            tags: Vec::new(),
            body: body.to_owned(),
        })
        .map_err(|_| storage_error())?;
    let digest =
        fact_projection_digest(&record.binding_for_local_check(), &store, &record.fact_name)
            .map_err(|_| storage_error())?;
    if digest != record.fact_digest {
        return Err(storage_error());
    }
    Ok(())
}

fn read_record(
    directory: &File,
    device: &DeviceId,
    fact_name: &str,
) -> Result<Option<MemoryRecord>, HostError> {
    let name = format!("{}.json", slot_name(device, fact_name)?);
    let file = match open_beneath(directory.as_fd(), Path::new(&name), OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure_private_regular(&file)?;
    if file.metadata()?.nlink() != 1 {
        return Err(storage_error());
    }
    let mut bytes = Vec::new();
    file.take((MAX_RECORD_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(storage_error());
    }
    let record: MemoryRecord = serde_json::from_slice(&bytes).map_err(|_| storage_error())?;
    if record.version != VERSION
        || record.device != *device
        || record.fact_name != fact_name
        || record.expires_at > record.send_expires_at
        || !record.allow_canonical_readership
        || !record.model.is_valid()
    {
        return Err(storage_error());
    }
    Ok(Some(record))
}

fn open_disclosures(instance: &File) -> Result<Option<File>, HostError> {
    match open_private_child(instance, DIR) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn open_private_child(parent: &File, child: &str) -> io::Result<File> {
    let directory = open_dir_at(parent.as_fd(), Path::new(child))?;
    ensure_owned_directory(&directory)?;
    if directory.metadata()?.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private directory required",
        ));
    }
    Ok(directory)
}

pub(super) fn same_identity(expected: &File, actual: &File) -> io::Result<bool> {
    let expected = expected.metadata()?;
    let actual = actual.metadata()?;
    Ok(expected.dev() == actual.dev() && expected.ino() == actual.ino())
}

fn slot_name(device: &DeviceId, fact_name: &str) -> Result<String, HostError> {
    let domain = if fact_name == PERSONA_DISCLOSURE_SLOT {
        "harw.personal-uia.persona-slot/v1"
    } else if valid_fact_name(fact_name) {
        "harw.personal-uia.memory-slot/v1"
    } else {
        return Err(HostError::Protocol(
            "Ungültiger Personal-UIA-Faktname.".into(),
        ));
    };
    let value = serde_json::to_vec(&(domain, device, fact_name))
        .map_err(|_| storage_error())?;
    Ok(ContentDigest::of(&value).to_string())
}

fn storage_error() -> HostError {
    HostError::Storage("Personal-UIA-Faktfreigabe nicht verfügbar.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};
    use harw_protocol::uia::{AssistantCapability, AssistantInstanceId, AssistantScope};
    use harw_runtime::personal_recall::fact_text_projection_digest;
    use harw_session_host::uia_grants::PersonalUiaGrantState;
    use harw_types::{ModelId, ProviderId, TenantId};
    use jiff::SignedDuration;

    fn fixture() -> std::result::Result<
        (
            PersonalUiaRecord,
            VerifiedUserMembership,
            PersonalUiaGrantState,
            Timestamp,
        ),
        Box<dyn std::error::Error>,
    > {
        let coordinator = NodeId::try_from_str("memory-coordinator")?;
        let member = VerifiedUserMembership {
            user_id: "fixture-owner".to_owned(),
            tenant: TenantId::try_from_str("fixture-tenant")?,
            device: DeviceId::try_from_str("fixture-device")?,
            node: NodeId::try_from_str("fixture-client-node")?,
            key_fingerprint: [2; 32],
            issued_revision: 3,
        };
        let record = PersonalUiaRecord {
            instance: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: coordinator.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: member.tenant.clone(),
                    user_id: member.user_id.clone(),
                },
                instance_id: AssistantInstanceId::parse("fixture-personal-uia")?,
            },
            coordinator_node: coordinator,
            coordinator_key: [1; 32],
            canonical_session: SessionId::new(),
            definition: DefinitionRef {
                id: "fixture.persona".to_owned(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"fixture definition"),
            },
            config_revision: NonZeroU64::MIN,
            model_route: Some(PersonalUiaModelRoute {
                provider: ProviderId::from("fixture-provider"),
                model: ModelId::from("fixture-model"),
            }),
        };
        let now = Timestamp::now();
        let send = PersonalUiaGrantState {
            node: member.node.clone(),
            key_fingerprint: member.key_fingerprint,
            membership_revision: member.issued_revision,
            revision: NonZeroU64::MIN,
            expires_at: now.checked_add(SignedDuration::from_secs(600))?,
            capabilities: vec![
                AssistantCapability::ReadConversation,
                AssistantCapability::SendMessage,
            ],
            revoked: false,
        };
        Ok((record, member, send, now))
    }

    #[test]
    fn persona_preflight_holds_disclosure_while_checking_host_and_excludes_retired_pairs()
    -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = directory
            .path()
            .canonicalize()
            .map_err(ctx("fixture path"))?;
        let instance = Arc::new(open_private(&path).map_err(ctx("private fixture directory"))?);
        let (uia, member, send, _) = fixture().map_err(ctx("fixture authority"))?;
        let persona = crate::personal_uia_persona::current(&instance, &uia)
            .map_err(ctx("current Persona"))?;
        let consent = MemoryRecord::grant(
            &uia,
            &member,
            &send,
            super::super::GrantDetails {
                fact_name: PERSONA_DISCLOSURE_SLOT.to_owned(),
                fact_digest: ContentDigest::of(b"fixture Persona"),
                processor_route: "fixture-route".to_owned(),
                expires_at: send.expires_at,
            },
            NonZeroU64::MIN,
        )
        .map_err(ctx("persona grant"))?;
        publish(&instance, &path, None, &consent, None).map_err(ctx("publish consent"))?;
        let revoked = consent.revoke(some_or(consent.revision.checked_add(1), "next revision")?);
        let mounted = RecallDirectory::new(path.clone(), Arc::clone(&instance));

        let host_checks = std::cell::Cell::new(0);
        let revalidate_host = |_: &MemoryRecord| {
            host_checks.set(host_checks.get() + 1);
            // The standalone owner revoker cannot publish while this exact
            // preflight holds both the Persona and disclosure read fences.
            assert!(matches!(
                publish(&instance, &path, Some(&consent), &revoked, None),
                Err(HostError::Busy(_)),
            ));
            Ok(())
        };

        let mismatched = crate::personal_uia_persona::Snapshot {
            revision: persona.revision + 1,
            fields: persona.fields.clone(),
        };
        assert!(matches!(
            mounted.revalidate_persona_disclosure(&uia, &mismatched, &consent, revalidate_host),
            Err(HostError::Revoked),
        ));
        mounted
            .revalidate_persona_disclosure(&uia, &persona, &consent, revalidate_host)
            .map_err(ctx("held preflight"))?;
        publish(&instance, &path, Some(&consent), &revoked, None)
            .map_err(ctx("publish revocation"))?;
        assert!(matches!(
            mounted.revalidate_persona_disclosure(&uia, &persona, &consent, revalidate_host),
            Err(HostError::Revoked),
        ));
        assert_eq!(host_checks.get(), 1);
        Ok(())
    }

    #[test]
    fn persists_only_exact_authority_and_reads_without_creating_state() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = directory
            .path()
            .canonicalize()
            .map_err(ctx("fixture path"))?;
        let instance = open_private(&path).map_err(ctx("private fixture directory"))?;
        let (uia, member, send, now) = fixture().map_err(ctx("fixture authority"))?;
        let name = "fixture-fact";
        assert!(
            load(&path, &member.device, name)
                .map_err(ctx("preview read"))?
                .is_none()
        );
        assert!(!path.join(DIR).exists());

        let body = "Fixture fact text.\n";
        let record = MemoryRecord::grant(
            &uia,
            &member,
            &send,
            super::super::GrantDetails {
                fact_name: name.to_owned(),
                fact_digest: fact_text_projection_digest(FACT_DESCRIPTION, body)
                    .map_err(ctx("digest"))?,
                processor_route: "fixture-route".to_owned(),
                expires_at: now
                    .checked_add(SignedDuration::from_secs(300))
                    .map_err(ctx("deadline"))?,
            },
            NonZeroU64::MIN,
        )
        .map_err(ctx("draft grant"))?;
        publish(&instance, &path, None, &record, Some(body)).map_err(ctx("publish grant"))?;
        let persisted = some_or(
            load(&path, &member.device, name).map_err(ctx("read grant"))?,
            "grant",
        )?;
        assert!(record == persisted);
        assert!(persisted.permits(
            &uia,
            &member,
            send.revision,
            send.expires_at,
            "fixture-route",
            now
        ));
        let wrong_revision = some_or(NonZeroU64::MIN.checked_add(1), "next revision")?;
        assert!(!persisted.permits(
            &uia,
            &member,
            wrong_revision,
            send.expires_at,
            "fixture-route",
            now
        ));
        let mut replacement_member = member.clone();
        replacement_member.issued_revision += 1;
        assert!(!persisted.permits(
            &uia,
            &replacement_member,
            send.revision,
            send.expires_at,
            "fixture-route",
            now,
        ));
        assert!(!persisted.permits(
            &uia,
            &member,
            send.revision,
            persisted.expires_at,
            "fixture-route",
            now,
        ));
        let mut other_member = member.clone();
        other_member.key_fingerprint = [3; 32];
        assert!(!persisted.permits(
            &uia,
            &other_member,
            send.revision,
            send.expires_at,
            "fixture-route",
            now
        ));
        let mut other_conversation = uia.clone();
        other_conversation.canonical_session = SessionId::new();
        assert!(!persisted.permits(
            &other_conversation,
            &member,
            send.revision,
            send.expires_at,
            "fixture-route",
            now
        ));
        assert!(!persisted.permits(
            &uia,
            &member,
            send.revision,
            send.expires_at,
            "new-route",
            now
        ));
        assert!(!persisted.permits(
            &uia,
            &member,
            send.revision,
            send.expires_at,
            "fixture-route",
            persisted.expires_at
        ));
        let mounted = RecallDirectory::new(
            path.clone(),
            Arc::new(
                instance
                    .try_clone()
                    .map_err(ctx("clone instance directory"))?,
            ),
        );
        let witnessed = mounted
            .with_current_disclosure(&member.device, name, |held| {
                assert!(held == &persisted);
                // The owner CLI must fail fast while a send-target authorization
                // holds the exact disclosure. It can retry after that decision.
                let revoke = held.revoke(wrong_revision);
                assert!(matches!(
                    publish(&instance, &path, Some(held), &revoke, None),
                    Err(HostError::Busy(_))
                ));
                Ok(())
            })
            .map_err(ctx("order exact memory read"))?;
        assert!(witnessed == persisted);
        let facts = mounted
            .open_facts(&persisted)
            .map_err(ctx("mount approved fact"))?;
        assert_eq!(
            fact_projection_digest(&record.binding_for_local_check(), &facts, name)
                .map_err(ctx("read approved fact"))?,
            record.fact_digest,
        );
        assert!(publish(&instance, &path, None, &record, Some(body)).is_err());
        let revoked = record.revoke(wrong_revision);
        publish(&instance, &path, Some(&record), &revoked, None)
            .map_err(ctx("revoke exact fact"))?;
        assert!(open_fact_store(&path, &record).is_err());
        assert!(open_fact_store(&path, &revoked).is_err());
        let retired = directory.path().join("retired-instance");
        let fixture = path.join("retarget-test");
        let original =
            private_child(&instance, "retarget-test").map_err(ctx("create retarget fixture"))?;
        let still_mounted = RecallDirectory::new(fixture.clone(), Arc::new(original));
        std::fs::rename(&fixture, &retired).map_err(ctx("retire original instance directory"))?;
        private_child(&instance, "retarget-test").map_err(ctx("install replacement fixture"))?;
        assert!(matches!(
            still_mounted.with_current_disclosure(&member.device, name, |_| {
                Err(HostError::Protocol(
                    "retargeted mount reached authority".into(),
                ))
            }),
            Err(HostError::Revoked)
        ));
        assert!(matches!(
            still_mounted.open_facts(&persisted),
            Err(HostError::Revoked)
        ));
        assert!(!revoked.permits(
            &uia,
            &member,
            send.revision,
            send.expires_at,
            "fixture-route",
            now
        ));
        Ok(())
    }
    #[test]
    fn persona_uses_an_exact_revocable_disclosure_without_fact_content() -> TestResult {
        let local = tempfile::tempdir().map_err(ctx("fixture directory"))?;
        let path = local.path().canonicalize().map_err(ctx("fixture path"))?;
        let instance = open_private(&path).map_err(ctx("private fixture directory"))?;
        let (uia, member, send, now) = fixture().map_err(ctx("fixture authority"))?;
        assert!(!valid_fact_name(PERSONA_DISCLOSURE_SLOT));
        let projection = ContentDigest::of(b"exact persona JSON");
        let record = MemoryRecord::grant(
            &uia,
            &member,
            &send,
            super::super::GrantDetails {
                fact_name: PERSONA_DISCLOSURE_SLOT.to_owned(),
                fact_digest: projection,
                processor_route: "fixture-route".to_owned(),
                expires_at: now
                    .checked_add(SignedDuration::from_secs(300))
                    .map_err(ctx("deadline"))?,
            },
            NonZeroU64::MIN,
        )
        .map_err(ctx("draft owner grant"))?;
        assert!(publish(&instance, &path, None, &record, Some("unreviewed input")).is_err());
        publish(&instance, &path, None, &record, None)
            .map_err(ctx("publish projection binding"))?;
        assert!(
            !path
                .join(DIR)
                .join(record.generation().map_err(ctx("reserved generation"))?)
                .exists()
        );
        assert!(open_fact_store(&path, &record).is_err());
        let reopened = RecallDirectory::new(
            path.clone(),
            Arc::new(instance.try_clone().map_err(ctx("directory"))?),
        );
        let snapshot = reopened
            .with_current_disclosure(&member.device, PERSONA_DISCLOSURE_SLOT, |row| {
                if row.fact_digest != projection
                    || !row.permits(
                        &uia,
                        &member,
                        send.revision,
                        send.expires_at,
                        "fixture-route",
                        now,
                    )
                {
                    return Err(HostError::Revoked);
                }
                Ok(())
            })
            .map_err(ctx("read exact projection binding"))?;
        assert!(snapshot == record);
        let revoked = record.revoke(some_or(record.revision.checked_add(1), "next revision")?);
        publish(&instance, &path, Some(&record), &revoked, None)
            .map_err(ctx("revoke projection"))?;
        assert!(
            reopened
                .with_current_disclosure(&member.device, PERSONA_DISCLOSURE_SLOT, |row| {
                    if row.permits(
                        &uia,
                        &member,
                        send.revision,
                        send.expires_at,
                        "fixture-route",
                        now,
                    ) {
                        Ok(())
                    } else {
                        Err(HostError::Revoked)
                    }
                })
                .is_err()
        );
        Ok(())
    }
}
