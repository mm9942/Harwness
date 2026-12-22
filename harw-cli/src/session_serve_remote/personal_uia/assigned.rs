//! Optional owner-only incident projection. A source outage, an unavailable
//! profile or a concurrent policy writer removes guidance from this read.
//! Mandatory notifications and ordinary DoD access are independent.

mod overview;

use harw_protocol::{
    dod::{
        AssignedIncident, AssignedIncidentDetail, ExportSource, ReadState, Snapshot,
        SnapshotRequest,
    },
    uia::AssistantDefenseProcessor,
};
use harw_runtime::{dod_watch::DodOwnerHandle, personal_recall::processor_route_for_config};
use harw_session_host::{
    AssistantAdmission, AssistantPresentationProvider, dod_read::DodReadOptions,
};
use harw_types::PermissionTier;

use super::{events::EventMount, *};
use crate::{
    personal_uia_defense::{AssignedReader, AssignedSource},
    personal_uia_grant::active_device,
    personal_uia_provision::open_private,
    personal_uia_recall::ProcessorRoutePolicy,
};

pub(in crate::session_serve_remote) struct AssignedRead {
    mount: EventMount,
    remote: PathBuf,
    catalog: Arc<PersonalUiaCatalog>,
    grants: Arc<dyn AssistantGrantAuthority>,
    presentation: Arc<CatalogPersonalUiaPresentation>,
}

impl AssignedRead {
    pub(super) fn new(
        mount: EventMount,
        remote: &Path,
        catalog: Arc<PersonalUiaCatalog>,
        grants: Arc<dyn AssistantGrantAuthority>,
        presentation: Arc<CatalogPersonalUiaPresentation>,
    ) -> Self {
        Self {
            mount,
            remote: remote.to_owned(),
            catalog,
            grants,
            presentation,
        }
    }

    /// `answers` is None when no details were requested. `Some(false)` withholds
    /// operator answers from this reader.
    pub(in crate::session_serve_remote) fn append(
        &self,
        host: &SessionHost,
        member: &VerifiedUserMembership,
        snapshot: &mut Snapshot,
        answers: Option<bool>,
    ) {
        snapshot.assignments.clear();
        snapshot.assigned_details.clear();
        let Ok((rows, details)) = self.project(host, member, snapshot, answers) else {
            return;
        };
        snapshot.assignments = rows;
        snapshot.assigned_details = details;
        if snapshot.validate().is_err() {
            // An optional detail never costs its row, nor a row the alert.
            snapshot.assigned_details.clear();
            if snapshot.validate().is_err() {
                snapshot.assignments.clear();
            }
        }
    }

    /// Preflight a dedicated overview before touching the gateway export.
    /// Full alert reads have separate authority and always run independently.
    pub(in crate::session_serve_remote) fn admitted(
        &self,
        host: &SessionHost,
        member: &VerifiedUserMembership,
    ) -> Result<bool, HostError> {
        let directory = open_private(&self.remote)?;
        let _policy = lock_current_remote(&self.remote, &directory).map_err(HostError::Storage)?;
        if active_device(&self.remote, member)?.tier != PermissionTier::Owner {
            return Ok(false);
        }
        let active = self.mount.active(host)?;
        AssignedSource::admitted(&directory, member, &active, |instance| {
            if self.discover(instance, member)?.is_none() {
                return Ok(None);
            }
            self.catalog.read_for_coordinator(instance)
        })
    }

    fn discover(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
    ) -> Result<Option<AssistantDeviceGrant>, HostError> {
        if member.tenant != instance.key.scope.tenant
            || member.user_id != instance.key.scope.user_id
        {
            return Ok(None);
        }
        Ok(self
            .grants
            .current_grant(instance, member)?
            .filter(|grant| {
                &grant.instance == instance
                    && &grant.member == member
                    && grant.capabilities.contains(&AssistantCapability::Discover)
                    && grant.expires_at > Timestamp::now()
            }))
    }

