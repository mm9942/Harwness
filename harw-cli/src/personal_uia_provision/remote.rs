//! Creation, update and retirement of personal assistants from an owner
//! device. The separate local right of [`super::access`] is required for every
//! action.
//!
//! A visit runs inside a delivery that holds the device policy, the
//! membership, the owner epoch and the catalog shared. A change needs these
//! exclusively and asks the AuthHub, so it can never run there. A visit only
//! checks and stores it. A worker thread carries it out afterwards, and the
//! device asks for the stored outcome.
//!
//! Deliberate limits: a creation sets no model route, because the owner
//! approves models locally. It gives no device a grant and approves no
//! persona. An update moves an assistant to the installed content of its own
//! definition, never to another one. It keeps the conversation, the persona
//! journal and the lifecycle, and it ends every approval that names the earlier
//! definition. The running gateway refuses the assistant afterwards until its
//! next start. Pausing and renaming have their own places and rights.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::File,
    num::NonZeroU64,
    os::fd::AsFd as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use harw_agent_dsl::roles::AgentRoleId;
use harw_fsutil::open_dir_at;
use harw_protocol::{
    PortError,
    channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
    uia::{
        ASSISTANT_DEFINITIONS_PAGE, ASSISTANT_RETIREMENT_WORK, AssistantCapability,
        AssistantDefinitionChoice, AssistantInstalledDefinition, AssistantInstanceId,
        AssistantInstanceKey, AssistantInstanceRef, AssistantOpenWorkDecision,
        AssistantOpenWorkRow, AssistantOpenWorkState, AssistantProvisioningAction as Action,
        AssistantProvisioningChange as Change, AssistantProvisioningPreview as Preview,
        AssistantProvisioningRefusal as Refusal, AssistantProvisioningReply as Reply,
        AssistantProvisioningRequest as Request, AssistantProvisioningResult as Outcome,
        AssistantProvisioningStorage, AssistantProvisioningSubject, AssistantProvisioningTarget,
        AssistantRetirementArea as Area, AssistantRetirementCount,
        AssistantRetirementInventory as Inventory, DefinitionRef, is_safe_display_name,
    },
};
use harw_registry_defaults::ConfigAgents;
use harw_session_host::{
    AssistantAdmission, AssistantNotebookWitness, AssistantProvisioningProvider, HostError,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaRecord, PersonalUiaState},
};
use harw_types::{ContentDigest, DeviceId};
use jiff::{SignedDuration, Timestamp};
use serde_json::json;

use super::{
    Ids, STORE, SetupProvision,
    access::{self, Share},
    files::{self, digest},
    installed_definition, load_profile,
    migration::{self, Known},
    open_private,
    operations::{self, Basis, Ledger, Operation, State},
    read_records, require_private_directory, setup_instance_id, unrecorded,
};
use crate::{
    admin::{audit, membership::Registry},
    personal_uia_cycle::require_local_writer,
    personal_uia_grant::{Target, require_delegate_owner},
    personal_uia_lifecycle::{
        hosted_here,
        retirement::{
            self, OpenWork, OpenWorkState, RetirementChoices, RetirementInventory, apply_retirement,
        },
    },
    personal_uia_memory::definition_disclosures,
    personal_uia_persona::{self, Edit},
    personal_uia_workbench::setup::{Source, identity},
    session_serve_remote::personal_uia::StoreSlot,
};

/// Longest life of an answer and of a review.
const REVIEW_SECS: i64 = 90;
/// Signed into every review. Never change it.
const REVIEW: &str = "harw.personal-uia.provisioning-review/v1";
/// Same limits as the protocol.
const MAX_DEFINITIONS: usize = 128;
const MAX_DESCRIPTION_CHARS: usize = 240;
/// Room for the envelope of a reply around its result.
const ENVELOPE_BYTES: usize = 4 * 1024;
/// How long the worker tries before it leaves a change unfinished.
const EFFORT: Duration = Duration::from_secs(30);
const PAUSE: Duration = Duration::from_secs(1);
const SETTLE_TRIES: u32 = 50;
const SETTLE_PAUSE: Duration = Duration::from_millis(200);
/// Approvals beside the device grants that end with the definition: the
/// binding of each one contains the catalog record or its definition. Chat
/// grants, device management, work control, approval answers and the persona
/// editor bind neither and stay.
const BOUND_TO_DEFINITION: [&str; 5] = [
    "outreach_policy",
    "outreach_sharing",
    "notice_sharing",
    "defense_sharing",
    "group_release",
];

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

/// It starts nothing. An unfinished change needs an explicit request. The
/// installed definitions are remembered here, because a later update can only
/// show differences to a content that was seen before.
pub(crate) fn provider(
    profile: PathBuf,
    sources: HashMap<AssistantInstanceRef, Source>,
) -> Arc<dyn AssistantProvisioningProvider> {
    // All assistants of one mount share the same profile directory.
    if let Some(source) = sources.values().next()
        && remember(source, &profile).is_err()
    {
        tracing::warn!("the installed assistant definitions could not be remembered");
    }
    Arc::new(Fleet {
        profile,
        sources,
        worker: Arc::default(),
    })
}

fn remember(source: &Source, profile: &Path) -> Result<(), HostError> {
    migration::remember(&current_remote(source)?, &installed(&source.home, profile)?)
}

fn current_remote(source: &Source) -> Result<File, HostError> {
    source.current()?;
    let remote = open_private(&source.remote)?;
    if identity(&remote)? != source.identity {
        return Err(HostError::Revoked);
    }
    Ok(remote)
}

/// The definitions as they are installed now, without the AuthHub.
fn installed(home: &Path, profile: &Path) -> Result<ConfigAgents, HostError> {
    let config = harw_config::discover_config(&[home.to_owned(), profile.to_owned()])
        .map_err(|_| files::unreadable())?;
    ConfigAgents::from_config(&config).map_err(|_| files::unreadable())
}

