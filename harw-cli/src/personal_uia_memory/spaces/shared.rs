//! Spaces that several of the owner's own assistants use. They live in one
//! store of the owner, never in the store of an assistant. The owner grants
//! each assistant reading and writing separately, reviews every record and
//! can withdraw both. Private spaces, transcripts and Persona never enter it.

#[cfg(test)]
pub(super) mod tests;

use std::collections::BTreeMap;

use harw_config::ResolvedConfig;
use harw_memory::routing::federation::MAX_SELECTION;
use harw_protocol::uia::{
    ASSISTANT_SHARED_MEMORY_GRANTS, ASSISTANT_SHARED_MEMORY_RECORDS, AssistantInstanceId,
    AssistantLearningReader, AssistantSharedMemoryAssistant, AssistantSharedMemoryGrant,
    AssistantSharedMemoryRecord, AssistantSharedMemoryResult, AssistantSharedMemoryRight,
    AssistantSharedMemorySpace, AssistantSharedMemoryState,
};
use harw_runtime::personal_recall::processor_route_for_config;
use harw_session_host::{uia_catalog::PersonalUiaCatalog, uia_grants::UNTIL_REVOKED};

use super::{
    super::{
        MAX_STDIN_BYTES,
        storage::{open_private_child, same_identity},
        valid_fact_body,
    },
    MemoryOwner,
    model::{
        Author, InstanceGrant, InstancePurpose, InstanceRight, ProcessorPin, Record, Space,
        ValueRecord,
    },
    mutations::{Outcome, check_text, conflict, increment},
    *,
};
use crate::{
    personal_uia_lifecycle::hosted_here,
    personal_uia_provision::{STORE, open_private},
    personal_uia_recall::ProcessorRoutePolicy,
    session_serve_remote::{personal_uia::load_profile, remote_state_dir},
};

/// Longest route name that the owner's clients can show completely.
const MAX_ROUTE_ID: usize = 128;

#[derive(Debug, Subcommand, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(super) enum Command {
    /// Gemeinsame Speicher und mögliche Empfänger ohne Inhalte.
    List,
    /// Einträge und Freigaben eines gemeinsamen Speichers ohne Inhalte.
    Show {
        #[arg(long)]
        space: String,
    },
    /// Genau einen gemeinsamen Eintrag mit seinem Verfasser anzeigen.
    Read(Selector),
    /// Einen leeren gemeinsamen Speicher anlegen. Noch kein Assistent hat Zugriff.
    Create {
        #[arg(long)]
        space: String,
    },
    /// Einem eigenen Assistenten ein einzelnes Recht geben. Lesen und Schreiben sind getrennt.
    Grant {
        #[command(flatten)]
        access: Access,
        /// Absoluter RFC-3339-Ablauf. Ohne Angabe gilt die Freigabe bis zum Widerruf.
        #[arg(long)]
        expires_at: Option<String>,
    },
    /// Ein Recht sofort zurückziehen, auch wenn der Assistent pausiert oder stillgelegt ist.
    Revoke {
        #[command(flatten)]
        access: Access,
        /// Aktuelle Revision dieser Freigabe.
        #[arg(long)]
        expected_revision: u64,
    },
    /// UTF-8-Eintrag aus stdin im Namen der mit --instance gewählten UIA ablegen.
    Write {
        #[command(flatten)]
        selector: Selector,
        /// Aktuelle Eintragsrevision, beim Anlegen 0.
        #[arg(long)]
        expected_revision: u64,
    },
    /// Inhalt eines gemeinsamen Eintrags entfernen, Revisionssperre behalten.
    Forget {
        #[command(flatten)]
        selector: Selector,
        #[arg(long)]
        expected_revision: u64,
    },
}

/// One right of one assistant on one shared space.
#[derive(Debug, Clone, PartialEq, Eq, Args, Serialize)]
pub(super) struct Access {
    #[arg(long)]
    pub space: String,
    /// Instanz-ID des Empfängers.
    #[arg(long, value_name = "INSTANCE", value_parser = AssistantInstanceId::parse)]
    pub assistant: AssistantInstanceId,
    #[arg(long, value_enum)]
    pub right: InstanceRight,
    /// Lehren sind ein eigenes Schreibrecht.
    #[arg(long, value_enum, default_value = "conversation")]
    pub purpose: InstancePurpose,
}

impl Access {
    fn key(&self) -> Result<String, HostError> {
        if !valid_fact_name(&self.space)
            || (self.right == InstanceRight::Read && self.purpose != InstancePurpose::Conversation)
        {
            return Err(unavailable());
        }
        Ok(digest(&(
            "uia-shared-grant/v1",
            &self.space,
            &self.assistant,
            self.right,
            self.purpose,
        ))?
        .to_string())
    }
}

impl Command {
    pub(super) fn readonly(&self) -> bool {
        matches!(self, Self::List | Self::Show { .. } | Self::Read(_))
    }

    pub(super) fn cleanup(&self) -> bool {
        matches!(self, Self::Revoke { .. } | Self::Forget { .. })
    }

    /// Looking at the rights and taking them back never needs an active UIA.
    pub(super) fn permitted_while_paused(&self) -> bool {
        self.cleanup() || matches!(self, Self::List | Self::Show { .. })
    }

    pub(super) fn input(&self) -> bool {
        matches!(self, Self::Write { .. })
    }

