//! Explicit ephemeral model use. Preview touches only local commitments.
//! The durable one-use receipt precedes both retrieval and provider dispatch.
//! Never persist the prompt, received evidence or a derived answer here.

use std::sync::Arc;

use harw_protocol::internal_probe::memory::MemoryPage;

use super::*;

enum Decision {
    Report(Value),
    Dispatch(Selection),
}

impl Access {
    pub(in super::super) fn ask(
        &self,
        runtime: &Runtime,
        args: &SpaceArgs,
        names: &[String],
        processor: &Processor,
        expires_at: &str,
        question: &str,
    ) -> Result<Value, String> {
        let id = args
            .mutation_id
            .as_deref()
            .filter(|v| valid_fact_name(v))
            .ok_or(ERROR)?;
        let route = Arc::new(processor.resolve(&self.home)?.ok_or(ERROR)?);
        if !valid_fact_body(question) {
            return Err(ERROR.into());
        }
        let decision = self.local(args.confirm.is_some(), |context, state, store, check| {
            let input = ContentDigest::of(question.as_bytes());
            let key = digest(&("uia-space-mutation/v1", &state.namespace, id))?.to_string();
            let request = digest(&(
                "uia-remote-ask/v1",
                &state.namespace,
                id,
                &args.action,
                input,
            ))?;
            if let Some(receipt) = state.receipts.get(&key) {
                if receipt.request != request
                    || args
                        .confirm
                        .as_ref()
                        .is_some_and(|t| t != &receipt.confirmation)
                {
                    return Err(HostError::Revoked);
                }
                return Ok(Decision::Report(
                    json!({"state":"replayed", "mutation_id":id,
                    "reserved_revision":receipt.revision,"sent_again":false,"answer_cached":false}),
                ));
            }
            if !state.make_room(1, false) {
                return Err(unavailable());
            }
            let rows = state.selected(context, names, Some(&route.destination))?;
            let deadline = rows
                .iter()
                .map(|(_, r)| r.expires_at)
                .min()
                .ok_or_else(unavailable)?;
            let expiry = expires_at.parse().map_err(|_| unavailable())?;
            check_expiry(context.now, expiry, deadline)?;
            let confirmation = digest(&(
                "uia-remote-model/v1",
                request,
                store.head(),
                state.revision,
                &rows,
                &route.destination,
                inference::RULES,
            ))?
            .to_string();
            let Some(token) = &args.confirm else {
                return Ok(Decision::Report(json!({
                    "state":"preview", "mutation_id":id, "question_digest":input,
                    "sources":rows, "processor":route.destination,
                    "provider_retention_possible":processor.allow_api, "expires_at":expiry,
                    "query_sent_to_source":false,"automatic_sync":false,
                    "history":false,"cache":false,"tools":false,"confirmation":confirmation,
                })));
            };
            if token != &confirmation {
                return Err(HostError::Denied(INVALID_CONFIRMATION.into()));
            }
            let revision = state
                .revision
                .checked_add(1)
                .and_then(NonZeroU64::new)
                .ok_or_else(unavailable)?;
            state.revision = revision.get();
            state.previous = store.head();
            state.receipts.insert(
                key,
                model::Receipt {
                    request,
                    confirmation,
                    revision,
                    record_revision: None,
                },
            );
            store.commit(state, expiry, || {
                check()?;
                if !route.current(&self.home) {
                    return Err(HostError::Revoked);
                }
                Ok(())
            })?;
            Ok(Decision::Dispatch(Selection::new(
                self,
                state,
                rows,
                Some(route.destination.clone()),
                expiry,
            )))
        })?;
        let selection = match decision {
            Decision::Report(value) => return Ok(value),
            Decision::Dispatch(selection) => selection,
        };
        let pool = Pool::open(runtime, selection)?;
        let pages = runtime.block_on(pool.fetch(Operation::Read));
        let evidence = evidence(pool.selection(), pages)?;
        let payload = Zeroizing::new(
            serde_json::to_string(&json!({
                "question":question,"evidence":evidence,
            }))
            .map_err(|_| ERROR)?,
        );
        let gate = Arc::new(Gate {
            pool,
            route: route.clone(),
            network: runtime.handle().clone(),
        });
        let admission = gate.clone();
        let text = route.infer(
            &self.home,
            &payload,
            false,
            Arc::new(move || admission.current()),
        )?;
        if !gate.current() {
            return Err(ERROR.into());
        }
        Ok(
            json!({"state":"answered","mutation_id":id,"sources":names,"processor":route.destination,
            "answer":text.as_str(),"history":false,"cache":false,"automatic_sync":false}),
        )
    }
}

/// One missing page fails the whole question.
pub(super) fn evidence(
    selection: &Selection,
    pages: Vec<Option<MemoryPage>>,
) -> Result<Vec<Value>, String> {
    let mut evidence = Vec::new();
    for ((alias, row), page) in selection.rows.iter().zip(pages) {
        let body = page.and_then(|page| page.text).ok_or(ERROR)?;
        // Local labels and versioned provenance, no bearer identifiers,
        // account, keys, remote address, thread or surrounding transcript.
        evidence.push(json!({"source":alias,"revision":row.ticket.record_revision,
            "updated":row.ticket.updated,"text":body}));
    }
    Ok(evidence)
}

pub(super) struct Gate {
    pub(super) pool: Arc<Pool>,
    pub(super) route: Arc<inference::Resolved>,
    pub(super) network: tokio::runtime::Handle,
}

impl Gate {
    /// The synchronous processor admission hook can run on a Tokio thread.
    /// The network pool runs independently of the model runtime. Never nest
    /// runtimes, wait on a remote peer under a storage lock or cache a pass.
    pub(super) fn current(&self) -> bool {
        let local =
            || self.route.current(&self.pool.selection().access.home) && self.pool.current();
        if !local() {
            return false;
        }
        let pool = self.pool.clone();
        let handle = self.network.clone();
        let rechecked = std::thread::Builder::new()
            .name("uia-source-recheck".to_owned())
            .spawn(move || {
                handle
                    .block_on(pool.fetch(Operation::Recheck))
                    .iter()
                    .all(Option::is_some)
            })
            .ok()
            .and_then(|task| task.join().ok())
            .unwrap_or(false);
        rechecked && local()
    }
}
