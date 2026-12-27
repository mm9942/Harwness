//! Explicit enrollment for a single authenticated Owner device. The channel
//! sees hosted direct user facts and individually approved read-only project
//! projections. Sensitive destinations still require independent grants.
//! Spaces shared between assistants need their own switch in the enrollment.
//! So does granting rights from the device, which happens only in `grants`.
//! Learning, retention and review of its spaces are in `settings`, texts that
//! wait for the owner in `candidates`. `releases` lets one model on the device
//! use one fact.

mod assistants;
mod candidates;
mod chat_model;
mod chat_sources;
mod grants;
mod mutation;
mod project;
mod projection;
mod provider;
mod releases;
mod rescan;
mod settings;
#[cfg(test)]
mod tests;

use harw_protocol::uia::{
    ASSISTANT_MEMORY_PAGE, AssistantMemoryAccess, AssistantMemoryAction as Request,
    AssistantMemoryCandidateAction as CandidateRequest,
    AssistantMemoryCandidateState as TargetState, AssistantMemoryLearning,
    AssistantMemoryProfileAction as ProfileRequest, AssistantMemoryReply, AssistantMemoryRequest,
    AssistantMemoryResult as ResultView, AssistantMemoryRight, AssistantMemoryRow,
    AssistantMemorySettingsAction as SettingsRequest, AssistantMemorySource,
};

use super::*;

pub(crate) use provider::{fact_shown, install_memory, promote_note_for};
pub(super) const MAX_CLIENTS: usize = 32;

#[derive(Debug, Subcommand, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub(super) enum Command {
    /// Freigabe und Grenzen dieses Geräts ohne Ausgabe von Faktinhalten.
    Status,
    /// Exakt diese Speicher freigeben. Ohne Zusatzrechte sind nur Metadaten sichtbar.
    Share {
        #[arg(
            long,
            required_unless_present = "project_records",
            value_delimiter = ','
        )]
        spaces: Vec<String>,
        /// Nur die benannten Projektfakten lesbar machen, z.B. arbeit:termin.
        #[arg(long, value_delimiter = ',', requires = "view")]
        #[serde(skip_serializing_if = "Vec::is_empty")]
        project_records: Vec<String>,
        /// Absoluter RFC-3339-Ablauf, spätestens mit der Gerätefreigabe. Ohne Angabe gilt die
        /// Freigabe bis zum Ende der aktuellen Gerätefreigabe.
        #[arg(long)]
        expires_at: Option<String>,
        /// Einzelne, zum Lesen freigegebene Fakten anzeigen.
        #[arg(long)]
        view: bool,
        /// Unter bestehendem Schreibrecht im ausgewählten Speicher speichern. Gilt auch für
        /// wartende Vorschläge zum Merken, die das Gerät dann sieht und entscheidet.
        #[arg(long)]
        save: bool,
        /// Freigegebene Fakten und ihre abhängigen Ableitungen vergessen.
        #[arg(long)]
        forget: bool,
        /// Lesequellen und höchstens ein Schreibziel innerhalb der Freigabe auswählen, dazu die
        /// Einstellungen dieser Speicher. Eine kürzere Aufbewahrung braucht auch --forget.
        #[arg(long)]
        select: bool,
        /// Eigene Lese-, Inferenz- und Kontaktfreigaben einzeln zurückziehen.
        #[arg(long)]
        revoke: bool,
        /// Gemeinsame Speicher und Freigaben zwischen eigenen Assistenten verwalten.
        #[arg(long)]
        #[serde(skip_serializing_if = "model::is_false")]
        manage_shared: bool,
        /// Rechte dieses Geräts auf die genannten Speicher vom Gerät aus vergeben, auch die
        /// Nutzung einzelner Fakten durch ein Modell auf dem Gerät.
        #[arg(long)]
        #[serde(skip_serializing_if = "model::is_false")]
        grant: bool,
    },
    /// Einzelne Gerätefreigabe eines Projektfakts zurückziehen.
    Unproject(Selector),
    /// Gesamte Speicherverwaltung für dieses Gerät zurückziehen.
    Revoke,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Enrollment {
    identity: Identity,
    revision: NonZeroU64,
    epoch: NonZeroU64,
    grant_revision: NonZeroU64,
    grant_expiry: Timestamp,
    binding: ContentDigest,
    expires_at: Timestamp,
    spaces: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    projects: Vec<project::Project>,
    access: AssistantMemoryAccess,
    #[serde(default, skip_serializing_if = "model::is_false")]
    manage_shared: bool,
    /// Set only by the operator. An enrollment without it never gains it.
    #[serde(default, skip_serializing_if = "model::is_false")]
    grant: bool,
    /// Rights for other devices that wait for the operator on this host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    proposals: Vec<grants::Proposal>,
    /// Rights that ended with an edit by this device. They grant nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retired: Vec<grants::Retired>,
}

