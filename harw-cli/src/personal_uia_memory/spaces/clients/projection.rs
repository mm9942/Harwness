//! Search is metadata only. Opening a fact is a second, exact request with
//! its own content permission and the same underlying source read grant.

use super::*;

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
            .grant(&context.identity, &scope, context.now)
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

    fn overview(
        &self,
        state: &State,
        context: &Context<'_>,
        deadline: &mut Timestamp,
    ) -> Result<ResultView, HostError> {
        let profile = state.profiles.get(&context.identity.slot()?);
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
                .grant(
                    &context.identity,
                    &GrantScope::record(right, selector),
                    context.now,
                )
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
    ) -> Result<ResultView, HostError> {
        if !self.access.admits(action) {
            return Err(HostError::Revoked);
        }
        match action {
            Request::Overview => self.overview(state, context, deadline),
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