    fn project(
        &self,
        host: &SessionHost,
        member: &VerifiedUserMembership,
        snapshot: &Snapshot,
        answers: Option<bool>,
    ) -> Result<(Vec<AssignedIncident>, Vec<AssignedIncidentDetail>), HostError> {
        let directory = open_private(&self.remote)?;
        let _policy = lock_current_remote(&self.remote, &directory).map_err(HostError::Storage)?;
        if active_device(&self.remote, member)?.tier != PermissionTier::Owner {
            return Err(HostError::Revoked);
        }
        let active = self.mount.active(host)?;
        let mut rows = Vec::new();
        let mut details = answers.map(AssignedSource::details);
        let mut admitted = Vec::new();
        for instance in &active {
            let Some(grant) = self.discover(instance, member)? else {
                continue;
            };
            admitted.push((instance, grant));
        }
        let candidates: Vec<_> = admitted.iter().map(|(instance, _)| *instance).collect();
        let Some(source) = AssignedSource::open(snapshot, &directory, member, &candidates)? else {
            return Ok((rows, Vec::new()));
        };
        let mut readers = Vec::new();
        for (instance, grant) in admitted {
            if !source.covers(instance) {
                continue;
            }
            let Some(record) = self.catalog.read_for_coordinator(instance)? else {
                continue;
            };
            record.require_active()?;
            let Some(view) = self
                .presentation
                .read_presentation(instance, member, false)?
            else {
                continue;
            };
            if view.instance != *instance
                || record.config_revision != view.config_revision
                || record.definition != view.definition
            {
                return Err(HostError::Revoked);
            }
            let prior = rows.len();
            source.project(
                &directory,
                AssignedReader {
                    record: &record,
                    member,
                    epoch: instance.coordinator.epoch,
                    name: &view.display_name,
                    until: grant.expires_at.as_second(),
                },
                &mut rows,
                details.as_mut(),
            )?;
            if rows.len() != prior {
                readers.push((instance, grant, record, view.display_name));
            }
        }
        if rows.is_empty() {
            return Ok((rows, Vec::new()));
        }
        for (instance, grant, record, name) in readers {
            let current = self.discover(instance, member)?.ok_or(HostError::Revoked)?;
            if grant.revision != current.revision
                || grant.expires_at != current.expires_at
                || self.catalog.read_for_coordinator(instance)?.as_ref() != Some(&record)
                || !self
                    .presentation
                    .read_presentation(instance, member, false)?
                    .is_some_and(|view| {
                        view.instance == *instance
                            && view.display_name == name
                            && view.config_revision == record.config_revision
                    })
            {
                return Err(HostError::Revoked);
            }
        }
        source.confirm(&directory)?;
        if self.mount.active(host)? != active
            || rows
                .iter()
                .any(|row| row.expires_unix <= Timestamp::now().as_second())
        {
            return Err(HostError::Revoked);
        }
        let details = details.map_or_else(Vec::new, |details| details.into_rows());
        Ok((rows, details))
    }
}

/// Checks the disclosure once more. The result excludes a writer of the
/// assignments while it lives, so it never outlasts one immediate effect.
pub(super) type ChatCheck =
    Arc<dyn Fn() -> Result<Box<dyn Send + Sync>, HostError> + Send + Sync>;

/// What one chat turn may say about the protection of the server.
pub(super) enum ChatOutcome {
    Evidence {
        body: String,
        check: ChatCheck,
        expires_at: Timestamp,
    },
    /// The duty exists, but not for the model of this chat.
    Unreleased,
    Unconfirmed,
    NoFinding {
        /// Another assignment is not released for this model.
        partial: bool,
    },
    Withdrawn,
}

/// The assigned findings of one assistant for one turn of its chat. It only
/// reads and never keeps a lock between two calls.
pub(super) struct ChatRead {
    pub(super) catalog: Arc<PersonalUiaCatalog>,
    pub(super) record: PersonalUiaRecord,
    pub(super) processor: Arc<ProcessorRoutePolicy>,
    /// The processor route to which the composer of this turn is bound.
    pub(super) route: String,
    pub(super) owner: Option<DodOwnerHandle>,
    pub(super) admission: AssistantAdmission,
    /// Finding, record or incident ids named in the message.
    pub(super) references: Vec<String>,
}