impl Enrollment {
    fn permitted_sources(&self, state: &State) -> bool {
        (!self.spaces.is_empty() || (!self.projects.is_empty() && !self.access.writable()))
            && self.valid_projects(state)
            && self.spaces.len() <= model::MAX_SPACES
            && self.spaces.windows(2).all(|pair| pair[0] < pair[1])
            && self.spaces.iter().all(|space| {
                state
                    .spaces
                    .get(space)
                    .is_some_and(|s| s.external.is_none())
            })
    }

    pub(super) fn cleanup_slots(&self) -> usize {
        1 + self.projects.len() + self.proposals.len()
    }

    pub(super) fn valid(&self, state: &State, slot: &str) -> bool {
        self.identity.slot().is_ok_and(|actual| actual == slot)
            && self.revision.get() <= state.revision
            && self.expires_at <= self.grant_expiry
            && self.permitted_sources(state)
            && self.proposals.len() <= grants::MAX_PROPOSALS
            && self.retired.len() <= grants::MAX_RETIRED
            && (self.grant || self.proposals.is_empty() && self.retired.is_empty())
    }

    /// Device, revision and end, for a listing without contents.
    pub(super) fn held(&self) -> (&DeviceId, NonZeroU64, Timestamp) {
        (self.identity.device(), self.revision, self.expires_at)
    }

    fn includes(&self, space: &str) -> bool {
        self.spaces.iter().any(|name| name == space)
    }

    /// Whether this approval still belongs to exactly this device, assistant,
    /// device grant and coordinator epoch.
    pub(super) fn stands(
        &self,
        context: &Context<'_>,
        binding: ContentDigest,
        grant_revision: NonZeroU64,
        until: Timestamp,
    ) -> bool {
        self.identity == context.identity
            && self.binding == binding
            && self.grant_revision == grant_revision
            && self.grant_expiry == until
            && Some(self.epoch) == context.source_epoch
            && context.now < self.expires_at
    }

    pub(super) fn saves(&self) -> bool {
        self.access.save
    }

    /// The one space that the conversation writes to, None without one. Every
    /// other space is no answer, also if it would be ready.
    pub(super) fn write_target(
        &self,
        state: &State,
        context: &Context<'_>,
    ) -> Result<Option<WriteTarget>, HostError> {
        let effective = state.effective(context, profile::Conversation::Canonical)?;
        let Some(space) = effective.write else {
            return Ok(None);
        };
        let until = self.write_expiry(state, context, &space);
        Ok(Some(WriteTarget {
            selection: state.profile(&context.identity)?.revision.get(),
            learning: state.rules(&space).learning,
            state: if self.includes(&space) && state.online(&space).is_err() {
                TargetState::Offline
            } else if until.is_none() {
                TargetState::NoRight
            } else {
                TargetState::Ready
            },
            until: until.unwrap_or(Timestamp::MAX),
            space: Some(space).filter(|space| self.includes(space)),
        }))
    }

    fn details(&self) -> Value {
        let mut details = with_term(
            json!({
                "sharing_revision":self.revision, "grant_revision":self.grant_revision,
                "epoch":self.epoch, "spaces":self.spaces,
                "access":self.access, "metadata":true, "external_sources":!self.projects.is_empty(),
                "project_records":self.projects, "project_writes":false,
                "disclosure_grants":self.grant, "automatic_sync":false,
            }),
            Some(self.expires_at),
        );
        if self.manage_shared {
            details["manage_shared"] = json!(true);
        }
        details
    }
}

/// Where the conversation writes and what this device may do there now.
pub(super) struct WriteTarget {
    /// None if the approval does not show this space. Its name stays hidden.
    pub space: Option<String>,
    /// Revision of the device's selection.
    pub selection: u64,
    pub learning: AssistantMemoryLearning,
    pub state: TargetState,
    /// End of the write right.
    pub until: Timestamp,
}

/// One expiry for the enrollment and its project pins. The recipient is the
/// Owner device itself, so its own grant is the only limit.
fn share_expiry(context: &Context<'_>, requested: Option<&str>) -> Result<Timestamp, HostError> {
    let grant = context.send.ok_or(HostError::Revoked)?;
    let expiry = requested
        .map(str::parse::<Timestamp>)
        .transpose()
        .map_err(|_| unavailable())?
        .unwrap_or(grant.expires_at);
    super::super::check_owner_expiry(context.now, expiry, grant.expires_at)?;
    Ok(expiry)
}