    /// Recipient of a new grant, checked again before the commit.
    pub(super) fn recipient(&self, context: &Context<'_>) -> Result<Option<Recipient>, HostError> {
        match self {
            Self::Grant { access, .. } => {
                recipient(context, &access.assistant, access.right).map(Some)
            }
            _ => Ok(None),
        }
    }
}

/// The store sits directly below the remote state directory. An instance
/// directory belongs to one assistant and ends with it.
pub(super) fn root(remote: &Path) -> Result<File, HostError> {
    Ok(open_private(remote)?)
}

pub(super) fn require_root(remote: &Path, pinned: &File) -> Result<(), HostError> {
    if !same_identity(pinned, &root(remote)?)? {
        return Err(HostError::Revoked);
    }
    Ok(())
}

/// The same authority on the shared store. Only the directory differs.
pub(super) fn context<'a>(own: &Context<'a>, root: &'a File) -> Context<'a> {
    Context {
        home: own.home,
        instance: root,
        owner: own.owner,
        identity: own.identity.clone(),
        send: own.send,
        device_grant: own.device_grant,
        processor: own.processor,
        source_epoch: own.source_epoch,
        now: own.now,
    }
}

fn binding(record: &PersonalUiaRecord) -> Result<ContentDigest, HostError> {
    digest(&(
        "uia-shared-recipient/v1",
        &record.instance,
        &record.coordinator_node,
        record.coordinator_key,
        &record.canonical_session,
    ))
}

/// Reading one entry takes no catalog lock. A recall can already hold it.
fn catalog(root: &File) -> Result<PersonalUiaCatalog, HostError> {
    let store = open_private_child(root, STORE)?;
    PersonalUiaCatalog::from_directory(open_private_child(&store, "catalog")?)
}

/// An assistant of the same owner on the same coordinator, by its exact name.
fn assistant(
    context: &Context<'_>,
    id: &AssistantInstanceId,
) -> Result<PersonalUiaRecord, HostError> {
    let context = &context.installed()?;
    let index = load_profile(context.instance)?;
    let (key, _) = index
        .select(&context.catalog.instance.scope, Some(id))
        .map_err(|_| unavailable())?;
    catalog(context.instance)?
        .read(key)?
        .filter(|record| {
            record.coordinator_node == context.catalog.coordinator_node
                && record.coordinator_key == context.catalog.coordinator_key
        })
        .ok_or_else(unavailable)
}

/// The acting assistant as the catalog holds it now. A pause, retirement or
/// configuration change stops a turn that was already prepared.
pub(super) fn require_acting(context: &Context<'_>) -> Result<(), HostError> {
    let context = &context.installed()?;
    let live = assistant(context, &context.catalog.instance.instance_id)?;
    if !live.is_active()
        || !hosted_here(context.home, &live)
        || live.config_revision != context.catalog.config_revision
        || binding(&live)? != binding(context.catalog)?
    {
        return Err(HostError::Revoked);
    }
    Ok(())
}

fn configuration(home: &Path) -> Result<ResolvedConfig, HostError> {
    let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))
        .map_err(|_| HostError::Revoked)?;
    ProcessorRoutePolicy::new(home, &profile)?.load()
}

/// The route a recall of this assistant uses, from the same computation. A
/// route that cannot be confirmed admits no grant and no recall.
fn processor(
    config: &ResolvedConfig,
    record: &PersonalUiaRecord,
) -> Result<ProcessorPin, HostError> {
    let denied =
        || HostError::Denied("Die bestätigte Personal-UIA-Modellroute ist nicht verfügbar.".into());
    let route = record.model_route.as_ref().ok_or_else(denied)?;
    if let Some(policy) = &record.profile_policy {
        let selected =
            crate::personal_uia_model::followed_selection(config, policy).map_err(|_| denied())?;
        if &selected.route != route {
            return Err(denied());
        }
    }
    let shown = |id: &str| {
        !id.trim().is_empty()
            && id.len() <= MAX_ROUTE_ID
            && !id.chars().any(char::is_control)
            && check_text(id).is_ok()
    };
    if !shown(route.provider.as_str()) || !shown(route.model.as_str()) {
        return Err(denied());
    }
    Ok(ProcessorPin {
        route: processor_route_for_config(
            config,
            &route.provider,
            &route.model,
            record.config_revision,
        )
        .map_err(|_| denied())?,
        provider: route.provider.as_str().to_owned(),
        model: route.model.as_str().to_owned(),
    })
}

/// Everything about the recipient that the owner approves with a grant.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub(super) struct Recipient {
    pub record: PersonalUiaRecord,
    pub pin: Option<ProcessorPin>,
}

/// `context` is the one of the shared store.
pub(super) fn recipient(
    context: &Context<'_>,
    id: &AssistantInstanceId,
    right: InstanceRight,
) -> Result<Recipient, HostError> {
    let record = assistant(context, id)?;
    if !record.is_active() || !hosted_here(context.home, &record) {
        return Err(unavailable());
    }
    let pin = match right {
        InstanceRight::Read => Some(processor(&configuration(context.home)?, &record)?),
        InstanceRight::Write => None,
    };
    Ok(Recipient { record, pin })
}

/// The owner's assistants for one listing, with one configuration read.
pub(super) struct Roster<'a> {
    home: &'a Path,
    records: BTreeMap<String, PersonalUiaRecord>,
    config: Option<ResolvedConfig>,
}