struct Fleet {
    profile: PathBuf,
    sources: HashMap<AssistantInstanceRef, Source>,
    worker: Arc<Worker>,
}

impl AssistantProvisioningProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let source = self
            .sources
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        let owner = digest(&(
            "harw.personal-uia.provisioning-owner/v1",
            &source.instance.key.scope,
        ))?;
        let visit = Visit {
            site: Site {
                source: source.clone(),
                profile: self.profile.clone(),
                member: admission.member().clone(),
            },
            worker: Arc::clone(&self.worker),
            owner,
            record: record.clone(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
        };
        visit.execute(request, attached)
    }
}

/// One change of one device.
#[derive(Clone, Eq, PartialEq)]
struct Key {
    device: DeviceId,
    owner: ContentDigest,
    request_id: String,
}

/// At most one change runs in this process.
#[derive(Default)]
struct Worker(Mutex<Option<Key>>);

impl Worker {
    fn place(&self) -> MutexGuard<'_, Option<Key>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn runs(&self, key: &Key) -> bool {
        self.place().as_ref() == Some(key)
    }

    fn reserve(self: &Arc<Self>, key: Key) -> Result<Place, HostError> {
        let mut place = self.place();
        if place.is_some() {
            return Err(HostError::Busy(
                "Eine andere Änderung an persönlichen UIAs läuft noch.".into(),
            ));
        }
        *place = Some(key);
        Ok(Place(Arc::clone(self)))
    }
}

/// The only place of the worker. It becomes free also after a panic.
struct Place(Arc<Worker>);

impl Drop for Place {
    fn drop(&mut self) {
        *self.0.place() = None;
    }
}

/// The pinned profile directory with the device that acts on it.
#[derive(Clone)]
struct Site {
    source: Source,
    profile: PathBuf,
    member: VerifiedUserMembership,
}

impl Site {
    fn remote(&self) -> Result<File, HostError> {
        current_remote(&self.source)
    }

    fn admitted(
        &self,
        remote: &File,
        expected: Option<NonZeroU64>,
    ) -> Result<(Share, File), HostError> {
        access::admitted(
            &self.source.profile,
            &self.source.remote,
            remote,
            &self.member,
            expected,
        )
    }

    fn installed(&self) -> Result<ConfigAgents, HostError> {
        installed(&self.source.home, &self.profile)
    }

    fn key(&self, instance_id: AssistantInstanceId) -> AssistantInstanceKey {
        AssistantInstanceKey {
            scope: self.source.instance.key.scope.clone(),
            instance_id,
        }
    }
}

/// A change that can be confirmed, with everything the review binds.
struct Ready {
    preview: Preview,
    basis: Basis,
    evidence: ContentDigest,
}

enum Checked {
    Ready(Box<Ready>),
    Answer(Outcome),
}

fn refused(reason: Refusal) -> Checked {
    Checked::Answer(Outcome::Refused { reason })
}

struct Visit {
    site: Site,
    worker: Arc<Worker>,
    owner: ContentDigest,
    record: PersonalUiaRecord,
    revision: NonZeroU64,
    expires_at: Timestamp,
}

