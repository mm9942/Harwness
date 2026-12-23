//! Remote part of a local question. It knows only the names of the sources and
//! the processor, never the question, a local record or a previous exchange.
//! The caller has already reserved the question when it fetches here.

use std::sync::Arc;

use harw_runtime::model::PersonalWorkAdmission;

use super::{
    ask::{Gate, evidence},
    *,
};

/// Sources that the reservation of this question approved.
pub(in crate::personal_uia_memory::spaces) struct Approved(Selection);

/// Keep this on the thread that fetched. The admission check can run on a
/// worker of another runtime, where dropping this one would panic.
pub(in crate::personal_uia_memory::spaces) struct Fetched {
    evidence: Vec<Value>,
    gate: Arc<Gate>,
    _runtime: Runtime,
}

impl State {
    pub(in crate::personal_uia_memory::spaces) fn approved_sources(
        &self,
        context: &Context<'_>,
        names: &[String],
        processor: &Destination,
    ) -> Result<Vec<RemoteSource>, HostError> {
        self.selected(context, names, Some(processor))?
            .into_iter()
            .map(|(alias, row)| {
                Ok(RemoteSource {
                    alias,
                    ticket: row.ticket.id()?,
                    revision: row.ticket.record_revision,
                    expires_at: row.expires_at,
                })
            })
            .collect()
    }

    /// Needs the revision that the reservation commits, because every later
    /// check compares it. Contacts no host.
    pub(in crate::personal_uia_memory::spaces) fn approve_sources(
        &self,
        context: &Context<'_>,
        requested: Option<&str>,
        names: &[String],
        processor: &Destination,
        expires_at: Timestamp,
    ) -> Result<Approved, HostError> {
        let rows = self.selected(context, names, Some(processor))?;
        let access = Access::new(
            context.home,
            context.identity.device(),
            requested,
            &harw_home::active_profile_name(context.home),
        );
        Ok(Approved(Selection::new(
            &access,
            self,
            rows,
            Some(processor.clone()),
            expires_at,
        )))
    }
}

impl Approved {
    pub(in crate::personal_uia_memory::spaces) fn fetch(
        self,
        route: Arc<inference::Resolved>,
    ) -> Result<Fetched, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|_| ERROR)?;
        let pool = Pool::open(&runtime, self.0)?;
        let pages = runtime.block_on(pool.fetch(Operation::Read));
        let evidence = evidence(pool.selection(), pages)?;
        let gate = Arc::new(Gate {
            pool,
            route,
            network: runtime.handle().clone(),
        });
        Ok(Fetched {
            evidence,
            gate,
            _runtime: runtime,
        })
    }
}

impl Fetched {
    pub(in crate::personal_uia_memory::spaces) fn evidence(&self) -> &[Value] {
        &self.evidence
    }

    pub(in crate::personal_uia_memory::spaces) fn admission(&self) -> PersonalWorkAdmission {
        let gate = Arc::clone(&self.gate);
        Arc::new(move || gate.current())
    }

    /// Asks every source again. False after any other commit in this store.
    pub(in crate::personal_uia_memory::spaces) fn current(&self) -> bool {
        self.gate.current()
    }
}