impl<'a> Roster<'a> {
    pub(super) fn load(context: &Context<'a>) -> Result<Self, HostError> {
        let context = &context.installed()?;
        let index = load_profile(context.instance)?;
        let keys: Vec<_> = index
            .entries()
            .map(|(key, _)| key)
            .filter(|key| key.scope == context.catalog.instance.scope)
            .collect();
        let mut records = BTreeMap::new();
        if !keys.is_empty() {
            let catalog = catalog(context.instance)?;
            for key in keys {
                // One unreadable entry shows as unavailable. It must not keep
                // the owner from seeing and withdrawing the other rights.
                if let Ok(Some(record)) = catalog.read(key) {
                    records.insert(key.instance_id.as_str().to_owned(), record);
                }
            }
        }
        Ok(Self {
            home: context.home,
            records,
            config: configuration(context.home).ok(),
        })
    }

    fn pin(&self, record: &PersonalUiaRecord) -> Option<ProcessorPin> {
        processor(self.config.as_ref()?, record).ok()
    }

    fn state_of(&self, grant: &InstanceGrant, now: Timestamp) -> AssistantSharedMemoryState {
        use AssistantSharedMemoryState as Current;
        if grant.expires_at.is_some_and(|end| now >= end) {
            return Current::Expired;
        }
        let Some(record) = self.records.get(grant.instance.as_str()).filter(|record| {
            hosted_here(self.home, record)
                && binding(record).is_ok_and(|bound| bound == grant.binding)
        }) else {
            return Current::Unavailable;
        };
        if !record.is_active() {
            Current::Paused
        } else if grant.right == InstanceRight::Read && self.pin(record) != grant.processor {
            Current::ModelChanged
        } else {
            Current::Active
        }
    }

    fn assistants(&self) -> Vec<AssistantSharedMemoryAssistant> {
        self.records
            .values()
            .filter(|record| hosted_here(self.home, record))
            .map(|record| {
                let (provider, model) = self
                    .pin(record)
                    .map(|pin| (pin.provider, pin.model))
                    .unzip();
                AssistantSharedMemoryAssistant {
                    instance: record.instance.instance_id.clone(),
                    active: record.is_active(),
                    provider,
                    model,
                }
            })
            .collect()
    }
}

pub(super) struct Entry<'a> {
    pub selector: &'a RecordSelector,
    pub expected: u64,
    pub text: &'a str,
    pub purpose: InstancePurpose,
    pub source: Option<ContentDigest>,
}

fn live(space: &Space) -> usize {
    space
        .records
        .values()
        .filter(|record| record.value.is_some())
        .count()
}

fn count(value: usize) -> Result<u32, HostError> {
    u32::try_from(value).map_err(|_| unavailable())
}

/// Store and wire use no date for a grant until it is revoked. The owner sees
/// the same words as for a device grant.
fn dated(row: Value, expires_at: Option<Timestamp>) -> Value {
    with_term(row, Some(expires_at.unwrap_or(UNTIL_REVOKED)))
}

impl State {
    pub(super) fn valid_shared(&self) -> bool {
        self.namespace.mode == Mode::Hosted
            && self.grants.is_empty()
            && self.profiles.is_empty()
            && self.clients.is_empty()
            && self.turns.is_empty()
            && self.remote.slots() == 0
            && self.spaces.iter().all(|(name, space)| {
                space.external.is_none()
                    && !space.shared
                    && live(space) <= ASSISTANT_SHARED_MEMORY_RECORDS
                    && self.grants_on(name) <= ASSISTANT_SHARED_MEMORY_GRANTS
                    && space.records.values().all(|record| {
                        record.author.is_some() == record.value.is_some()
                            && record
                                .value
                                .as_ref()
                                .is_none_or(|value| value.origins.is_empty())
                    })
            })
            && self.instance_grants.iter().all(|(key, grant)| {
                let access = Access {
                    space: grant.space.clone(),
                    assistant: grant.instance.clone(),
                    right: grant.right,
                    purpose: grant.purpose,
                };
                access.key().is_ok_and(|expected| key == &expected)
                    && self.spaces.contains_key(&grant.space)
                    && grant.revision.get() <= self.revision
                    && (grant.right == InstanceRight::Read) == grant.processor.is_some()
            })
    }

    fn grants_on(&self, space: &str) -> usize {
        self.instance_grants
            .values()
            .filter(|grant| grant.space == space)
            .count()
    }

    fn shared(&self, name: &str) -> Result<&Space, HostError> {
        self.spaces
            .get(name)
            .filter(|_| self.namespace.shared)
            .ok_or_else(unavailable)
    }

    /// Live right of the acting assistant itself. The name alone is no proof,
    /// the grant must belong to exactly this installation.
    fn acting_right(
        &self,
        context: &Context<'_>,
        space: &str,
        right: InstanceRight,
        purpose: InstancePurpose,
    ) -> Result<&InstanceGrant, HostError> {
        let context = &context.installed()?;
        self.shared(space)?;
        let access = Access {
            space: space.to_owned(),
            assistant: context.catalog.instance.instance_id.clone(),
            right,
            purpose,
        };
        let bound = binding(context.catalog)?;
        self.instance_grants
            .get(&access.key()?)
            .filter(|grant| {
                context.catalog.is_active()
                    && grant.binding == bound
                    && grant.expires_at.is_none_or(|end| context.now < end)
            })
            .ok_or_else(unavailable)
    }

