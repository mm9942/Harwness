//! Review only a pending preference message locally enabled for the same
//! owner, device, grant and field. Nothing here opens a model or work session.

pub(crate) mod control;
mod proposals;
mod tickets;

use std::{
    collections::HashMap,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    time::Instant,
};

use harw_agent_dsl::persona::{EvolutionMode, LearnedField, PersonaEvolution};
use harw_fsutil::{ensure_owned_directory, open_dir_at};
use harw_protocol::{
    PortError,
    uia::{
        AssistantInstanceRef, AssistantLearnedField, AssistantLearningAction as Action,
        AssistantLearningReply as Reply, AssistantLearningRequest as Request,
        AssistantLearningResult as ResultRow, AssistantPersonaLearning,
        AssistantPersonaLearningMode,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantLearningProvider, AssistantNotebookWitness, SessionHost,
    membership::VerifiedUserMembership,
};
use harw_types::ItemId;

use super::{
    Arc, Check, ContentDigest, Context, File, HostError, Mode, NonZeroU64, Observation, Path,
    PathBuf, PersonalPersonaProjection, PersonalUiaCatalog, PersonalUiaRecord, Policy,
    PreferenceScope, PreferenceValue, SignedDuration, Slot, Snapshot, State, Timestamp, Verdict,
    digest, event, ingest, may_remember, store, validate_all,
};
use crate::{
    personal_uia_grant::require_delegate_owner,
    personal_uia_memory::installed_profile_base,
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::personal_uia::load_profile,
};
use tickets::{Deadline, Tickets};

/// The learning rule that the owner chose in the persona editor. A field that
/// can never learn without a review is dropped. The check of the persona
/// fields then refuses a list that is left empty.
pub(crate) fn learning_from_wire(
    choice: Option<AssistantPersonaLearning>,
) -> Option<PersonaEvolution> {
    choice.map(|choice| PersonaEvolution {
        mode: match choice.mode {
            AssistantPersonaLearningMode::Off => EvolutionMode::Off,
            AssistantPersonaLearningMode::Proposals => EvolutionMode::Proposals,
            AssistantPersonaLearningMode::Automatic => EvolutionMode::AllowlistedAutomatic,
        },
        automatic_fields: choice
            .automatic_fields
            .into_iter()
            .filter_map(|field| match field {
                AssistantLearnedField::CommunicationStyle => Some(LearnedField::CommunicationStyle),
                AssistantLearnedField::Interests => Some(LearnedField::Interests),
                AssistantLearnedField::SelfDescription | AssistantLearnedField::WorkingStyle => {
                    None
                }
            })
            .collect(),
    })
}

pub(crate) fn learning_to_wire(rule: &PersonaEvolution) -> AssistantPersonaLearning {
    AssistantPersonaLearning {
        mode: match rule.mode {
            EvolutionMode::Off => AssistantPersonaLearningMode::Off,
            EvolutionMode::Proposals => AssistantPersonaLearningMode::Proposals,
            EvolutionMode::AllowlistedAutomatic => AssistantPersonaLearningMode::Automatic,
        },
        automatic_fields: rule
            .automatic_fields
            .iter()
            .map(|field| match field {
                LearnedField::CommunicationStyle => AssistantLearnedField::CommunicationStyle,
                LearnedField::Interests => AssistantLearnedField::Interests,
            })
            .collect(),
    }
}

pub(super) fn approval(
    profile: &str,
    directory: (u64, u64),
    member: &VerifiedUserMembership,
    record: &PersonalUiaRecord,
    grant: NonZeroU64,
    expires_at: Timestamp,
    scope: (Slot, ContentDigest),
) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.learning.remote-review.v1",
        profile,
        directory,
        &member.tenant,
        &member.user_id,
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
        record,
        grant,
        expires_at,
        scope,
    ))
}

/// One device with its grant, as the local approval of a policy names it.
struct Device<'a> {
    profile: &'a str,
    identity: (u64, u64),
    member: &'a VerifiedUserMembership,
    record: &'a PersonalUiaRecord,
    grant: NonZeroU64,
    expires_at: Timestamp,
}

impl Device<'_> {
    /// Whether the owner approved the remote review of this policy for exactly
    /// this device. The approval names the slot and the owner binding, not the
    /// end or the budget of the policy, so a narrower policy keeps it.
    fn approved(&self, policy: Policy) -> Result<bool, HostError> {
        let Some(remote) = policy.remote else {
            return Ok(false);
        };
        let current = approval(
            self.profile,
            self.identity,
            self.member,
            self.record,
            self.grant,
            self.expires_at,
            (policy.slot, policy.binding),
        )?;
        Ok(remote == current)
    }
}