impl ChatRead {
    /// Blocking. None unless this Owner device gave this assistant the chat
    /// duty, so that no other device learns that an assignment exists.
    pub(super) fn prepare(self) -> Option<ChatOutcome> {
        let instance = self.admission.instance().clone();
        let scope = self
            .guarded(|directory, reader, released| {
                AssignedSource::chat_scope(directory, reader, &instance, released)
            })
            .ok()??;
        if !scope.released() {
            return Some(ChatOutcome::Unreleased);
        }
        let Some(snapshot) = self.snapshot() else {
            return Some(ChatOutcome::Unconfirmed);
        };
        let text = if snapshot.findings.is_empty() {
            Ok(None)
        } else {
            self.guarded(|directory, reader, _| {
                AssignedSource::chat(
                    &snapshot,
                    directory,
                    reader,
                    &instance,
                    &scope,
                    &self.references,
                )
            })
        };
        // A withdrawal explains a failed read better than the source does.
        if self
            .current(|directory, reader, released| scope.hold(directory, reader, released))
            .is_err()
        {
            return Some(ChatOutcome::Withdrawn);
        }
        let (body, until) = match (text, scope.until()) {
            (Ok(Some(body)), Ok(until)) => (body, until),
            (Ok(None), _) => {
                return Some(ChatOutcome::NoFinding {
                    partial: scope.unreleased(),
                });
            }
            _ => return Some(ChatOutcome::Unconfirmed),
        };
        let expires_at = until.min(self.admission.expires_at());
        let check: ChatCheck = Arc::new(move || {
            self.current(|directory, reader, released| scope.hold(directory, reader, released))
        });
        Some(ChatOutcome::Evidence {
            body,
            check,
            expires_at,
        })
    }

    /// None when the source does not even show what it currently holds.
    fn snapshot(&self) -> Option<Snapshot> {
        crate::dod_session_view::snapshot(
            &self.processor.spec().home,
            SnapshotRequest {
                include_inbox: true,
                include_origin: true,
                ..SnapshotRequest::default()
            },
            DodReadOptions::default(),
            self.owner.as_ref(),
        )
        .ok()
        .filter(|snapshot| {
            snapshot.installed
                && snapshot.inbox.is_some()
                && snapshot.source == ExportSource::System
                && snapshot.findings_state == ReadState::Readable
        })
    }

    fn remote(&self) -> Result<PathBuf, HostError> {
        let home = &self.processor.spec().home;
        let profile = harw_home::active_profile_name(home);
        super::super::remote_state_dir_for_profile(home, &profile).map_err(|_| HostError::Revoked)
    }

    /// The same as [`Self::current`] under the policy guard, which is always
    /// taken before an assignment. Not for a caller with sender admission.
    fn guarded<T>(
        &self,
        effect: impl FnOnce(
            &File,
            &AssignedReader<'_>,
            &dyn Fn(&AssistantDefenseProcessor) -> bool,
        ) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let remote = self.remote()?;
        let directory = open_private(&remote)?;
        let _policy = lock_current_remote(&remote, &directory).map_err(HostError::Storage)?;
        self.current(effect)
    }

    /// Runs `effect` for the unchanged assistant, Owner device and model route
    /// of this turn. It takes no policy, sender, persona, recall or catalog
    /// lock, because the reply is stored under sender admission. The device
    /// check is therefore an additional one: the host itself checks the
    /// membership again. The last argument tells whether a processor chosen
    /// for an assignment is still exactly the model and endpoint of this chat.
    fn current<T>(
        &self,
        effect: impl FnOnce(
            &File,
            &AssignedReader<'_>,
            &dyn Fn(&AssistantDefenseProcessor) -> bool,
        ) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        let remote = self.remote()?;
        let directory = open_private(&remote)?;
        let instance = self.admission.instance();
        let member = self.admission.member();
        if active_device(&remote, member)?.tier != PermissionTier::Owner
            || !self.record.is_active()
            || self.catalog.read_for_coordinator(instance)?.as_ref() != Some(&self.record)
        {
            return Err(HostError::Revoked);
        }
        let route = self.record.model_route.as_ref().ok_or(HostError::Revoked)?;
        let config = self.processor.load()?;
        let bound = processor_route_for_config(
            &config,
            &route.provider,
            &route.model,
            self.record.config_revision,
        )
        .map_err(|_| HostError::Revoked)?;
        if bound != self.route {
            return Err(HostError::Revoked);
        }
        let home = &self.processor.spec().home;
        let profile = harw_home::active_profile_name(home);
        let released = |chosen: &AssistantDefenseProcessor| {
            AssignedSource::released(home, &profile, &self.record, &self.route, chosen)
        };
        effect(
            &directory,
            &AssignedReader {
                record: &self.record,
                member,
                epoch: instance.coordinator.epoch,
                name: instance.key.instance_id.as_str(),
                until: self.admission.expires_at().as_second(),
            },
            &released,
        )
    }
}