    /// Admit every selected record before any body is opened. The caller has
    /// checked that the acting assistant is still the one in the catalog.
    pub(super) fn authorize_shared(
        &self,
        context: &Context<'_>,
        processor: &str,
        selected: &[RecordSelector],
    ) -> Result<(ContentDigest, Timestamp), HostError> {
        let context = &context.installed()?;
        let (_, until) = context.device_grant.ok_or_else(unavailable)?;
        let route = context
            .catalog
            .model_route
            .as_ref()
            .ok_or_else(unavailable)?;
        if selected.is_empty()
            || selected.len() > MAX_SELECTION
            || self.namespace != Namespace::shared(context.catalog, context.member)?
        {
            return Err(unavailable());
        }
        let mut deadline = until;
        let mut approvals = Vec::with_capacity(selected.len());
        for selector in selected {
            let grant = self.acting_right(
                context,
                &selector.space,
                InstanceRight::Read,
                InstancePurpose::Conversation,
            )?;
            if !grant.processor.as_ref().is_some_and(|pin| {
                pin.route == processor
                    && pin.provider == route.provider.as_str()
                    && pin.model == route.model.as_str()
            }) {
                return Err(unavailable());
            }
            let (record, value) = self.live_record(selector)?;
            deadline = deadline.min(grant.expires_at.unwrap_or(deadline));
            approvals.push((selector, grant.revision, record.revision, value.digest));
        }
        if context.now >= deadline {
            return Err(unavailable());
        }
        let proof = digest(&(
            "uia-shared-release/v1",
            &self.namespace,
            &context.catalog.instance,
            &context.identity,
            context.device_grant,
            processor,
            approvals,
        ))?;
        Ok((proof, deadline))
    }

    pub(super) fn create_shared(&mut self, space: &str) -> Result<(), HostError> {
        if !self.namespace.shared
            || !valid_fact_name(space)
            || self.spaces.contains_key(space)
            || self.spaces.len() >= model::MAX_SPACES
        {
            return Err(unavailable());
        }
        self.spaces.insert(
            space.to_owned(),
            Space {
                external: None,
                shared: false,
                online: true,
                records: BTreeMap::new(),
            },
        );
        Ok(())
    }

    /// Current revision of exactly this right.
    pub(super) fn shared_revision(&self, access: &Access) -> Result<Option<NonZeroU64>, HostError> {
        self.shared(&access.space)?;
        Ok(self
            .instance_grants
            .get(&access.key()?)
            .map(|grant| grant.revision))
    }

    /// Revision of a record, also after it was forgotten.
    pub(super) fn record_revision(
        &self,
        selector: &RecordSelector,
    ) -> Result<Option<u64>, HostError> {
        Ok(self
            .shared(&selector.space)?
            .records
            .get(&selector.fact)
            .map(|record| record.revision.get()))
    }

    pub(super) fn grant_shared(
        &mut self,
        context: &Context<'_>,
        access: &Access,
        expires_at: Option<Timestamp>,
        recipient: &Recipient,
        next: NonZeroU64,
    ) -> Result<(), HostError> {
        let context = &context.installed()?;
        self.shared(&access.space)?;
        let key = access.key()?;
        let instance = &recipient.record.instance;
        if instance.instance_id != access.assistant
            || instance.scope != context.catalog.instance.scope
            || !recipient.record.is_active()
            || (access.right == InstanceRight::Read) != recipient.pin.is_some()
        {
            return Err(unavailable());
        }
        if expires_at.is_some_and(|end| end <= context.now) {
            return Err(HostError::Denied(
                "Der Ablauf der Freigabe muss in der Zukunft liegen.".into(),
            ));
        }
        self.instance_grants.retain(|_, grant| {
            grant.space != access.space || grant.expires_at.is_none_or(|end| context.now < end)
        });
        if !self.instance_grants.contains_key(&key)
            && self.grants_on(&access.space) >= ASSISTANT_SHARED_MEMORY_GRANTS
        {
            return Err(unavailable());
        }
        self.instance_grants.insert(
            key,
            InstanceGrant {
                space: access.space.clone(),
                instance: access.assistant.clone(),
                right: access.right,
                purpose: access.purpose,
                expires_at,
                revision: next,
                binding: binding(&recipient.record)?,
                processor: recipient.pin.clone(),
                approved_by: context.identity.clone(),
            },
        );
        Ok(())
    }

    /// Never looks at the assistant. A right on a lost one can be withdrawn.
    pub(super) fn revoke_shared(
        &mut self,
        access: &Access,
        expected: u64,
    ) -> Result<(), HostError> {
        match self.shared_revision(access)? {
            None => Err(unavailable()),
            Some(current) if current.get() != expected => Err(conflict()),
            Some(_) => {
                self.instance_grants.remove(&access.key()?);
                Ok(())
            }
        }
    }