impl Visit {
    fn current(&self) -> Result<(), HostError> {
        let source = &self.site.source;
        let instance = &source.instance;
        if !self.record.is_active()
            || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
            || self.record.instance != instance.key
            || self.record.coordinator_node != instance.coordinator.node
            || self.record.coordinator_key != instance.coordinator.key_fingerprint
            || !hosted_here(&source.home, &self.record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        source.current()?;
        require_delegate_owner(&source.remote, &self.site.member)
    }

    fn execute(
        self,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        if !attached()
            || request.instance != self.site.source.instance
            || request.grant_revision != self.revision
            || request.definition != self.record.definition
            || request.config_revision != self.record.config_revision
        {
            return Err(HostError::Revoked);
        }
        self.current()?;
        let remote = self.site.remote()?;
        let (share, right) = self.site.admitted(&remote, request.provisioning_revision)?;
        let started = Instant::now();
        let now = Timestamp::now();
        let until = now
            .checked_add(SignedDuration::from_secs(REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        let live = || attached() && self.current().is_ok() && fresh(started, now, until);
        let result = match &request.action {
            Action::Inspect { offset } => self.view(&remote, usize::from(*offset))?,
            Action::Inventory { subject } => self.inventory(&remote, subject)?,
            Action::Preview { change } => match self.check(&remote, &share, change)? {
                Checked::Answer(outcome) => outcome,
                Checked::Ready(ready) => Outcome::Review {
                    review: review(&share, request, change, until, &ready)?
                        .to_hex()
                        .to_string(),
                    review_until: until,
                    preview: Box::new(ready.preview),
                },
            },
            Action::Apply {
                change,
                review,
                review_until,
                request_id,
            } => {
                let reviewed = (review.as_str(), *review_until);
                let outcome = self.apply(
                    &remote, &share, request, change, reviewed, request_id, &live,
                );
                self.audit(kind(change), &outcome);
                outcome?
            }
            Action::Status { request_id } => self.status(&remote, request_id)?,
            Action::Resume { request_id } => {
                let outcome = self.resume(&remote, share.revision, request_id, &live);
                self.audit("resume", &outcome);
                outcome?
            }
        };
        if !live() {
            return Err(HostError::Revoked);
        }
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            provisioning_revision: share.revision,
            checked_at: now,
            expires_at: until,
            writable: true,
            result,
        };
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        drop(right);
        let witness = Witness {
            right: share.revision,
            visit: self,
            started,
            checked: now,
            until,
        };
        Ok((reply, Box::new(witness)))
    }

    /// One entry for each attempt, without a device, user, name or instance.
    fn audit(&self, kind: &str, outcome: &Result<Outcome, HostError>) {
        let outcome = match outcome {
            Ok(Outcome::InProgress { interrupted: false }) => "accepted",
            Ok(Outcome::InProgress { interrupted: true }) => "interrupted",
            Ok(Outcome::Applied { .. }) => "repeated",
            Ok(Outcome::Refused { .. }) => "refused",
            Ok(Outcome::Conflict {}) => "conflict",
            Ok(_) => "unknown",
            Err(_) => "failed",
        };
        record(&self.site.source.home, kind, outcome);
    }

    fn view(&self, remote: &File, offset: usize) -> Result<Outcome, HostError> {
        let installed = self.site.installed()?;
        let records = self.changeable(remote)?;
        // Every page has to find the same order.
        let all = definitions(
            &installed,
            &records
                .iter()
                .map(|record| record.definition.id.as_str())
                .collect(),
        );
        let mut assistants = Vec::new();
        let mut last_request = None;
        if offset == 0 {
            assistants = self.assistants(remote, records, &installed);
            last_request = operations::latest(remote, &self.site.member.device, self.owner)?;
        }
        bounded(&all, offset, assistants, last_request)
    }

    /// The assistants of this owner with the speaking one. A retired or handed
    /// over one can no longer change here.
    fn changeable(&self, remote: &File) -> Result<Vec<PersonalUiaRecord>, HostError> {
        let scope = &self.site.source.instance.key.scope;
        Ok(read_records(remote, &self.site.member)?
            .into_iter()
            .filter(|record| {
                record.instance.scope == *scope
                    && matches!(
                        record.lifecycle.state,
                        PersonalUiaState::Active | PersonalUiaState::Paused
                    )
            })
            .collect())
    }

    /// The other assistants of this owner.
    fn assistants(
        &self,
        remote: &File,
        records: Vec<PersonalUiaRecord>,
        installed: &ConfigAgents,
    ) -> Vec<AssistantProvisioningTarget> {
        let speaking = &self.site.source.instance;
        records
            .into_iter()
            .filter(|record| record.instance != speaking.key)
            .map(|record| AssistantProvisioningTarget {
                name: shown_name(remote, &record, installed),
                paused: matches!(record.lifecycle.state, PersonalUiaState::Paused),
                subject: AssistantProvisioningSubject {
                    instance: AssistantInstanceRef {
                        key: record.instance,
                        coordinator: speaking.coordinator.clone(),
                    },
                    definition: record.definition,
                    config_revision: record.config_revision,
                },
            })
            .collect()
    }

    /// The catalog record, but only in exactly the state the device has read.
    fn exact_record(
        &self,
        remote: &File,
        subject: &AssistantProvisioningSubject,
    ) -> Result<Option<PersonalUiaRecord>, HostError> {
        Ok(read_records(remote, &self.site.member)?
            .into_iter()
            .find(|record| {
                record.instance == subject.instance.key
                    && record.definition == subject.definition
                    && record.config_revision == subject.config_revision
            }))
    }

    /// The mounted coordinator already proved its key, so this needs no
    /// AuthHub under the guards of the visit.
    fn mounted(
        &self,
        subject: &AssistantProvisioningSubject,
        record: &PersonalUiaRecord,
    ) -> Result<Target, HostError> {
        let source = &self.site.source;
        let target =
            Target::open_mounted(&source.home, &self.site.member.device, &subject.instance)
                .map_err(HostError::Storage)?;
        if target.record() != record || target.member() != &self.site.member {
            return Err(HostError::Revoked);
        }
        Ok(target)
    }

    fn read_inventory(
        &self,
        subject: &AssistantProvisioningSubject,
        record: &PersonalUiaRecord,
    ) -> Result<RetirementInventory, HostError> {
        Ok(retirement::read_inventory(&self.mounted(subject, record)?))
    }

    fn inventory(
        &self,
        remote: &File,
        subject: &AssistantProvisioningSubject,
    ) -> Result<Outcome, HostError> {
        let Some(record) = self.exact_record(remote, subject)? else {
            return Ok(Outcome::Conflict {});
        };
        Ok(Outcome::Inventory {
            inventory: project(&self.read_inventory(subject, &record)?),
        })
    }

    /// Read only. The same check runs for the preview and again before the
    /// change is stored.
    fn check(&self, remote: &File, share: &Share, change: &Change) -> Result<Checked, HostError> {
        if !covers(share, change) {
            return Ok(Checked::Answer(Outcome::Protected {}));
        }
        match change {
            Change::Create {
                definition,
                name,
                model,
                ..
            } => {
                if model.is_some() {
                    return Ok(refused(Refusal::ModelNotOffered));
                }
                self.check_create(remote, definition, name)
            }
            Change::Retire { subject, open_work } => self.check_retire(remote, subject, open_work),
            Change::Migrate { subject, target } => self.check_migrate(remote, subject, target),
        }
    }

    fn check_create(
        &self,
        remote: &File,
        definition: &AssistantDefinitionChoice,
        name: &str,
    ) -> Result<Checked, HostError> {
        let Some((exact, shown)) = installed_definition(&self.site.installed()?, &definition.id)
            .ok()
            .filter(|(exact, _)| exact.digest == definition.digest)
        else {
            return Ok(refused(Refusal::DefinitionNotInstalled));
        };
        if name != shown && !name_allowed(name) {
            return Ok(refused(Refusal::NameNotAllowed));
        }
        let profile = load_profile(remote)?;
        let next = Ids::new().map_err(HostError::Storage)?.instance;
        let slot = match profile.slot_for_provisioning(&self.site.key(next)) {
            Ok(slot) => slot,
            Err(HostError::Busy(_)) => return Ok(refused(Refusal::TooManyInstances)),
            Err(error) => return Err(error),
        };
        let mut roster: Vec<_> = profile
            .entries()
            .map(|(key, _)| key.instance_id.as_str())
            .collect();
        roster.sort_unstable();
        let storage = match slot {
            StoreSlot::Legacy => AssistantProvisioningStorage::Primary,
            StoreSlot::Independent => AssistantProvisioningStorage::Independent,
        };
        Ok(Checked::Ready(Box::new(Ready {
            evidence: digest(&(identity(remote)?, storage, roster))?,
            basis: Basis::Create {
                profile: self.site.source.profile.clone(),
                definition: exact,
                name: shown,
            },
            preview: Preview::Create {
                definition: definition.clone(),
                name: name.to_owned(),
                model: None,
                storage,
                rights: Vec::new(),
            },
        })))
    }

    fn check_retire(
        &self,
        remote: &File,
        subject: &AssistantProvisioningSubject,
        open_work: &[AssistantOpenWorkDecision],
    ) -> Result<Checked, HostError> {
        let Some(record) = self.exact_record(remote, subject)? else {
            return Ok(Checked::Answer(Outcome::Conflict {}));
        };
        if subject.instance == self.site.source.instance
            || !matches!(record.lifecycle.state, PersonalUiaState::Paused)
        {
            return Ok(refused(Refusal::NotPaused));
        }
        let stored = self.read_inventory(subject, &record)?;
        let shown = project(&stored);
        if !shown.complete() || !stored.unreadable().is_empty() {
            return Ok(refused(Refusal::InventoryIncomplete));
        }
        if !decides(&shown, open_work) {
            return Ok(Checked::Answer(Outcome::Conflict {}));
        }
        Ok(Checked::Ready(Box::new(Ready {
            evidence: digest(&identity(remote)?)?,
            basis: Basis::Retire {
                profile: self.site.source.profile.clone(),
                record: digest(&record)?,
                inventory: stored.digest()?,
            },
            preview: Preview::Retire { inventory: shown },
        })))
    }

    /// An active or paused assistant can move, also the speaking one itself.
    fn check_migrate(
        &self,
        remote: &File,
        subject: &AssistantProvisioningSubject,
        target: &AssistantDefinitionChoice,
    ) -> Result<Checked, HostError> {
        let Some(record) = self
            .exact_record(remote, subject)?
            .filter(|record| hosted_here(&self.site.source.home, record))
        else {
            return Ok(Checked::Answer(Outcome::Conflict {}));
        };
        let Some((known, to)) = self.successor(&record, target)? else {
            return Ok(refused(Refusal::DefinitionNotInstalled));
        };
        // An approval that cannot be read is never reported as none.
        let Some(ended) = self
            .mounted(subject, &record)
            .and_then(|target| ending(&target))
            .ok()
            .flatten()
        else {
            return Ok(refused(Refusal::InventoryIncomplete));
        };
        let preview = migration::preview(
            (&record.definition, &to),
            (
                migration::known(remote, record.definition.digest).as_ref(),
                &known,
            ),
            ended,
            MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - ENVELOPE_BYTES,
        )?;
        Ok(Checked::Ready(Box::new(Ready {
            evidence: digest(&(identity(remote)?, &preview))?,
            basis: Basis::Migrate {
                profile: self.site.source.profile.clone(),
                record: digest(&record)?,
                definition: to,
            },
            preview,
        })))
    }

    /// The facts of the exact installed content and its reference on the next
    /// revision. None if this content is not installed.
    fn successor(
        &self,
        record: &PersonalUiaRecord,
        target: &AssistantDefinitionChoice,
    ) -> Result<Option<(Known, DefinitionRef)>, HostError> {
        let installed = self.site.installed()?;
        if !offers(&installed, &target.id, target.digest) {
            return Ok(None);
        }
        let Some(known) = Known::of(&installed, &target.id) else {
            return Ok(None);
        };
        let revision = record
            .definition
            .revision
            .checked_add(1)
            .ok_or(HostError::Revoked)?;
        Ok(Some((
            known,
            DefinitionRef {
                id: target.id.clone(),
                revision,
                digest: target.digest,
            },
        )))
    }

    fn work(&self, request_id: &str) -> Key {
        Key {
            device: self.site.member.device.clone(),
            owner: self.owner,
            request_id: request_id.to_owned(),
        }
    }

    fn stored(&self, remote: &File, request_id: &str) -> Result<Option<Operation>, HostError> {
        operations::stored(remote, &self.site.member.device, self.owner, request_id)
    }

    /// Store one confirmed change, then start it. Nothing has happened when
    /// this returns, except that the change is accepted.
    #[allow(clippy::too_many_arguments)]
    fn apply(
        &self,
        remote: &File,
        share: &Share,
        request: &Request,
        change: &Change,
        (given, review_until): (&str, Timestamp),
        request_id: &str,
        live: &dyn Fn() -> bool,
    ) -> Result<Outcome, HostError> {
        let key = self.work(request_id);
        // Asked before the read, so that a change which ends in between is
        // never reported as interrupted.
        let running = self.worker.runs(&key);
        if let Some(row) = self.stored(remote, request_id)? {
            return self.repeated(&row, change, running);
        }
        if Timestamp::now() >= review_until {
            return Ok(Outcome::Conflict {});
        }
        let ready = match self.check(remote, share, change)? {
            Checked::Answer(outcome) => return Ok(outcome),
            Checked::Ready(ready) => ready,
        };
        let exact = review(share, request, change, review_until, &ready)?;
        // The comparison of two hashes takes constant time.
        if !blake3::Hash::from_hex(given).is_ok_and(|given| given == exact) {
            return Ok(Outcome::Conflict {});
        }
        let operation = Operation::accepted(
            (&self.site.member.device, self.owner),
            request_id,
            change,
            ContentDigest::of(given.as_bytes()),
            ready.basis,
        )?;
        let place = self.worker.reserve(key)?;
        let ledger = Ledger::open(remote)?;
        if let Some(row) = ledger.find(&self.site.member.device, self.owner, request_id) {
            return self.repeated(row, change, false);
        }
        if ledger.conflicts(&operation) {
            return Ok(Outcome::Conflict {});
        }
        if !live() {
            return Err(HostError::Revoked);
        }
        ledger.accept(operation.clone(), live)?;
        Ok(Outcome::InProgress {
            interrupted: !self.start(place, share.revision, operation),
        })
    }

    /// A request ID names one exact change forever.
    fn repeated(
        &self,
        row: &Operation,
        change: &Change,
        running: bool,
    ) -> Result<Outcome, HostError> {
        if row.change != *change {
            return Ok(Outcome::Conflict {});
        }
        self.outcome(row, running)
    }

    /// Never writes and never starts anything.
    fn status(&self, remote: &File, request_id: &str) -> Result<Outcome, HostError> {
        let running = self.worker.runs(&self.work(request_id));
        self.stored(remote, request_id)?
            .map_or(Ok(Outcome::Unknown {}), |row| self.outcome(&row, running))
    }

    fn resume(
        &self,
        remote: &File,
        right: NonZeroU64,
        request_id: &str,
        live: &dyn Fn() -> bool,
    ) -> Result<Outcome, HostError> {
        let key = self.work(request_id);
        if self.worker.runs(&key) {
            return self.status(remote, request_id);
        }
        let waiting = |row: &Operation| matches!(row.state, State::Accepted { .. });
        if !self
            .stored(remote, request_id)?
            .as_ref()
            .is_some_and(waiting)
        {
            return self.status(remote, request_id);
        }
        let place = self.worker.reserve(key)?;
        // Another run can have finished before the place was taken.
        let Some(row) = self.stored(remote, request_id)? else {
            return Ok(Outcome::Unknown {});
        };
        if !waiting(&row) {
            return self.outcome(&row, false);
        }
        if !live() {
            return Err(HostError::Revoked);
        }
        Ok(Outcome::InProgress {
            interrupted: !self.start(place, right, row),
        })
    }

    fn outcome(&self, row: &Operation, running: bool) -> Result<Outcome, HostError> {
        Ok(match &row.state {
            State::Accepted { .. } => Outcome::InProgress {
                interrupted: !running,
            },
            State::Applied {
                instance,
                definition,
                config_revision,
                receipt,
            } => Outcome::Applied {
                instance: Box::new(AssistantInstanceRef {
                    key: self.site.key(
                        AssistantInstanceId::parse(instance).map_err(|_| files::unreadable())?,
                    ),
                    coordinator: self.site.source.instance.coordinator.clone(),
                }),
                definition: definition.clone(),
                config_revision: *config_revision,
                receipt: *receipt,
                replayed: true,
            },
            State::Refused { reason } => Outcome::Refused { reason: *reason },
            State::Changed => Outcome::Conflict {},
        })
    }

    /// False leaves the stored change unfinished until it is resumed.
    fn start(&self, place: Place, right: NonZeroU64, operation: Operation) -> bool {
        let job = Job {
            site: self.site.clone(),
            right,
            operation,
            _place: place,
        };
        std::thread::Builder::new()
            .name("harw-uia-provision".into())
            .spawn(move || job.run())
            .is_ok()
    }
}

fn kind(change: &Change) -> &'static str {
    match change {
        Change::Create { .. } => "create",
        Change::Retire { .. } => "retire",
        Change::Migrate { .. } => "migrate",
    }
}

fn record(home: &Path, kind: &str, outcome: &str) {
    audit::record(
        home,
        "assistant_provisioning",
        "remote",
        json!({"kind": kind, "outcome": outcome}),
    );
}

fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
    let now = Timestamp::now();
    checked <= now
        && now < until
        && SignedDuration::try_from(started.elapsed())
            .is_ok_and(|age| age < until.duration_since(checked))
}

