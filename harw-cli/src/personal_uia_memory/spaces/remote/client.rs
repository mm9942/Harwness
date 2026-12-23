//! Device-owned activation and retrieval. The receiving host persists only
//! the approved reference and receipts. Text stays in a bounded projection,
//! with no remote cache, implicit history, listener, tools or write access.

mod ask;
mod mixed;
pub(in crate::personal_uia_memory::spaces) use mixed::{Approved, Fetched};

use std::{collections::BTreeSet, path::PathBuf};

use harw_memory::{
    FactScope,
    learning_gate::looks_like_instruction,
    routing::{MemorySpaceRef, MemoryStorageScope},
};
use harw_protocol::internal_probe::memory::Operation;
use tokio::runtime::Runtime;

use super::super::super::{check_expiry, valid_fact_body};
use super::{
    network::{ERROR, Pool},
    *,
};

pub(super) fn admissible_text(text: &str) -> bool {
    valid_fact_body(text) && !looks_like_instruction(text)
        && !text.chars().any(|ch| matches!(ch,
            '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}'))
}

impl State {
    pub(super) fn attach(
        &mut self,
        context: &Context<'_>,
        alias: &str,
        ticket: Ticket,
        expires_at: &str,
        next: NonZeroU64,
    ) -> Result<Outcome, HostError> {
        let context = &context.installed()?;
        if self.namespace.mode != Mode::Local
            || !context.catalog.is_active()
            || !valid_fact_name(alias)
            || !ticket.valid()
            || !ticket.offer.for_reader(context, &self.namespace)?
            || self.remote.slots() >= MAX_REMOTE
            || self.remote.attached.contains_key(alias)
            || self
                .remote
                .attached
                .values()
                .any(|row| row.ticket == ticket)
        {
            return Err(unavailable());
        }
        let expires_at = expires_at.parse().map_err(|_| unavailable())?;
        check_expiry(context.now, expires_at, ticket.expires_at)?;
        let details = json!({"ticket_id":ticket.id()?, "ticket":ticket, "alias":alias,
            "cache":false, "writes":false, "availability":"unchecked"});
        self.remote.attached.insert(
            alias.to_owned(),
            Attachment {
                revision: next,
                ticket,
                expires_at,
            },
        );
        Ok(Outcome {
            record_revision: Some(next),
            deadline: expires_at,
            details,
        })
    }

    pub(super) fn selected(
        &self,
        context: &Context<'_>,
        names: &[String],
        processor: Option<&Destination>,
    ) -> Result<Vec<(String, Attachment)>, HostError> {
        let context = &context.installed()?;
        if self.namespace.mode != Mode::Local
            || !context.catalog.is_active()
            || !(1..=MAX_SOURCES).contains(&names.len())
            || names.iter().collect::<BTreeSet<_>>().len() != names.len()
        {
            return Err(unavailable());
        }
        names
            .iter()
            .map(|name| {
                let row = self.remote.attached.get(name).ok_or_else(unavailable)?;
                let ticket = &row.ticket;
                if !ticket.valid()
                    || !ticket.offer.for_reader(context, &self.namespace)?
                    || ticket.offer.processor.as_ref() != processor
                    || context.now >= row.expires_at
                    || row.expires_at > ticket.expires_at
                {
                    return Err(HostError::Revoked);
                }
                if let Some(model) = processor {
                    let owner = ticket.source_owner.to_string();
                    let scope = match ticket.kind {
                        Kind::Shared => MemoryStorageScope::Shared,
                        Kind::Project => MemoryStorageScope::LegacyFacts(FactScope::Project),
                        Kind::Profile => MemoryStorageScope::LegacyFacts(FactScope::Global),
                    };
                    model.authorize_mount(
                        MemorySpaceRef {
                            scope,
                            owner: &owner,
                            space: &ticket.selector.space,
                            storage_node: ticket.offer.source.identity.node.as_str(),
                        },
                        ticket.offer.reader.node.as_str(),
                    )?;
                }
                Ok((name.clone(), row.clone()))
            })
            .collect()
    }
}

#[derive(Clone)]
pub(super) struct Access {
    pub(super) home: PathBuf,
    pub(super) profile: String,
    pub(super) device: DeviceId,
    requested: Option<String>,
}

impl Access {
    pub(super) fn new(
        home: &Path,
        device: &DeviceId,
        requested: Option<&str>,
        profile: &str,
    ) -> Self {
        Self {
            home: home.to_owned(),
            profile: profile.to_owned(),
            device: device.clone(),
            requested: requested.map(str::to_owned),
        }
    }