    /// The acting assistant is the author. Only the author can correct a live
    /// record. The sealed body is bound to this store, record and revision.
    pub(super) fn write_shared(
        &mut self,
        context: &Context<'_>,
        entry: &Entry<'_>,
        commit: bool,
    ) -> Result<(NonZeroU64, Timestamp), HostError> {
        let context = &context.installed()?;
        let selector = entry.selector;
        let deadline = self
            .acting_right(
                context,
                &selector.space,
                InstanceRight::Write,
                entry.purpose,
            )?
            .expires_at
            .unwrap_or(Timestamp::MAX);
        check_text(entry.text)?;
        // The CLI adds one final line break to the permitted input.
        if !selector.valid()
            || entry.text.len() > MAX_STDIN_BYTES + 1
            || !valid_fact_body(entry.text)
        {
            return Err(unavailable());
        }
        let space = self.online(&selector.space)?;
        let previous = space.records.get(&selector.fact);
        if previous.map_or(0, |record| record.revision.get()) != entry.expected {
            return Err(conflict());
        }
        let acting = &context.catalog.instance.instance_id;
        let author = previous.and_then(|record| record.author.as_ref());
        if author.is_some_and(|author| &author.instance != acting)
            || (author.is_none() && live(space) >= ASSISTANT_SHARED_MEMORY_RECORDS)
            || (previous.is_none()
                && self
                    .spaces
                    .values()
                    .map(|space| space.records.len())
                    .sum::<usize>()
                    >= model::MAX_RECORDS)
        {
            return Err(unavailable());
        }
        let revision = increment(entry.expected)?;
        if commit {
            let record = Record {
                revision,
                updated: context.now,
                value: Some(ValueRecord {
                    digest: ContentDigest::of(entry.text.as_bytes()),
                    sealed: self.seal_body(context, selector, revision, entry.text)?,
                    origins: Vec::new(),
                    transferred: None,
                }),
                author: Some(Author {
                    instance: acting.clone(),
                    device: context.member.device.clone(),
                    purpose: entry.purpose,
                    source: entry.source,
                }),
            };
            self.spaces
                .get_mut(&selector.space)
                .ok_or_else(unavailable)?
                .records
                .insert(selector.fact.clone(), record);
        }
        Ok((revision, deadline))
    }

    /// The owner can remove every record, whoever wrote it.
    pub(super) fn forget_shared(
        &mut self,
        context: &Context<'_>,
        selector: &RecordSelector,
        expected: u64,
    ) -> Result<NonZeroU64, HostError> {
        self.shared(&selector.space)?;
        let record = self
            .spaces
            .get_mut(&selector.space)
            .and_then(|space| space.records.get_mut(&selector.fact))
            .ok_or_else(unavailable)?;
        if record.revision.get() != expected || record.value.is_none() {
            return Err(conflict());
        }
        record.revision = increment(expected)?;
        record.updated = context.now;
        record.value = None;
        record.author = None;
        Ok(record.revision)
    }

    /// Every revision of the store has exactly one receipt.
    pub(super) fn settle_shared(
        &mut self,
        key: String,
        request: ContentDigest,
        next: NonZeroU64,
        changed: NonZeroU64,
        previous: Option<ContentDigest>,
    ) {
        self.revision = next.get();
        self.previous = previous;
        self.receipts.insert(
            key,
            model::Receipt {
                request,
                confirmation: request.to_string(),
                revision: next,
                record_revision: Some(changed),
            },
        );
    }

    /// Live records of a space with their attribution, never their text.
    pub(super) fn shared_records(
        &self,
        space: &str,
    ) -> Result<Vec<AssistantSharedMemoryRecord>, HostError> {
        Ok(self
            .shared(space)?
            .records
            .iter()
            .filter_map(|(fact, record)| shared_record(fact, record))
            .collect())
    }

    fn shared_grants(
        &self,
        space: &str,
        roster: &Roster<'_>,
        now: Timestamp,
    ) -> Vec<AssistantSharedMemoryGrant> {
        self.instance_grants
            .values()
            .filter(|grant| grant.space == space)
            .map(|grant| AssistantSharedMemoryGrant {
                instance: grant.instance.clone(),
                right: grant.right.into(),
                purpose: grant.purpose.into(),
                revision: grant.revision.get(),
                expires_at: grant.expires_at,
                state: roster.state_of(grant, now),
                provider: grant.processor.as_ref().map(|pin| pin.provider.clone()),
                model: grant.processor.as_ref().map(|pin| pin.model.clone()),
            })
            .collect()
    }

    fn shared_row(
        &self,
        name: &str,
        grants: &[AssistantSharedMemoryGrant],
    ) -> Result<AssistantSharedMemorySpace, HostError> {
        let active = |right| {
            count(
                grants
                    .iter()
                    .filter(|grant| {
                        grant.right == right && grant.state == AssistantSharedMemoryState::Active
                    })
                    .count(),
            )
        };
        Ok(AssistantSharedMemorySpace {
            space: name.to_owned(),
            records: count(live(self.shared(name)?))?,
            readers: active(AssistantSharedMemoryRight::Read)?,
            writers: active(AssistantSharedMemoryRight::Write)?,
        })
    }

    pub(super) fn shared_spaces(
        &self,
        context: &Context<'_>,
    ) -> Result<AssistantSharedMemoryResult, HostError> {
        let roster = Roster::load(context)?;
        let rows = self
            .spaces
            .keys()
            .map(|name| self.shared_row(name, &self.shared_grants(name, &roster, context.now)))
            .collect::<Result<_, _>>()?;
        Ok(AssistantSharedMemoryResult::Spaces {
            revision: self.revision,
            rows,
            assistants: roster.assistants(),
        })
    }

