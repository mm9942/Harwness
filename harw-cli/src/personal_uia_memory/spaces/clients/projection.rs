//! Search is metadata only. Opening a fact is a second, exact request with
//! its own content permission and the same underlying source read grant.

use harw_protocol::uia::{
    AssistantMemoryDisclosure, AssistantMemoryNarrowing, AssistantMemoryPreset,
    AssistantMemoryProcessor, AssistantMemoryProfileSource, AssistantMemoryProfileView,
    AssistantMemoryRetention, AssistantMemorySourceKind, AssistantMemorySourceResidence,
    AssistantMemoryTranscript, AssistantPolicyStatus, AssistantTranscriptResidence,
};
use harw_session_host::uia_catalog::PersonalUiaCatalog;

use super::*;
use crate::{
    personal_uia_policy::{self, EffectivePolicy},
    personal_uia_provision::{STORE, open_private},
    session_serve_remote::remote_state_dir,
};

pub(super) fn catalog_at(remote: &Path) -> Result<PersonalUiaCatalog, HostError> {
    let root = open_private(&remote.join(STORE))?;
    let directory = super::super::super::storage::open_private_child(&root, "catalog")?;
    PersonalUiaCatalog::from_directory(directory)
}

/// The owner's policy for this record. The caller of a visit already holds
/// the catalog lock, so this takes none. Every failure is unknown.
fn owner_policy(context: &Context<'_>) -> Option<EffectivePolicy> {
    let context = &context.installed().ok()?;
    let catalog = catalog_at(&remote_state_dir(context.home).ok()?).ok()?;
    // Another active profile has a catalog of its own, where an absent policy
    // says nothing about this assistant.
    let record = catalog.read(&context.catalog.instance).ok()??;
    (&record == context.catalog).then(|| personal_uia_policy::current(&catalog, &record))
}

/// Retention of the own memory spaces, and whether preferences are learned.
fn policy_terms(policy: Option<EffectivePolicy>) -> (AssistantMemoryRetention, Option<bool>) {
    let Some(policy) = policy.filter(|row| row.status != AssistantPolicyStatus::Unreadable) else {
        return (AssistantMemoryRetention::Unknown, None);
    };
    let days = policy
        .stored
        .as_ref()
        .and_then(|row| row.settings.retention.memory_days);
    let retention = days.map_or(AssistantMemoryRetention::UntilDeleted, |days| {
        AssistantMemoryRetention::Days { days }
    });
    (retention, Some(policy.captures_memory()))
}

impl Enrollment {
    pub(super) fn write_expiry(
        &self,
        state: &State,
        context: &Context<'_>,
        space: &str,
    ) -> Option<Timestamp> {
        if !self.includes(space) {
            return None;
        }
        let scope = GrantScope {
            right: Right::Write,
            space: space.into(),
            fact: None,
            destination: None,
        };
        state
            .grant(context, &scope)
            .ok()
            .map(|grant| grant.expires_at)
    }

    pub(super) fn covers_profile(&self, profile: Option<&model::Profile>) -> bool {
        profile.is_none_or(|profile| {
            profile
                .read
                .iter()
                .chain(profile.write.iter())
                .all(|space| self.includes(space))
        })
    }

    /// Whether the device selected a space that this approval does not show.
    /// The reply says only that, never a name or a count.
    pub(super) fn hides_selection(
        &self,
        state: &State,
        context: &Context<'_>,
        action: &Request,
    ) -> bool {
        let hidden = |space: &str| {
            !self.includes(space) && self.projects.iter().all(|row| row.selector.space != space)
        };
        matches!(
            action,
            Request::Profile {
                action: ProfileRequest::Inspect
            }
        ) && state.profile(&context.identity).is_ok_and(|profile| {
            profile
                .read
                .iter()
                .chain(&profile.write)
                .any(|space| hidden(space.as_str()))
        })
    }

    /// Spaces of this approval, the same ones for overview and profile.
    fn source_rows(
        &self,
        state: &State,
        context: &Context<'_>,
        deadline: &mut Timestamp,
    ) -> Result<Vec<AssistantMemorySource>, HostError> {
        let mut sources = Vec::with_capacity(self.spaces.len());
        for name in &self.spaces {
            let space = state
                .spaces
                .get(name)
                .filter(|s| s.external.is_none())
                .ok_or_else(unavailable)?;
            let permission = self.write_expiry(state, context, name);
            if let Some(expires_at) = permission {
                *deadline = (*deadline).min(expires_at);
            }
            sources.push(AssistantMemorySource {
                space: name.clone(),
                shared: space.shared,
                project: false,
                online: space.online,
                writable: permission.is_some(),
            });
        }
        for project in &self.projects {
            let name = &project.selector.space;
            if !sources.iter().any(|source| &source.space == name) {
                sources.push(AssistantMemorySource {
                    space: name.clone(),
                    shared: false,
                    project: true,
                    online: true,
                    writable: false,
                });
            }
        }
        Ok(sources)
    }