/// The key never leaves this host, so only this host can write a review.
fn review(
    share: &Share,
    request: &Request,
    change: &Change,
    until: Timestamp,
    ready: &Ready,
) -> Result<blake3::Hash, HostError> {
    let bytes = serde_json::to_vec(&(
        REVIEW,
        &request.instance,
        &request.definition,
        request.config_revision,
        request.grant_revision,
        share.binding,
        share.revision,
        change,
        until,
        &ready.basis,
        ready.evidence,
    ))
    .map_err(|_| HostError::Revoked)?;
    Ok(blake3::keyed_hash(&share.key, &bytes))
}

/// A right from before updates existed does not include them.
fn covers(share: &Share, change: &Change) -> bool {
    share.updates || !matches!(change, Change::Migrate { .. })
}

/// Whether exactly this content of the definition is installed.
fn offers(installed: &ConfigAgents, id: &str, digest: ContentDigest) -> bool {
    installed_definition(installed, id).is_ok_and(|(exact, _)| exact.digest == digest)
}

/// Memory approvals and other approvals that end with the definition. None if
/// one of the sources cannot be read, which is not the same as zero.
fn ending(target: &Target) -> Result<Option<(u16, u16)>, HostError> {
    let record = target.record();
    let directory = open_private(&target.instance_dir())?;
    let now = Timestamp::now();
    let devices = target
        .device_grants()?
        .iter()
        .filter(|(_, grant)| {
            !grant.revoked
                && grant.expires_at > now
                && grant.capabilities.iter().any(|right| {
                    matches!(
                        right,
                        AssistantCapability::Configure | AssistantCapability::ManageLifecycle
                    )
                })
        })
        .count();
    let Some(held) = bound_holdings(&retirement::read_inventory(target)) else {
        return Ok(None);
    };
    let learning = personal_uia_persona::learning_policies(&directory, record)?;
    let memories = definition_disclosures(&directory, record)?;
    Ok(u16::try_from(memories)
        .ok()
        .zip(u16::try_from(devices + held + learning).ok()))
}