    fn local<T>(
        &self,
        exclusive: bool,
        call: impl FnOnce(
            &Context<'_>,
            &mut State,
            &store::Store<'_>,
            &dyn Fn() -> Result<(), HostError>,
        ) -> Result<T, HostError>,
    ) -> Result<T, String> {
        if harw_home::active_profile_name(&self.home) != self.profile {
            return Err(ERROR.into());
        }
        local::with_live(
            &self.home,
            &self.device,
            self.requested.as_deref(),
            Mode::Local,
            &Action::Sources,
            |context, namespace, _, recheck| {
                let mut store = store::Store::open(context.instance, namespace, exclusive)?;
                let mut state = store.read()?;
                let check = || {
                    if harw_home::active_profile_name(&self.home) != self.profile {
                        return Err(HostError::Revoked);
                    }
                    store.current()?;
                    recheck()
                };
                let result = call(context, &mut state, &store, &check)?;
                check()?;
                Ok(result)
            },
        )
    }

    pub(super) fn owner(&self) -> Result<(ContentDigest, AssistantInstanceId), String> {
        self.local(false, |context, state, _, _| {
            let context = &context.installed()?;
            Ok((
                owner(context, &state.namespace)?,
                context.catalog.instance.instance_id.clone(),
            ))
        })
    }

    pub(super) fn display(
        &self,
        runtime: &Runtime,
        names: &[String],
        query: Option<(&str, u8)>,
    ) -> Result<Value, String> {
        let terms = query
            .map(|(words, _)| {
                words
                    .split_whitespace()
                    .map(str::to_lowercase)
                    .collect::<BTreeSet<_>>()
            })
            .unwrap_or_default();
        if query.is_some_and(|(_, limit)| {
            !(1..=4).contains(&limit)
                || !(1..=12).contains(&terms.len())
                || terms.iter().any(|word| word.len() > 80)
        }) || (query.is_none() && names.len() != 1)
        {
            return Err(ERROR.into());
        }
        let chosen = self.local(false, |context, state, _, _| {
            let rows = state.selected(context, names, None)?;
            Ok(Selection::new(self, state, rows, None, Timestamp::MAX))
        })?;
        let pool = Pool::open(runtime, chosen)?;
        let pages = runtime.block_on(pool.fetch(Operation::Read));
        let current = runtime.block_on(pool.fetch(Operation::Recheck));
        let rows = &pool.selection().rows;
        let mut partial = false;
        let mut hits = Vec::new();
        // Rank only already authorized, fresh hits. A failed source cannot
        // displace any hit, reveal its metadata, or be counted as a miss.
        for (((alias, row), page), fresh) in rows.iter().zip(pages).zip(current) {
            let (Some(text), Some(_)) = (page.and_then(|page| page.text), fresh) else {
                partial = true;
                continue;
            };
            let folded = text.to_lowercase();
            let score = terms
                .iter()
                .filter(|term| folded.contains(term.as_str()))
                .count();
            if query.is_none() || score > 0 {
                let ticket = &row.ticket;
                hits.push((
                    score,
                    json!({
                        "alias":alias, "source":ticket.offer.source.identity.node,
                        "kind":ticket.kind, "selector":ticket.selector, "updated":ticket.updated,
                        "record_revision":ticket.record_revision, "digest":ticket.record_digest,
                        "expires_at":row.expires_at, "matched_terms":score, "text":text,
                    }),
                ));
            }
        }
        hits.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        if !pool.current() {
            return Err(ERROR.into());
        }
        if let Some((_, limit)) = query {
            Ok(json!({
                "coverage":if partial {"partial"} else {"selected_authorized"},
                "more":hits.len() > usize::from(limit),
                "matches":hits.into_iter().take(usize::from(limit)).map(|(_,value)|value).collect::<Vec<_>>(),
                "query_sent":false, "cache":false,
            }))
        } else {
            hits.pop()
                .map(|(_, value)| value)
                .ok_or_else(|| ERROR.to_owned())
        }
    }
}

pub(super) struct Selection {
    pub(super) access: Access,
    pub(super) rows: Vec<(String, Attachment)>,
    revision: u64,
    namespace: Namespace,
    processor: Option<Destination>,
    deadline: Timestamp,
}

impl Selection {
    fn new(
        access: &Access,
        state: &State,
        rows: Vec<(String, Attachment)>,
        processor: Option<Destination>,
        requested: Timestamp,
    ) -> Self {
        let deadline = rows
            .iter()
            .fold(requested, |until, (_, row)| until.min(row.expires_at));
        Self {
            access: access.clone(),
            rows,
            namespace: state.namespace.clone(),
            revision: state.revision,
            processor,
            deadline,
        }
    }

    pub(super) fn current(&self) -> bool {
        Timestamp::now() < self.deadline
            && self
                .access
                .local(false, |context, state, _, _| {
                    if state.revision != self.revision || state.namespace != self.namespace {
                        return Err(HostError::Revoked);
                    }
                    let names = self
                        .rows
                        .iter()
                        .map(|(alias, _)| alias.clone())
                        .collect::<Vec<_>>();
                    let current = state.selected(context, &names, self.processor.as_ref())?;
                    Ok(current == self.rows)
                })
                .unwrap_or(false)
            && Timestamp::now() < self.deadline
    }
}