    /// The canonical conversation as it is now. A pin and its revision belong
    /// to this device alone, so nothing here tells of another one.
    fn profile_view(
        &self,
        state: &State,
        context: &Context<'_>,
        deadline: &mut Timestamp,
    ) -> Result<ResultView, HostError> {
        let own = context.installed()?;
        let conversation = profile::Conversation::Canonical;
        let selection = state.profiles.get(&context.identity.slot()?);
        let effective = state.effective(context, conversation)?;
        let rows = self.source_rows(state, context, deadline)?;
        let shown = |space: &str| rows.iter().any(|row| row.space == space);
        let names = |list: &[String]| -> Vec<String> {
            let list = list.iter().filter(|space| shown(space.as_str()));
            list.cloned().collect()
        };
        let narrowed = state
            .pin(&context.identity, conversation)?
            .and_then(|pin| pin.narrowed.as_ref())
            .map(|limit| AssistantMemoryNarrowing {
                read: names(&limit.read),
                write: limit.write.clone().filter(|space| shown(space.as_str())),
            });
        let sources = rows
            .iter()
            .map(|row| AssistantMemoryProfileSource {
                space: row.space.clone(),
                kind: if row.project {
                    AssistantMemorySourceKind::Project
                } else if row.shared {
                    AssistantMemorySourceKind::Shared
                } else {
                    AssistantMemorySourceKind::Personal
                },
                // Only a device-local store can refer to another host.
                residence: AssistantMemorySourceResidence::Host,
                online: row.online,
                writable: row.writable,
                locked: None,
                // The store or the exact project file was read for this reply.
                verified_at: row.online.then_some(context.now),
            })
            .collect();
        let (retention, capture) = policy_terms(owner_policy(context));
        let class = effective.class;
        let view = AssistantMemoryProfileView {
            preset: effective.preset,
            class,
            revision: effective.revision,
            pinned: effective.pinned,
            automatic_recall: effective.automatic_recall,
            automatic_recall_available: profile::AUTOMATIC_RECALL,
            narrowed,
            selection_revision: selection.map_or(0, |row| row.revision.get()),
            read: names(&effective.read),
            write: effective.write.filter(|space| shown(space.as_str())),
            sources,
            runtime_node: own.catalog.coordinator_node.as_str().to_owned(),
            processor: own.catalog.model_route.as_ref().and_then(|route| {
                // The host does not know where this endpoint runs its model.
                AssistantMemoryProcessor::shown(route.provider.as_str(), route.model.as_str(), None)
            }),
            transcript: AssistantMemoryTranscript {
                residence: AssistantTranscriptResidence::Host,
                synced: true,
            },
            disclosure: AssistantMemoryDisclosure::PerApproval,
            retention,
            capture,
            allowed_presets: AssistantMemoryPreset::ALL
                .into_iter()
                .filter(|preset| preset.allowed_for(class))
                .collect(),
            can_change: self.access.select && self.covers_profile(selection),
        };
        Ok(ResultView::Profile {
            profile: Box::new(view),
        })
    }

    fn overview(
        &self,
        state: &State,
        context: &Context<'_>,
        deadline: &mut Timestamp,
    ) -> Result<ResultView, HostError> {
        let profile = state.profiles.get(&context.identity.slot()?);
        let sources = self.source_rows(state, context, deadline)?;
        let read = profile
            .into_iter()
            .flat_map(|row| row.read.iter())
            .filter(|space| sources.iter().any(|source| source.space == **space))
            .cloned()
            .collect();
        Ok(ResultView::Overview {
            sources,
            revision: profile.map_or(0, |row| row.revision.get()),
            can_select: self.access.select && self.covers_profile(profile),
            read,
            write: profile
                .and_then(|row| row.write.clone())
                .filter(|space| self.includes(space)),
        })
    }