impl State {
    pub(super) fn client_status(&self, context: &Context<'_>) -> Result<Value, HostError> {
        if self.namespace.mode != Mode::Hosted {
            return Err(unavailable());
        }
        let current = self.clients.get(&context.identity.slot()?);
        let mut status = json!({
            "device":context.identity.device().as_str(),
            "policy":current.map(Enrollment::details),
            "expired":current.is_some_and(|policy| context.now >= policy.expires_at),
            "live_authorization_required":true
        });
        let proposals = self
            .clients
            .values()
            .filter(|policy| context.now < policy.expires_at)
            .flat_map(|policy| policy.proposed_to(context))
            .collect::<Result<Vec<_>, _>>()?;
        if !proposals.is_empty() {
            status["proposals"] = json!(proposals);
        }
        Ok(status)
    }

    /// The operator granted this exact right, so nothing waits any longer.
    pub(super) fn settle_proposal(&mut self, identity: &Identity, scope: &GrantScope) {
        for policy in self.clients.values_mut() {
            policy
                .proposals
                .retain(|row| &row.target != identity || &row.scope != scope);
        }
    }

    pub(super) fn change_clients(
        &mut self,
        context: &Context<'_>,
        command: &Command,
        next: NonZeroU64,
        binding: ContentDigest,
        projects: &[project::Project],
    ) -> Result<mutations::Outcome, HostError> {
        if self.namespace.mode != Mode::Hosted {
            return Err(unavailable());
        }
        let (details, deadline) = match command {
            Command::Status => return Err(unavailable()),
            Command::Share {
                spaces,
                project_records,
                expires_at,
                view,
                save,
                forget,
                select,
                revoke,
                manage_shared,
                grant: grants_rights,
            } => {
                let grant = context.send.ok_or(HostError::Revoked)?;
                if project_records.len() != projects.len() {
                    return Err(unavailable());
                }
                let expires_at = share_expiry(context, expires_at.as_deref())?;
                let mut spaces = spaces.clone();
                spaces.sort_unstable();
                let enrollment = Enrollment {
                    identity: context.identity.clone(),
                    revision: next,
                    epoch: context.source_epoch.ok_or(HostError::Revoked)?,
                    grant_revision: grant.revision,
                    grant_expiry: grant.expires_at,
                    binding,
                    expires_at,
                    spaces,
                    projects: projects.to_vec(),
                    access: AssistantMemoryAccess {
                        view: *view,
                        save: *save,
                        forget: *forget,
                        select: *select,
                        revoke: *revoke,
                    },
                    manage_shared: *manage_shared,
                    grant: *grants_rights,
                    proposals: Vec::new(),
                    retired: Vec::new(),
                };
                if !enrollment.permitted_sources(self) {
                    return Err(unavailable());
                }
                // A new membership must never inherit the old key's policy. A
                // policy of an earlier coordinator epoch can never work again.
                self.clients.retain(|_, row| {
                    context.now < row.expires_at
                        && Some(row.epoch) == context.source_epoch
                        && !row.identity.same_device(&context.identity)
                });
                if self.clients.len() >= MAX_CLIENTS {
                    return Err(unavailable());
                }
                // The same holds for what waited under an older membership.
                self.drop_waiting(|identity| {
                    identity.same_device(&context.identity) && identity != &context.identity
                });
                let details = enrollment.details();
                self.clients.insert(context.identity.slot()?, enrollment);
                (details, expires_at)
            }
            Command::Unproject(selector) => {
                let target = selector.checked()?;
                let key = context.identity.slot()?;
                let enrollment = self.clients.get_mut(&key).ok_or_else(unavailable)?;
                let index = enrollment
                    .projects
                    .iter()
                    .position(|project| project.selector == target)
                    .ok_or_else(unavailable)?;
                enrollment.projects.remove(index);
                enrollment.revision = next;
                let disabled = enrollment.projects.is_empty() && enrollment.spaces.is_empty();
                if disabled {
                    self.clients.remove(&key);
                    self.drop_waiting(|identity| identity.same_device(&context.identity));
                }
                (
                    json!({"withdrawn":target,"disabled":disabled,"other_grants_unchanged":true}),
                    Timestamp::MAX,
                )
            }
            Command::Revoke => {
                let before = self.clients.len();
                self.clients
                    .retain(|_, row| !row.identity.same_device(&context.identity));
                if self.clients.len() == before {
                    return Err(unavailable());
                }
                self.drop_waiting(|identity| identity.same_device(&context.identity));
                (
                    json!({"revoked":true,"other_grants_unchanged":true}),
                    Timestamp::MAX,
                )
            }
        };
        Ok(mutations::Outcome {
            details,
            deadline,
            record_revision: None,
        })
    }
}
