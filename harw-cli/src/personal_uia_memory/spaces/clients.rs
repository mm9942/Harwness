//! Explicit enrollment for a single authenticated Owner device. The channel
//! sees hosted direct user facts and individually approved read-only project
//! projections. Sensitive destinations still require independent grants.

mod mutation;
mod project;
mod projection;
mod provider;
#[cfg(test)]
mod tests;

use harw_protocol::uia::{
    ASSISTANT_MEMORY_PAGE, AssistantMemoryAccess, AssistantMemoryAction as Request,
    AssistantMemoryReply, AssistantMemoryRequest, AssistantMemoryResult as ResultView,
    AssistantMemoryRight, AssistantMemoryRow, AssistantMemorySource,
};

use super::*;

pub(crate) use provider::install_memory;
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
        /// Absoluter RFC-3339-Ablauf in höchstens 24 Stunden.
        #[arg(long)]
        expires_at: String,
        /// Einzelne, zum Lesen freigegebene Fakten anzeigen.
        #[arg(long)]
        view: bool,
        /// Unter bestehendem Schreibrecht im ausgewählten Speicher speichern.
        #[arg(long)]
        save: bool,
        /// Freigegebene Fakten und ihre abhängigen Ableitungen vergessen.
        #[arg(long)]
        forget: bool,
        /// Lesequellen und höchstens ein Schreibziel innerhalb der Freigabe auswählen.
        #[arg(long)]
        select: bool,
        /// Eigene Lese-, Inferenz- und Kontaktfreigaben einzeln zurückziehen.
        #[arg(long)]
        revoke: bool,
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
        1 + self.projects.len()
    }

    pub(super) fn valid(&self, state: &State, slot: &str) -> bool {
        self.identity.slot().is_ok_and(|actual| actual == slot)
            && self.revision.get() <= state.revision
            && self.expires_at <= self.grant_expiry
            && self.permitted_sources(state)
    }

    fn includes(&self, space: &str) -> bool {
        self.spaces.iter().any(|name| name == space)
    }

    fn details(&self) -> Value {
        json!({
            "sharing_revision":self.revision, "grant_revision":self.grant_revision,
            "epoch":self.epoch, "expires_at":self.expires_at, "spaces":self.spaces,
            "access":self.access, "metadata":true, "external_sources":!self.projects.is_empty(),
            "project_records":self.projects, "project_writes":false,
            "disclosure_grants":false, "automatic_sync":false,
        })
    }
}

impl State {
    pub(super) fn client_status(&self, context: &Context<'_>) -> Result<Value, HostError> {
        if self.namespace.mode != Mode::Hosted {
            return Err(unavailable());
        }
        let current = self.clients.get(&context.identity.slot()?);
        Ok(json!({
            "device":context.member.device.as_str(),
            "policy":current.map(Enrollment::details),
            "expired":current.is_some_and(|policy| context.now >= policy.expires_at),
            "live_authorization_required":true
        }))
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
            } => {
                let grant = context.send.ok_or(HostError::Revoked)?;
                if project_records.len() != projects.len() {
                    return Err(unavailable());
                }
                let expires_at = expires_at.parse::<Timestamp>().map_err(|_| unavailable())?;
                super::super::check_expiry(context.now, expires_at, grant.expires_at)?;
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
                };
                if !enrollment.permitted_sources(self) {
                    return Err(unavailable());
                }
                // A new membership must never inherit the old key's policy.
                self.clients.retain(|_, row| {
                    context.now < row.expires_at && !row.identity.same_device(&context.identity)
                });
                if self.clients.len() >= MAX_CLIENTS {
                    return Err(unavailable());
                }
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