    pub(super) fn row(
        &self,
        state: &State,
        context: &Context<'_>,
        selector: &RecordSelector,
        deadline: &mut Timestamp,
    ) -> Result<AssistantMemoryRow, HostError> {
        let project = self.access.view && self.projects.iter().any(|pin| pin.selector == *selector);
        if !(project || self.includes(&selector.space))
            || state.online(&selector.space)?.external.is_some() != project
        {
            return Err(unavailable());
        }
        let (record, value, read, mut until) = state.read_right(context, selector)?;
        if !value.origins.is_empty() {
            return Err(unavailable());
        }
        let write = self.write_expiry(state, context, &selector.space);
        let can_save = self.access.save
            && write.is_some()
            && state.profile(&context.identity)?.write.as_ref() == Some(&selector.space);
        if can_save && let Some(expiry) = write {
            until = until.min(expiry);
        }
        // A revocable disclosure approval is not evidence that the route or
        // provider is currently available. Resolve neither for administration.
        let mut grant_revision = |right| {
            if project {
                return None;
            }
            let grant = state
                .grant(context, &GrantScope::record(right, selector))
                .ok()?;
            if grant.read_revision != Some(read.revision) || grant.disclosure.is_none() {
                return None;
            }
            until = until.min(grant.expires_at);
            Some(grant.revision.get())
        };
        let inference_revision = grant_revision(Right::Inference);
        let outreach_revision = grant_revision(Right::Outreach);
        *deadline = (*deadline).min(until);
        Ok(AssistantMemoryRow {
            space: selector.space.clone(),
            fact: selector.fact.clone(),
            project,
            revision: record.revision.get(),
            updated: record.updated,
            can_save,
            read_revision: read.revision.get(),
            inference_revision,
            outreach_revision,
            inference: inference_revision.is_some(),
            outreach: outreach_revision.is_some(),
        })
    }

    fn search(
        &self,
        state: &State,
        context: &Context<'_>,
        query: &str,
        offset: u16,
        deadline: &mut Timestamp,
    ) -> Result<ResultView, HostError> {
        let query = query.trim().to_ascii_lowercase();
        let mut rows = Vec::with_capacity(ASSISTANT_MEMORY_PAGE);
        let mut skip = usize::from(offset);
        let mut candidates = Vec::new();
        for name in &self.spaces {
            let Ok(space) = state.online(name) else {
                continue;
            };
            candidates.extend(space.records.keys().map(|fact| RecordSelector {
                space: name.clone(),
                fact: fact.clone(),
            }));
        }
        // Never enumerate a project's directory or even its other mounts.
        candidates.extend(self.projects.iter().map(|pin| pin.selector.clone()));
        candidates.sort_unstable();
        for selector in candidates {
            if !selector.space.contains(&query) && !selector.fact.contains(&query) {
                continue;
            }
            let mut until = *deadline;
            let Ok(row) = self.row(state, context, &selector, &mut until) else {
                continue;
            };
            if skip != 0 {
                skip -= 1;
                continue;
            }
            *deadline = until;
            if rows.len() == ASSISTANT_MEMORY_PAGE {
                let next =
                    u16::try_from(usize::from(offset) + rows.len()).map_err(|_| unavailable())?;
                return Ok(ResultView::Records {
                    rows,
                    next_offset: Some(next),
                });
            }
            rows.push(row);
        }
        Ok(ResultView::Records {
            rows,
            next_offset: None,
        })
    }

    pub(super) fn project(
        &self,
        state: &State,
        context: &Context<'_>,
        action: &Request,
        deadline: &mut Timestamp,
        review: &mut candidates::ReviewGuard<'_>,
    ) -> Result<ResultView, HostError> {
        if !self.access.admits(action) {
            return Err(HostError::Revoked);
        }
        match action {
            Request::Overview => self.overview(state, context, deadline),
            Request::Profile {
                action: ProfileRequest::Inspect,
            } => self.profile_view(state, context, deadline),
            Request::Settings { action } => self.view_settings(state, context, action, deadline),
            Request::Candidates { action } => {
                self.view_candidates(state, context, action, deadline, review)
            }
            Request::Search { query, offset } => {
                self.search(state, context, query, *offset, deadline)
            }
            Request::Get { space, fact } => {
                let selector = RecordSelector {
                    space: space.clone(),
                    fact: fact.clone(),
                };
                let row = self.row(state, context, &selector, deadline)?;
                if Timestamp::now() >= *deadline {
                    return Err(HostError::Revoked);
                }
                let text = state.open_body(context, &selector)?;
                if text.len() > harw_protocol::uia::ASSISTANT_MEMORY_BYTES {
                    return Err(unavailable());
                }
                Ok(ResultView::Record {
                    row,
                    text: text.as_str().to_owned(),
                })
            }
            _ => Err(unavailable()),
        }
    }
}