fn identity(file: &File) -> Result<(u64, u64), HostError> {
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

struct Source {
    home: PathBuf,
    remote: PathBuf,
    profile: String,
    identity: (u64, u64),
    directory: Arc<File>,
    path: PathBuf,
    instance: AssistantInstanceRef,
    catalog: Arc<PersonalUiaCatalog>,
    tickets: Tickets,
}

impl Source {
    fn current(&self, record: &PersonalUiaRecord) -> Result<(), HostError> {
        if record.instance != self.instance.key
            || !record.is_active()
            || !record.lifecycle.visible_at(self.instance.coordinator.epoch)
            || record.coordinator_node != self.instance.coordinator.node
            || record.coordinator_key != self.instance.coordinator.key_fingerprint
            || !crate::personal_uia_lifecycle::hosted_here(&self.home, record)
            || harw_home::active_profile_name(&self.home) != self.profile
            || !matches!(self.remote.join("private-writer-v1").symlink_metadata(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(HostError::Revoked);
        }
        let remote = open_private(&self.remote)?;
        if identity(&remote)? != self.identity {
            return Err(HostError::Revoked);
        }
        let key = &record.instance;
        let slot = load_profile(&remote)?.slot(key).ok_or(HostError::Revoked)?;
        let root = open_dir_at(remote.as_fd(), Path::new(STORE))?;
        ensure_owned_directory(&root)?;
        let selected = slot.open_root(&root, key)?;
        let expected = identity(&self.directory)?;
        if identity(&selected)? != expected || identity(&open_private(&self.path)?)? != expected {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

type Sources = HashMap<AssistantInstanceRef, Arc<Source>>;

struct Fleet(Sources);

pub(crate) fn install(
    host: &SessionHost,
    home: &Path,
    remote: &Path,
    pinned: &File,
    profile: &str,
    catalog: &Arc<PersonalUiaCatalog>,
    instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>, PathBuf)>,
) -> Result<(), HostError> {
    let sources = sources(home, remote, pinned, profile, catalog, instances)?;
    host.install_persistent_uia_learning(Arc::new(Fleet(sources)))
}

fn sources(
    home: &Path,
    remote: &Path,
    pinned: &File,
    profile: &str,
    catalog: &Arc<PersonalUiaCatalog>,
    instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>, PathBuf)>,
) -> Result<Sources, HostError> {
    let mut sources = HashMap::new();
    let identity = identity(pinned)?;
    for (instance, directory, path) in instances {
        let source = Source {
            home: home.to_owned(),
            remote: remote.to_owned(),
            profile: profile.to_owned(),
            identity,
            directory,
            path,
            instance: instance.clone(),
            catalog: Arc::clone(catalog),
            tickets: Tickets::default(),
        };
        if sources.insert(instance, Arc::new(source)).is_some() {
            return Err(HostError::Revoked);
        }
    }
    Ok(sources)
}

struct Witness {
    source: Arc<Source>,
    record: PersonalUiaRecord,
    member: VerifiedUserMembership,
    snapshot: Snapshot,
    generation: u64,
    deadline: Deadline,
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.source
            .current(&self.record)
            .map_err(|_| PortError::Revoked)?;
        require_delegate_owner(&self.source.remote, &self.member)
            .map_err(|_| PortError::Revoked)?;
        store::with_current_snapshot(&self.source.directory, &self.record, &self.snapshot, || {
            let (_, state) = store::peek_learning(&self.source.directory, &self.record)?;
            if self.generation != state.generation || !self.deadline.active() {
                return Err(HostError::Revoked);
            }
            Ok(transmit())
        })
        .map_err(|_| PortError::Revoked)?
    }
}

struct Review<'a> {
    source: &'a Source,
    admission: &'a AssistantAdmission,
    record: &'a PersonalUiaRecord,
    snapshot: Snapshot,
    state: State,
    base: PersonalPersonaProjection,
}

impl AssistantLearningProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<(Reply, Box<dyn AssistantNotebookWitness>), HostError> {
        let source = self
            .0
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        source.current(record)?;
        require_delegate_owner(&source.remote, admission.member())?;
        let (snapshot, state) = store::peek_learning(&source.directory, record)?;
        if !attached()
            || state.paused
            || !may_remember(&source.directory, &record.canonical_session)
        {
            return Err(HostError::Revoked);
        }
        let (base, _) = installed_profile_base(&source.home, &source.profile, record)?;
        let base = base.governed_by(&snapshot.fields);
        let review = Review {
            source,
            admission,
            record,
            snapshot,
            state,
            base,
        };
        let (result, snapshot, generation, deadline) = match &request.action {
            Action::List => review.list()?,
            Action::Approve { review: token } => review.decide(token, false, attached)?,
            Action::Reject { review: token } => review.decide(token, true, attached)?,
        };
        if !attached() || !deadline.active() {
            return Err(HostError::Revoked);
        }
        let reply = Reply {
            instance: admission.instance().clone(),
            definition: record.definition.clone(),
            config_revision: record.config_revision,
            grant_revision: admission.grant_revision(),
            persona_revision: snapshot.revision,
            checked_at: Timestamp::now(),
            expires_at: deadline.wall,
            result,
        };
        let witness = Witness {
            source: Arc::clone(source),
            record: record.clone(),
            member: admission.member().clone(),
            snapshot,
            generation,
            deadline,
        };
        Ok((reply, Box::new(witness)))
    }
}