/// Only the areas with counted rows matter here. For an active assistant other
/// areas can never be read completely.
fn bound_holdings(inventory: &RetirementInventory) -> Option<usize> {
    [&inventory.outreach, &inventory.defense, &inventory.groups]
        .into_iter()
        .map(|area| {
            area.known().map(|rows| {
                rows.iter()
                    .filter(|row| BOUND_TO_DEFINITION.contains(&row.kind))
                    .count()
            })
        })
        .sum()
}

/// The name that the owner gave, otherwise the one of the installed
/// definition. None means unknown, for example for an unreadable persona.
fn shown_name(
    remote: &File,
    record: &PersonalUiaRecord,
    installed: &ConfigAgents,
) -> Option<String> {
    let own = persona_name(remote, record).ok()?;
    own.or_else(|| {
        installed_definition(installed, &record.definition.id)
            .ok()
            .map(|(_, name)| name)
    })
    .filter(|name| is_safe_display_name(name))
}

fn persona_name(remote: &File, record: &PersonalUiaRecord) -> Result<Option<String>, HostError> {
    let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
    require_private_directory(&state)?;
    let directory = load_profile(remote)?
        .slot(&record.instance)
        .ok_or(HostError::NotFound)?
        .open_root(&state, &record.instance)?;
    let snapshot = personal_uia_persona::peek(&directory, record)?;
    Ok(snapshot.fields.name().map(str::to_owned))
}