    pub(super) fn shared_space(
        &self,
        context: &Context<'_>,
        name: &str,
    ) -> Result<AssistantSharedMemoryResult, HostError> {
        self.shared(name)?;
        let grants = self.shared_grants(name, &Roster::load(context)?, context.now);
        Ok(AssistantSharedMemoryResult::Space {
            space: self.shared_row(name, &grants)?,
            grants,
            records: self.shared_records(name)?,
        })
    }

    pub(super) fn shared_text(
        &self,
        context: &Context<'_>,
        selector: &RecordSelector,
    ) -> Result<(AssistantSharedMemoryRecord, Zeroizing<String>), HostError> {
        self.shared(&selector.space)?;
        let (record, _) = self.live_record(selector)?;
        let row = shared_record(&selector.fact, record).ok_or_else(unavailable)?;
        Ok((row, self.open_body(context, selector)?))
    }

    pub(super) fn view_shared(
        &self,
        context: &Context<'_>,
        command: &Command,
    ) -> Result<Value, HostError> {
        match command {
            Command::List => Ok(json!(self.shared_spaces(context)?)),
            Command::Show { space } => {
                let AssistantSharedMemoryResult::Space {
                    space,
                    grants,
                    records,
                } = self.shared_space(context, space)?
                else {
                    return Err(unavailable());
                };
                let grants: Vec<Value> = grants
                    .iter()
                    .map(|grant| dated(json!(grant), grant.expires_at))
                    .collect();
                Ok(json!({"space": space, "grants": grants, "records": records}))
            }
            Command::Read(selector) => {
                let selected = selector.checked()?;
                let (record, text) = self.shared_text(context, &selected)?;
                Ok(json!({"space": selected.space, "record": record, "text": text.as_str()}))
            }
            _ => Err(unavailable()),
        }
    }

    pub(super) fn change_shared(
        &mut self,
        context: &Context<'_>,
        command: &Command,
        body: Option<&str>,
        next: NonZeroU64,
        commit: bool,
        recipient: Option<&Recipient>,
    ) -> Result<Outcome, HostError> {
        let context = &context.installed()?;
        let done = |details| Outcome {
            record_revision: None,
            deadline: Timestamp::MAX,
            details,
        };
        match command {
            Command::Create { space } => {
                self.create_shared(space)?;
                Ok(done(json!({"readers": 0, "writers": 0})))
            }
            Command::Grant { access, expires_at } => {
                let expires_at = expires_at
                    .as_deref()
                    .map(str::parse::<Timestamp>)
                    .transpose()
                    .map_err(|_| {
                        HostError::Protocol("RFC-3339-Ablaufzeitpunkt erforderlich.".into())
                    })?;
                let recipient = recipient.ok_or_else(unavailable)?;
                let replaced = self.shared_revision(access)?;
                let records = self.shared_records(&access.space)?;
                self.grant_shared(context, access, expires_at, recipient, next)?;
                let pin = recipient.pin.as_ref();
                Ok(Outcome {
                    record_revision: None,
                    deadline: expires_at.unwrap_or(Timestamp::MAX),
                    details: dated(
                        json!({
                            "recipient": access.assistant, "right": access.right,
                            "purpose": access.purpose, "grant_revision": next,
                            "replaced_revision": replaced,
                            "provider": pin.map(|pin| &pin.provider),
                            "model": pin.map(|pin| &pin.model),
                            "records": records,
                            "later_reviewed_additions": access.right == InstanceRight::Read,
                        }),
                        expires_at,
                    ),
                })
            }
            Command::Revoke {
                access,
                expected_revision,
            } => {
                self.revoke_shared(access, *expected_revision)?;
                Ok(done(json!({
                    "withdrawn": access, "other_grants_unchanged": true,
                    "previous_transcripts_and_exports_retained": true,
                })))
            }
            Command::Write {
                selector,
                expected_revision,
            } => {
                let text = body.ok_or_else(unavailable)?;
                let selected = selector.checked()?;
                let (revision, deadline) = self.write_shared(
                    context,
                    &Entry {
                        selector: &selected,
                        expected: *expected_revision,
                        text,
                        purpose: InstancePurpose::Conversation,
                        source: None,
                    },
                    commit,
                )?;
                let roster = Roster::load(context)?;
                let readers: Vec<_> = self
                    .shared_grants(&selected.space, &roster, context.now)
                    .into_iter()
                    .filter(|grant| {
                        grant.right == AssistantSharedMemoryRight::Read
                            && grant.state == AssistantSharedMemoryState::Active
                    })
                    .map(|grant| grant.instance)
                    .collect();
                Ok(Outcome {
                    record_revision: Some(revision),
                    deadline,
                    details: json!({
                        "author": context.catalog.instance.instance_id,
                        "digest": ContentDigest::of(text.as_bytes()), "readers": readers,
                    }),
                })
            }
            Command::Forget {
                selector,
                expected_revision,
            } => {
                let revision =
                    self.forget_shared(context, &selector.checked()?, *expected_revision)?;
                Ok(Outcome {
                    record_revision: Some(revision),
                    ..done(json!({"previous_transcripts_and_exports_retained": true}))
                })
            }
            Command::List | Command::Show { .. } | Command::Read(_) => Err(unavailable()),
        }
    }
}

fn shared_record(fact: &str, record: &Record) -> Option<AssistantSharedMemoryRecord> {
    let (value, author) = record.value.as_ref().zip(record.author.as_ref())?;
    Some(AssistantSharedMemoryRecord {
        fact: fact.to_owned(),
        revision: record.revision.get(),
        updated: record.updated,
        author: author.instance.clone(),
        purpose: author.purpose.into(),
        digest: value.digest,
    })
}

