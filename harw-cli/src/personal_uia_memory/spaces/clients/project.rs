//! A project approval describes a single already mounted, readable version.
//! Store only its identity. Search and overview never open the fact body.
//! Changing local selection, trust, placement or grants requires new approval.

use harw_memory::{FactScope, routing::federation::MAX_SELECTION};

use super::*;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct Project {
    pub(super) selector: RecordSelector,
    project_key: String,
    placement: ContentDigest,
    profile_revision: NonZeroU64,
    read_revision: NonZeroU64,
    record_revision: NonZeroU64,
    digest: ContentDigest,
    updated: Timestamp,
}

impl Project {
    fn pin(
        state: &State,
        context: &Context<'_>,
        selector: &RecordSelector,
        expiry: Timestamp,
    ) -> Result<Self, HostError> {
        let root = state
            .online(&selector.space)?
            .external
            .as_ref()
            .ok_or_else(unavailable)?;
        let (record, value, read, deadline) = state.read_right(context, selector)?;
        if root.scope() != FactScope::Project
            || !root.owned_by(context)
            || expiry > deadline
            || context.now >= expiry
            || record.updated > context.now
            || !value.origins.is_empty()
        {
            return Err(HostError::Revoked);
        }
        Ok(Self {
            selector: selector.clone(),
            project_key: root.key().ok_or_else(unavailable)?.to_owned(),
            placement: root.project_placement(context, &selector.fact)?,
            profile_revision: state.profile(&context.identity)?.revision,
            read_revision: read.revision,
            record_revision: record.revision,
            digest: value.digest,
            updated: record.updated,
        })
    }

    pub(in super::super) fn current(
        &self,
        state: &State,
        context: &Context<'_>,
        expiry: Timestamp,
    ) -> bool {
        Self::pin(state, context, &self.selector, expiry).is_ok_and(|pin| pin == *self)
    }

    /// Coverage only, never an authorization to read. A retired grant or
    /// changed selection must reveal neither names nor a partial-read signal.
    fn still_selected(&self, state: &State, context: &Context<'_>) -> bool {
        let scope = GrantScope::record(Right::Read, &self.selector);
        let Ok(key) = scope.key(&context.identity) else {
            return false;
        };
        state.profile(&context.identity).is_ok_and(|profile| {
            profile.revision == self.profile_revision && profile.read.contains(&self.selector.space)
        }) && state.grants.get(&key).is_some_and(|grant| {
            grant.scope == scope
                && grant.identity == context.identity
                && grant.revision == self.read_revision
                && grant.record_revision == Some(self.record_revision)
                && grant.expires_at > context.now
                && grant.has_device_grant(context)
        })
    }
}

impl State {
    pub(in super::super) fn review_projects(
        &self,
        context: &Context<'_>,
        command: &Command,
    ) -> Result<Vec<Project>, HostError> {
        let Command::Share {
            project_records,
            expires_at,
            view,
            ..
        } = command
        else {
            return Ok(Vec::new());
        };
        if project_records.is_empty() {
            return Ok(Vec::new());
        }
        if self.namespace.mode != Mode::Hosted || !*view || project_records.len() > MAX_SELECTION {
            return Err(unavailable());
        }
        let expiry = share_expiry(context, expires_at.as_deref())?;
        let mut selectors =
            RecordSelector::selection(&project_records.join(",")).ok_or_else(unavailable)?;
        if selectors.len() != project_records.len() {
            return Err(unavailable());
        }
        selectors.sort_unstable();
        selectors
            .iter()
            .map(|selector| {
                if expires_at.is_none()
                    && self
                        .read_right(context, selector)
                        .is_ok_and(|(_, _, _, deadline)| expiry > deadline)
                {
                    return Err(HostError::Denied(mutations::READ_ENDS_FIRST.into()));
                }
                let pin = Project::pin(self, context, selector, expiry)?;
                // Verify the exact mounted version on both preview and confirmation.
                // Neither the report nor the enrollment holds any of the text.
                let body = self.open_body(context, selector)?;
                if body.len() > harw_protocol::uia::ASSISTANT_MEMORY_BYTES
                    || !pin.current(self, context, expiry)
                {
                    return Err(HostError::Revoked);
                }
                Ok(pin)
            })
            .collect()
    }
}

impl Enrollment {
    /// Structural only. Withdrawal, replacement and deletion of a dependency
    /// must still commit while the old enrollment is present in the store.
    pub(super) fn valid_projects(&self, state: &State) -> bool {
        self.projects.is_empty()
            || (self.access.view
                && self.projects.len() <= MAX_SELECTION
                && self
                    .projects
                    .windows(2)
                    .all(|pair| pair[0].selector < pair[1].selector)
                && self.projects.iter().all(|project| {
                    project.selector.valid()
                        && !self.includes(&project.selector.space)
                        && state
                            .spaces
                            .get(&project.selector.space)
                            .and_then(|space| space.external.as_ref())
                            .is_some_and(|root| root.key() == Some(project.project_key.as_str()))
                }))
    }

    /// Reduce this request's working copy to current, exact project labels.
    /// No client mutation is ever authorized by a project approval.
    pub(super) fn narrow_projects(
        &mut self,
        state: &State,
        context: &Context<'_>,
        action: &Request,
    ) -> bool {
        let expiry = self.expires_at;
        let listing = matches!(
            action,
            Request::Overview
                | Request::Search { .. }
                | Request::Profile {
                    action: ProfileRequest::Inspect
                }
        );
        let mut partial = listing
            && state.profile(&context.identity).is_ok_and(|profile| {
                profile
                    .read
                    .iter()
                    .any(|name| self.includes(name) && state.online(name).is_err())
            });
        self.projects.retain(|project| {
            let selected = match action {
                _ if listing => true,
                Request::Get { space, fact } => {
                    space == &project.selector.space && fact == &project.selector.fact
                }
                _ => false,
            };
            let current = selected && project.current(state, context, expiry);
            if listing && !current && project.still_selected(state, context) {
                partial = true;
            }
            current
        });
        partial
    }
}