/// The persona editor applies the same rules again when the name is stored.
fn name_allowed(name: &str) -> bool {
    is_safe_display_name(name)
        && harw_memory::facts::redact(name) == name
        && !harw_memory::learning_gate::looks_like_instruction(name)
}

/// Used definitions first, then by the ID.
fn ordered<'a>(ids: impl Iterator<Item = &'a str>, used: &BTreeSet<&str>) -> Vec<&'a str> {
    let mut ids: Vec<_> = ids.collect();
    ids.sort_unstable_by_key(|id| (!used.contains(id), *id));
    ids
}

/// Every installed definition of a personal assistant. A used one comes first,
/// so that its update is on the first page. One without a valid name is left
/// out, because a creation would refuse it.
fn definitions(
    installed: &ConfigAgents,
    used: &BTreeSet<&str>,
) -> Vec<AssistantInstalledDefinition> {
    let ids = installed
        .executable_agents
        .iter()
        .filter(|(_, agent)| agent.role() == AgentRoleId::UserInterface)
        .map(|(id, _)| id.as_str());
    ordered(ids, used)
        .into_iter()
        .filter_map(|id| {
            let (definition, name) = installed_definition(installed, id).ok()?;
            Some(AssistantInstalledDefinition {
                definition: AssistantDefinitionChoice {
                    id: definition.id,
                    digest: definition.digest,
                },
                name,
                description: installed
                    .agent_irs
                    .get(id)
                    .and_then(|agent| agent.description.as_deref())
                    .and_then(description),
            })
        })
        .take(MAX_DEFINITIONS)
        .collect()
}

/// One line without hidden or direction characters, or nothing.
fn description(text: &str) -> Option<String> {
    let text = text.trim();
    let safe = |ch: char| {
        !ch.is_control()
            && !matches!(
                ch,
                '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                    | '\u{2066}'..='\u{206f}'
            )
    };
    (!text.is_empty() && text.chars().count() <= MAX_DESCRIPTION_CHARS && text.chars().all(safe))
        .then(|| text.to_owned())
}

/// One page that fits into a reply. Further definitions move to the next
/// page. An active assistant leaves the list first, because it cannot retire.
fn bounded(
    all: &[AssistantInstalledDefinition],
    offset: usize,
    mut assistants: Vec<AssistantProvisioningTarget>,
    last_request: Option<String>,
) -> Result<Outcome, HostError> {
    let rest = all.get(offset..).unwrap_or_default();
    let mut rows = rest.len().min(ASSISTANT_DEFINITIONS_PAGE);
    loop {
        let end = offset + rows;
        let next_offset = (rows > 0 && end < all.len())
            .then(|| u16::try_from(end))
            .transpose()
            .map_err(|_| files::unreadable())?;
        let view = Outcome::View {
            definitions: rest[..rows].to_vec(),
            models: Vec::new(),
            next_offset,
            assistants: assistants.clone(),
            last_request: last_request.clone(),
        };
        let bytes = serde_json::to_vec(&view).map_err(|_| files::unreadable())?;
        if bytes.len() <= MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - ENVELOPE_BYTES {
            return Ok(view);
        }
        if rows > 1 {
            rows -= 1;
        } else if let Some(active) = assistants.iter().rposition(|row| !row.paused) {
            assistants.remove(active);
        } else {
            return Err(files::unreadable());
        }
    }
}

fn count(rows: usize) -> u32 {
    u32::try_from(rows).unwrap_or(u32::MAX)
}

/// Counts and open work without contents. Unknown never becomes zero. Work
/// that cannot be listed keeps the real total and so blocks a retirement.
fn project(inventory: &RetirementInventory) -> Inventory {
    let jobs = inventory.jobs.known();
    Inventory {
        open_work: jobs
            .unwrap_or_default()
            .iter()
            .map(|item| AssistantOpenWorkRow {
                work: item.work.clone(),
                state: match item.state {
                    OpenWorkState::Queued => AssistantOpenWorkState::Queued,
                    OpenWorkState::Running => AssistantOpenWorkState::Running,
                    OpenWorkState::Waiting => AssistantOpenWorkState::Waiting,
                    OpenWorkState::Uncertain => AssistantOpenWorkState::Uncertain,
                },
                keep_only: !item.settleable,
            })
            .filter(AssistantOpenWorkRow::representable)
            .take(ASSISTANT_RETIREMENT_WORK)
            .collect(),
        open_work_total: jobs.map(|items| count(items.len())),
        counts: [
            (Area::DeviceGrants, &inventory.device_grants),
            (Area::PeerGrants, &inventory.peer_grants),
            (Area::Groups, &inventory.groups),
            (Area::Triggers, &inventory.triggers),
            (Area::Outreach, &inventory.outreach),
            (Area::Defense, &inventory.defense),
            (Area::Shared, &inventory.shared),
            (Area::Exports, &inventory.exports),
            (Area::Recovery, &inventory.recovery),
        ]
        .into_iter()
        .map(|(area, source)| AssistantRetirementCount {
            area,
            count: source.known().map(|rows| count(rows.len())),
        })
        .collect(),
    }
}