/// The hosted assistant that acts, and the Owner device that reviewed it.
pub(crate) struct SharedAuthor<'a> {
    pub home: &'a Path,
    pub catalog: &'a PersonalUiaRecord,
    pub member: &'a VerifiedUserMembership,
}

/// One reviewed change. The ID names exactly this content for ever.
#[derive(Clone, Copy)]
pub(crate) struct SharedChange {
    pub id: ContentDigest,
    pub content: ContentDigest,
}

pub(crate) struct SharedRecord<'a> {
    pub fact: &'a str,
    /// Zero for a new record. A forgotten one keeps its revision.
    pub expected_revision: u64,
    pub text: &'a str,
    pub source: ContentDigest,
    pub change: SharedChange,
}

pub(crate) struct SharedWithdrawal<'a> {
    pub fact: &'a str,
    pub expected_revision: u64,
    pub change: SharedChange,
}

/// A space with a live right of the author to write lessons.
pub(crate) struct LessonDestination {
    pub space: String,
    pub until: Option<Timestamp>,
    /// Changes with the right of the author and with every reader.
    pub proof: ContentDigest,
    /// Digest of every live text by the name of its record.
    pub texts: BTreeMap<String, ContentDigest>,
    /// Revision of every record, also of a forgotten one.
    pub revisions: BTreeMap<String, u64>,
}

/// A lesson that the author itself wrote.
pub(crate) struct LessonCopy {
    pub space: String,
    pub fact: String,
    pub revision: u64,
    pub updated: Timestamp,
    pub digest: ContentDigest,
    pub source: Option<ContentDigest>,
    /// None means that the text cannot be read now.
    pub text: Option<Zeroizing<String>>,
}

pub(crate) struct SharedLessons {
    pub destinations: Vec<LessonDestination>,
    pub copies: Vec<LessonCopy>,
    /// Every assistant with a stored read right, by space.
    pub readers: BTreeMap<String, Vec<AssistantLearningReader>>,
}

fn author_root(author: &SharedAuthor<'_>) -> Result<(std::path::PathBuf, File), HostError> {
    let remote = remote_state_dir(author.home).map_err(|_| HostError::Revoked)?;
    require_owner(&remote, author.member)?;
    let root = root(&remote)?;
    Ok((remote, root))
}

fn author_context<'a>(author: &SharedAuthor<'a>, root: &'a File) -> Context<'a> {
    Context {
        home: author.home,
        instance: root,
        owner: MemoryOwner::Installed {
            catalog: author.catalog,
            member: author.member,
        },
        identity: Identity::from_member(author.member),
        send: None,
        device_grant: None,
        processor: None,
        source_epoch: None,
        now: Timestamp::now(),
    }
}

/// Key and request digest of the receipt of one change.
fn lesson_request(
    context: &Context<'_>,
    namespace: &Namespace,
    change: &SharedChange,
) -> Result<(String, ContentDigest), HostError> {
    let context = &context.installed()?;
    let key = digest(&("uia-shared-lesson/v1", namespace, change.id))?.to_string();
    let request = digest(&(
        "uia-shared-lesson-request/v1",
        &context.identity,
        &context.catalog.instance,
        change.content,
    ))?;
    Ok((key, request))
}

fn lesson_receipt(
    state: &State,
    key: &str,
    request: ContentDigest,
) -> Result<Option<NonZeroU64>, HostError> {
    let Some(receipt) = state.receipts.get(key) else {
        return Ok(None);
    };
    if receipt.request != request {
        return Err(HostError::Denied(
            "Die Änderungs-ID ist bereits anders belegt.".into(),
        ));
    }
    receipt.record_revision.map(Some).ok_or_else(unavailable)
}

/// The stored result of a change that was sent before.
pub(crate) fn shared_lesson_receipt(
    author: &SharedAuthor<'_>,
    change: &SharedChange,
) -> Result<Option<NonZeroU64>, HostError> {
    let (_, root) = author_root(author)?;
    let context = author_context(author, &root);
    require_acting(&context)?;
    let namespace = Namespace::shared(author.catalog, author.member)?;
    let state = store::Store::existing(&root, &namespace, false)?.read()?;
    let (key, request) = lesson_request(&context, &namespace, change)?;
    lesson_receipt(&state, &key, request)
}

