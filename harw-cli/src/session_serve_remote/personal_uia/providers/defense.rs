//! Assignments of the server protection to the owner's assistants. Every check
//! of a device and every change live in `personal_uia_defense::remote`. This
//! only names the mounted instances and supplies the current DoD snapshot.

use std::{collections::HashMap, sync::Arc};

use harw_protocol::{
    dod::{Snapshot, SnapshotRequest},
    uia::{AssistantDefenseReply, AssistantDefenseRequest, AssistantInstanceRef},
};
use harw_runtime::dod_watch::DodOwnerHandle;
use harw_session_host::{
    AssistantAdmission, AssistantDefenseProvider, AssistantNotebookWitness, HostError,
    dod_read::DodReadOptions, uia_catalog::PersonalUiaRecord,
};

use super::Mount;
use crate::{
    personal_uia_defense::remote::Visit,
    personal_uia_memory::RecallDirectory,
    personal_uia_workbench::setup::{Source, identity},
};

/// Without a mounted DoD owner the assignments can still be read and ended.
pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    let identity = identity(mount.remote)?;
    let mut rows = HashMap::new();
    for mounted in mount.instances {
        let row = Row {
            source: Source {
                home: mount.home.to_owned(),
                remote: mount.remote_dir.to_owned(),
                profile: mount.profile_name.to_owned(),
                identity,
                instance: mounted.instance.clone(),
                directory: Arc::clone(&mounted.instance_state),
            },
            record: mounted.record.clone(),
            directory: mounted.recall_directory(),
        };
        if rows.insert(mounted.instance.clone(), row).is_some() {
            return Err(HostError::Revoked);
        }
    }
    mount.host.install_persistent_uia_defense(Arc::new(Fleet {
        rows,
        owner: mount.dod_watch.cloned(),
    }))
}

/// Record and directory only serve the display name. A visit checks the
/// record which the host has just admitted.
struct Row {
    source: Source,
    record: PersonalUiaRecord,
    directory: RecallDirectory,
}

struct Fleet {
    rows: HashMap<AssistantInstanceRef, Row>,
    owner: Option<DodOwnerHandle>,
}

impl Fleet {
    /// A stored assignment can name an earlier start of this host, so only the
    /// key of the assistant counts.
    fn row(&self, other: &AssistantInstanceRef) -> Option<&Row> {
        self.rows
            .values()
            .find(|row| row.source.instance.key == other.key)
    }

    fn name(&self, other: &AssistantInstanceRef) -> Option<String> {
        let row = self.row(other)?;
        let persona = row.directory.current_persona(&row.record).ok()?;
        persona.fields.name().map(str::to_owned)
    }
}

impl AssistantDefenseProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &AssistantDefenseRequest,
        attached: &dyn Fn() -> bool,
    ) -> Result<(AssistantDefenseReply, Box<dyn AssistantNotebookWitness>), HostError> {
        let source = &self
            .rows
            .get(admission.instance())
            .ok_or(HostError::NotFound)?
            .source;
        let name = |other: &AssistantInstanceRef| self.name(other);
        let read = |request: SnapshotRequest, options: DodReadOptions| {
            crate::dod_session_view::snapshot(&source.home, request, options, self.owner.as_ref())
                .map_err(|_| HostError::Denied("DoD snapshot unavailable".into()))
        };
        let snapshot = || {
            read(
                SnapshotRequest {
                    include_inbox: true,
                    ..Default::default()
                },
                DodReadOptions::default(),
            )
        };
        // Only the host names the actor. A device without it learns nothing
        // about any answer.
        let answered = |receipt: Option<&str>| -> Result<Option<Snapshot>, HostError> {
            let Some(actor) = admission.dod_answer_actor() else {
                return Ok(None);
            };
            let mut snapshot = read(
                SnapshotRequest {
                    include_inbox: true,
                    receipt_request_id: receipt.map(str::to_owned),
                    ..Default::default()
                },
                DodReadOptions {
                    question_paging: true,
                    actor: Some(actor.to_owned()),
                    ..Default::default()
                },
            )?;
            let inbox = snapshot
                .inbox
                .as_mut()
                .ok_or_else(|| HostError::Denied("DoD inbox unavailable".into()))?;
            inbox.answer_scope = Some(actor.to_owned());
            snapshot
                .validate()
                .map_err(|_| HostError::Denied("DoD snapshot unavailable".into()))?;
            Ok(Some(snapshot))
        };
        Visit {
            source,
            record,
            member: admission.member(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
            name: &name,
            snapshot: &snapshot,
            answered: &answered,
        }
        .execute(request, attached)
    }
}

#[cfg(test)]
mod tests {
    use std::{fs::File, num::NonZeroU64};

    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, CoordinatorRef, DefinitionRef,
    };
    use harw_types::{ContentDigest, NodeId, SessionId, TenantId};

    use super::*;

    #[test]
    fn an_assignment_from_an_earlier_start_still_finds_its_assistant()
    -> Result<(), Box<dyn std::error::Error>> {
        let node = NodeId::try_from_str("coordinator")?;
        let key = AssistantInstanceKey {
            instance_id: AssistantInstanceId::parse("personal")?,
            scope: AssistantScope {
                issuer: node.clone(),
                issuer_key_fingerprint: [1; 32],
                tenant: TenantId::try_from_str("fixture-tenant")?,
                user_id: "owner".into(),
            },
        };
        let instance = AssistantInstanceRef {
            key: key.clone(),
            coordinator: CoordinatorRef {
                node: node.clone(),
                key_fingerprint: [1; 32],
                epoch: NonZeroU64::new(5).ok_or("epoch")?,
            },
        };
        let temp = tempfile::tempdir()?;
        let directory = Arc::new(File::open(temp.path())?);
        let row = Row {
            source: Source {
                home: temp.path().to_owned(),
                remote: temp.path().to_owned(),
                profile: "default".to_owned(),
                identity: identity(&directory)?,
                instance: instance.clone(),
                directory: Arc::clone(&directory),
            },
            record: PersonalUiaRecord {
                instance: key,
                coordinator_node: node,
                coordinator_key: [1; 32],
                canonical_session: SessionId::try_from_str("fixture-session")?,
                definition: DefinitionRef {
                    id: "harwness.agent.fixture-uia@1".to_owned(),
                    revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"fixture"),
                },
                config_revision: NonZeroU64::MIN,
                model_route: None,
                profile_policy: None,
                created_at: None,
                lifecycle: Default::default(),
            },
            directory: RecallDirectory::new(temp.path().to_owned(), directory),
        };
        let fleet = Fleet {
            rows: HashMap::from([(instance.clone(), row)]),
            owner: None,
        };

        let mut earlier = instance.clone();
        earlier.coordinator.epoch = NonZeroU64::MIN;
        assert!(fleet.row(&earlier).is_some());
        let mut other = instance.clone();
        other.key.instance_id = AssistantInstanceId::parse("other")?;
        assert!(fleet.row(&other).is_none());
        let mut foreign = instance;
        foreign.key.scope.user_id = "another-owner".into();
        assert!(fleet.row(&foreign).is_none());
        Ok(())
    }
}