/// Exactly one decision for each open work. The request has no double entry.
fn decides(inventory: &Inventory, open_work: &[AssistantOpenWorkDecision]) -> bool {
    inventory.open_work.len() == open_work.len()
        && inventory.open_work.iter().all(|row| {
            open_work
                .iter()
                .any(|decision| decision.work == row.work && (decision.keep || !row.keep_only))
        })
}

struct Witness {
    visit: Visit,
    right: NonZeroU64,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        let revoked = |_: HostError| PortError::Revoked;
        self.visit.current().map_err(revoked)?;
        let remote = self.visit.site.remote().map_err(revoked)?;
        let _right = self
            .visit
            .site
            .admitted(&remote, Some(self.right))
            .map_err(revoked)?;
        if !fresh(self.started, self.checked, self.until) {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

/// One accepted change on its own thread, outside every guard of a visit.
struct Job {
    site: Site,
    /// The exact right which was current when the owner confirmed or resumed.
    right: NonZeroU64,
    operation: Operation,
    _place: Place,
}

impl Job {
    /// Each attempt first looks at what is already done, so a repetition never
    /// creates or retires a second assistant and never updates one twice.
    /// Without a result the change stays unfinished.
    fn run(self) {
        let started = Instant::now();
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
            .and_then(|runtime| {
                runtime.block_on(async {
                    loop {
                        match self.attempt().await {
                            Ok(state) => return Some(state),
                            Err(_) if started.elapsed() >= EFFORT => return None,
                            Err(_) => tokio::time::sleep(PAUSE).await,
                        }
                    }
                })
            });
        let outcome = match result {
            Some(state) => {
                let outcome = match &state {
                    State::Applied { .. } => "applied",
                    State::Refused { .. } => "refused",
                    State::Changed => "conflict",
                    State::Accepted { .. } => "stopped",
                };
                if self.settle(&state) {
                    outcome
                } else {
                    "unfinished"
                }
            }
            None => "unfinished",
        };
        record(
            &self.site.source.home,
            kind(&self.operation.change),
            outcome,
        );
    }

    fn settle(&self, state: &State) -> bool {
        (0..SETTLE_TRIES).any(|attempt| {
            if attempt > 0 {
                std::thread::sleep(SETTLE_PAUSE);
            }
            self.site
                .remote()
                .and_then(|remote| Ledger::open(&remote)?.settle(&self.operation, state.clone()))
                .is_ok()
        })
    }

    /// An error means that the result is not known, never that nothing
    /// happened.
    async fn attempt(&self) -> Result<State, HostError> {
        let remote = self.site.remote()?;
        let member = Registry::open(self.site.source.remote.clone())
            .and_then(|registry| registry.owner_provisioning_membership(&self.site.member.device))
            .map_err(HostError::Storage)?;
        if member != self.site.member || self.operation.basis.profile() != self.site.source.profile
        {
            return Err(HostError::Revoked);
        }
        match (&self.operation.change, &self.operation.basis) {
            (
                Change::Create { name, .. },
                Basis::Create {
                    definition,
                    name: installed,
                    ..
                },
            ) => self.create(&remote, name, definition, installed).await,
            (
                Change::Retire { subject, open_work },
                Basis::Retire {
                    record, inventory, ..
                },
            ) => {
                self.retire(&remote, subject, open_work, (*record, *inventory))
                    .await
            }
            (
                Change::Migrate { subject, .. },
                Basis::Migrate {
                    record, definition, ..
                },
            ) => self.migrate(&remote, subject, *record, definition).await,
            _ => Err(HostError::Revoked),
        }
    }

    async fn create(
        &self,
        remote: &File,
        name: &str,
        definition: &DefinitionRef,
        installed: &str,
    ) -> Result<State, HostError> {
        let id = setup_instance_id(self.operation.seed).map_err(HostError::Storage)?;
        let key = self
            .site
            .key(AssistantInstanceId::parse(&id).map_err(|_| HostError::Revoked)?);
        let listed = read_records(remote, &self.site.member)?
            .into_iter()
            .find(|record| record.instance == key);
        // Held until this attempt ends, so a withdrawal cannot interleave.
        let _right = match self.site.admitted(remote, Some(self.right)) {
            Ok((_, guard)) => guard,
            Err(HostError::Revoked) if listed.is_none() && unrecorded(remote, &key)? => {
                return Ok(State::Changed);
            }
            Err(error) => return Err(error),
        };
        match listed {
            Some(record) if matches!(record.lifecycle.state, PersonalUiaState::Retired) => {
                return Ok(State::Changed);
            }
            Some(record) if record.definition != *definition => return Err(HostError::Revoked),
            Some(_) => {}
            None => {
                if let Some(ended) = self.publish(remote, &key, definition, installed).await? {
                    return Ok(ended);
                }
            }
        }
        if name != installed {
            self.name(&id, name).await?;
        }
        Ok(State::Applied {
            receipt: digest(&(
                "harw.personal-uia.provisioning-receipt/v1",
                &self.operation.request_id,
                &id,
                definition,
                name,
            ))?,
            instance: id,
            definition: definition.clone(),
            config_revision: NonZeroU64::MIN,
        })
    }

    /// Some only if nothing was written and this change can never be.
    async fn publish(
        &self,
        remote: &File,
        key: &AssistantInstanceKey,
        definition: &DefinitionRef,
        installed: &str,
    ) -> Result<Option<State>, HostError> {
        let plan = SetupProvision::preview(
            &self.site.source.home,
            &definition.id,
            &self.site.member.device,
            self.operation.seed,
        )
        .await;
        let plan = match plan {
            Ok(plan) => plan,
            Err(error) => {
                if !unrecorded(remote, key)? {
                    return Err(HostError::Storage(error));
                }
                let same = installed_definition(&self.site.installed()?, &definition.id)
                    .is_ok_and(|(exact, name)| exact == *definition && name == installed);
                if !same {
                    return Ok(Some(State::Refused {
                        reason: Refusal::DefinitionNotInstalled,
                    }));
                }
                return match load_profile(remote)?.slot_for_provisioning(key) {
                    Err(HostError::Busy(_)) => Ok(Some(State::Refused {
                        reason: Refusal::TooManyInstances,
                    })),
                    // For example an AuthHub that does not answer.
                    _ => Err(HostError::Storage(error)),
                };
            }
        };
        if plan.profile_name() != self.site.source.profile
            || plan.record().instance != *key
            || plan.record().definition != *definition
            || plan.display_name() != installed
        {
            return if plan.unrecorded() {
                Ok(Some(State::Changed))
            } else {
                Err(HostError::Revoked)
            };
        }
        let confirmation = plan.confirmation().map_err(HostError::Storage)?;
        // After an error the next attempt recognizes what was written.
        plan.apply(&confirmation).map_err(HostError::Storage)?;
        Ok(None)
    }

    /// The chosen name is an ordinary first persona revision. It approves no
    /// disclosure.
    async fn name(&self, id: &str, name: &str) -> Result<(), HostError> {
        let home = &self.site.source.home;
        let target = Target::open(home, &self.site.member.device, Some(id))
            .await
            .map_err(HostError::Storage)?;
        let edit = || {
            serde_json::from_value(json!({"name": {"set": name}}))
                .map(Edit::Change)
                .map_err(|_| HostError::Revoked)
        };
        let report = personal_uia_persona::apply(home, &target, edit()?, true, None)
            .map_err(HostError::Storage)?;
        if report["name_visible_to_discover"] == json!(false) {
            return Ok(());
        }
        let confirmation = report["confirmation"].as_str().ok_or(HostError::Revoked)?;
        personal_uia_persona::apply(home, &target, edit()?, true, Some(confirmation))
            .map(|_| ())
            .map_err(HostError::Storage)
    }

    async fn retire(
        &self,
        remote: &File,
        subject: &AssistantProvisioningSubject,
        open_work: &[AssistantOpenWorkDecision],
        (reviewed, inventory): (ContentDigest, ContentDigest),
    ) -> Result<State, HostError> {
        let id = subject.instance.key.instance_id.as_str();
        let target =
            Target::open_for_lifecycle(&self.site.source.home, &self.site.member.device, Some(id))
                .await
                .map_err(HostError::Storage)?;
        if target.member() != &self.site.member || target.record().instance != subject.instance.key
        {
            return Err(HostError::Revoked);
        }
        let choices = RetirementChoices {
            open_work: None,
            decisions: open_work
                .iter()
                .map(|row| {
                    let choice = if row.keep {
                        OpenWork::Keep
                    } else {
                        OpenWork::Settle
                    };
                    (row.work.clone(), choice)
                })
                .collect::<BTreeMap<_, _>>(),
        };
        let begun = || retirement::begun(&target, inventory, &choices);
        let _right = match self.site.admitted(remote, Some(self.right)) {
            Ok((_, guard)) => guard,
            Err(HostError::Revoked) if !begun()? => return Ok(State::Changed),
            Err(error) => return Err(error),
        };
        if !begun()? && digest(target.record())? != reviewed {
            return Ok(State::Changed);
        }
        match apply_retirement(&target, inventory, &choices) {
            Ok(receipt) => Ok(State::Applied {
                instance: id.to_owned(),
                definition: target.record().definition.clone(),
                config_revision: receipt.revision,
                receipt: receipt.id,
            }),
            // The same confirmation can never finish this. If a part of it has
            // already ended, only a new review of the rest can.
            Err(HostError::Denied(_)) if begun()? => Ok(State::Accepted { stopped: true }),
            Err(HostError::Denied(_)) => Ok(State::Changed),
            Err(error) => Err(error),
        }
    }

    /// The catalog record is the only thing that decides whether the update
    /// happened. The persona journal is copied before, and until the record is
    /// published the earlier journal stays the valid one.
    async fn migrate(
        &self,
        remote: &File,
        subject: &AssistantProvisioningSubject,
        reviewed: ContentDigest,
        definition: &DefinitionRef,
    ) -> Result<State, HostError> {
        let id = subject.instance.key.instance_id.as_str();
        let home = &self.site.source.home;
        let applied = |config_revision| -> Result<State, HostError> {
            Ok(State::Applied {
                receipt: digest(&(
                    "harw.personal-uia.provisioning-receipt/v1",
                    &self.operation.request_id,
                    id,
                    definition,
                    reviewed,
                ))?,
                instance: id.to_owned(),
                definition: definition.clone(),
                config_revision,
            })
        };
        let record = read_records(remote, &self.site.member)?
            .into_iter()
            .find(|record| record.instance == subject.instance.key)
            .ok_or(HostError::Revoked)?;
        if record.definition == *definition {
            return applied(record.config_revision);
        }
        // Held until this attempt ends, so a withdrawal cannot interleave.
        let _right = match self.site.admitted(remote, Some(self.right)) {
            Ok((share, guard)) if share.updates => guard,
            Ok(_) | Err(HostError::Revoked) => return Ok(State::Changed),
            Err(error) => return Err(error),
        };
        if digest(&record)? != reviewed || !hosted_here(home, &record) {
            return Ok(State::Changed);
        }
        if !offers(&self.site.installed()?, &definition.id, definition.digest) {
            return Ok(State::Refused {
                reason: Refusal::DefinitionNotInstalled,
            });
        }
        let target = Target::open_for_lifecycle(home, &self.site.member.device, Some(id))
            .await
            .map_err(HostError::Storage)?;
        if target.member() != &self.site.member || target.record().instance != subject.instance.key
        {
            return Err(HostError::Revoked);
        }
        if digest(target.record())? != reviewed {
            return Ok(State::Changed);
        }
        let directory = open_private(&target.instance_dir())?;
        let next = target.with_current_catalog(|catalog, record| {
            require_local_writer(&target)?;
            catalog.replace_definition(record, definition, |next| {
                personal_uia_persona::rebind(&directory, record, next)
            })
        })?;
        applied(next.config_revision)
    }
}

#[cfg(test)]
mod tests;