/// Where the author may share a lesson, who reads there, and its own copies.
/// A missing or unreadable store is an error and never an empty answer.
pub(crate) fn shared_lessons(author: &SharedAuthor<'_>) -> Result<SharedLessons, HostError> {
    let (_, root) = author_root(author)?;
    let context = author_context(author, &root);
    require_acting(&context)?;
    let namespace = Namespace::shared(author.catalog, author.member)?;
    // The store stays open, so that the lock holds until every text is read.
    let mut store = store::Store::existing(&root, &namespace, false)?;
    let state = store.read()?;
    let roster = Roster::load(&context)?;
    let acting = &author.catalog.instance.instance_id;
    let mut lessons = SharedLessons {
        destinations: Vec::new(),
        copies: Vec::new(),
        readers: BTreeMap::new(),
    };
    for (name, space) in &state.spaces {
        let readers: Vec<_> = state
            .shared_grants(name, &roster, context.now)
            .into_iter()
            .filter(|grant| grant.right == AssistantSharedMemoryRight::Read)
            .map(|grant| AssistantLearningReader {
                instance: grant.instance,
                state: grant.state,
                provider: grant.provider,
                model: grant.model,
            })
            .collect();
        if space.online
            && let Ok(grant) = state.acting_right(
                &context,
                name,
                InstanceRight::Write,
                InstancePurpose::Lessons,
            )
        {
            lessons.destinations.push(LessonDestination {
                space: name.clone(),
                until: grant.expires_at,
                proof: digest(&(
                    "uia-shared-lesson-destination/v1",
                    &namespace,
                    name,
                    &author.catalog.instance,
                    grant.revision,
                    grant.expires_at,
                    &readers,
                ))?,
                texts: space
                    .records
                    .iter()
                    .filter_map(|(fact, record)| {
                        Some((fact.clone(), record.value.as_ref()?.digest))
                    })
                    .collect(),
                revisions: space
                    .records
                    .iter()
                    .map(|(fact, record)| (fact.clone(), record.revision.get()))
                    .collect(),
            });
        }
        for (fact, record) in &space.records {
            let (Some(value), Some(wrote)) = (&record.value, &record.author) else {
                continue;
            };
            if &wrote.instance != acting || wrote.purpose != InstancePurpose::Lessons {
                continue;
            }
            let selector = RecordSelector {
                space: name.clone(),
                fact: fact.clone(),
            };
            lessons.copies.push(LessonCopy {
                space: name.clone(),
                fact: fact.clone(),
                revision: record.revision.get(),
                updated: record.updated,
                digest: value.digest,
                source: wrote.source,
                text: state.open_body(&context, &selector).ok(),
            });
        }
        lessons.readers.insert(name.clone(), readers);
    }
    Ok(lessons)
}

/// Add a reviewed lesson under the author's own write grant for lessons. The
/// caller holds the owner's review of exactly this text and rechecks it in
/// `recheck` directly before publication. No store is ever created here.
pub(crate) fn shared_write(
    author: &SharedAuthor<'_>,
    space: &str,
    record: SharedRecord<'_>,
    recheck: impl FnOnce() -> Result<(), HostError>,
) -> Result<NonZeroU64, HostError> {
    let selector = RecordSelector {
        space: space.to_owned(),
        fact: record.fact.to_owned(),
    };
    if !selector.valid() {
        return Err(unavailable());
    }
    let (remote, root) = author_root(author)?;
    let context = author_context(author, &root);
    require_acting(&context)?;
    let namespace = Namespace::shared(author.catalog, author.member)?;
    let mut store = store::Store::existing(&root, &namespace, true)?;
    let mut state = store.read()?;
    let (key, request) = lesson_request(&context, &namespace, &record.change)?;
    if let Some(revision) = lesson_receipt(&state, &key, request)? {
        return Ok(revision);
    }
    if !state.make_room(1, false) {
        return Err(HostError::Busy("Belegspeicher voll.".into()));
    }
    let next = increment(state.revision)?;
    let entry = Entry {
        selector: &selector,
        expected: record.expected_revision,
        text: record.text,
        purpose: InstancePurpose::Lessons,
        source: Some(record.source),
    };
    let (revision, deadline) = state.write_shared(&context, &entry, true)?;
    state.settle_shared(key, request, next, revision, store.head());
    store.commit(&state, deadline, || {
        require_root(&remote, &root)?;
        require_owner(&remote, author.member)?;
        require_acting(&context)?;
        recheck()
    })?;
    Ok(revision)
}

/// Take back a lesson that the author itself wrote. This needs no write grant.
pub(crate) fn shared_withdraw(
    author: &SharedAuthor<'_>,
    space: &str,
    record: SharedWithdrawal<'_>,
    recheck: impl FnOnce() -> Result<(), HostError>,
) -> Result<NonZeroU64, HostError> {
    let selector = RecordSelector {
        space: space.to_owned(),
        fact: record.fact.to_owned(),
    };
    if !selector.valid() {
        return Err(unavailable());
    }
    let (remote, root) = author_root(author)?;
    let context = author_context(author, &root);
    require_acting(&context)?;
    let namespace = Namespace::shared(author.catalog, author.member)?;
    let mut store = store::Store::existing(&root, &namespace, true)?;
    let mut state = store.read()?;
    let (key, request) = lesson_request(&context, &namespace, &record.change)?;
    if let Some(revision) = lesson_receipt(&state, &key, request)? {
        return Ok(revision);
    }
    let own = state
        .shared(space)?
        .records
        .get(record.fact)
        .and_then(|stored| stored.author.as_ref())
        .is_some_and(|wrote| {
            wrote.instance == author.catalog.instance.instance_id
                && wrote.purpose == InstancePurpose::Lessons
        });
    if !own {
        return Err(unavailable());
    }
    if !state.make_room(1, true) {
        return Err(HostError::Busy("Belegspeicher voll.".into()));
    }
    let next = increment(state.revision)?;
    let revision = state.forget_shared(&context, &selector, record.expected_revision)?;
    state.settle_shared(key, request, next, revision, store.head());
    store.commit(&state, Timestamp::MAX, || {
        require_root(&remote, &root)?;
        require_owner(&remote, author.member)?;
        require_acting(&context)?;
        recheck()
    })?;
    Ok(revision)
}
