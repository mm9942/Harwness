//! The concrete Native adapter for one reviewed page on the retained owner
//! worker. This is not a new identity, permission, tariff or runtime service.
use std::{path::Path, sync::Arc};

use harw_app_adapter::{Error, private_job::Digest};
use harw_app_adapter_host::{Admission, Cost, Principal, VerifiedOutput};
use harw_config::{ResolvedConfig, app_models::AppModelBindings};
use harw_core::ModelRequest;
use harw_provider_http::SecretResolver;
use harw_types::cancel::CancelToken;

use super::{
    PreparedTranslation,
    route::{self, ExactRoute},
    tariff::ReviewedTariff,
};
use crate::{
    execution::{
        owner::{
            Assignment,
            managed::{JobRef, Native, ReservedInvocation},
        },
        settlement::Opened,
    },
    page::LivePage,
};

/// The authenticated owner retains these capabilities independently of the
/// route. None may read trust from application data or provider catalog hints.
pub trait Owner {
    type Caller;
    type Grant;
    fn now(&self) -> u64;
    fn bind(&mut self, caller: &Self::Caller) -> Result<(Principal, JobRef, Cost), Error>;
    fn authorize(
        &mut self,
        caller: &Self::Caller,
        grant: &Self::Grant,
        assignment: &Assignment<'_>,
    ) -> Result<Admission, Error>;
    fn current(&self, assignment: &Assignment<'_>) -> Result<u64, Error>;
    /// Capture the exact current grant/claim/account/route/model/tariff fence. It
    /// must immediately fail on revocation and must never re-enter job/SQL.
    fn fence(
        &self,
        assignment: &Assignment<'_>,
    ) -> Result<Arc<dyn Fn() -> bool + Send + Sync>, Error>;
    /// The exact independent owner-reviewed tariff commitment. Do not derive
    /// it from a catalog price or from the Invocation's supplied object.
    fn tariff_commitment(&self, assignment: &Assignment<'_>) -> Result<Digest, Error>;
    fn input_bound(&self, request: &ModelRequest) -> Option<u64>;
}

/// Supplied only by the retained native owner, not deserialized from a client.
/// The runtime belongs to its worker lane; never run it on the ingress runtime.
pub struct Invocation<'a> {
    pub runtime: &'a tokio::runtime::Runtime,
    pub live: &'a LivePage<'a>,
    pub approved: Digest,
    pub route: &'a ExactRoute,
    pub config: &'a ResolvedConfig,
    pub bindings: &'a AppModelBindings,
    pub home: &'a Path,
    pub resolver: Option<&'a dyn SecretResolver>,
    pub account_scope: Option<&'a str>,
    pub output_tokens: u32,
    pub batch_id: u64,
    pub tariff: &'a ReviewedTariff,
    pub stop: CancelToken,
}

pub struct RouteNative<'a, O> {
    owner: &'a mut O,
    request: Invocation<'a>,
}

impl<'a, O: Owner> RouteNative<'a, O> {
    pub fn new(owner: &'a mut O, request: Invocation<'a>) -> Self {
        Self { owner, request }
    }

    fn early(&self, task: &Assignment<'_>) -> Result<(), Error> {
        let r = &self.request;
        if r.batch_id == 0
            || r.output_tokens == 0
            || r.stop.is_cancelled()
            || tokio::runtime::Handle::try_current().is_ok()
            || !r.route.matches(task)
        {
            return Err(Error::Denied);
        }
        let fresh = ExactRoute::resolve(
            r.config,
            r.bindings,
            r.route.stamps.account,
            r.account_scope,
        )
        .map_err(|_| Error::Denied)?;
        if fresh.stamps != r.route.stamps {
            return Err(Error::Stale);
        }
        let now = self.owner.current(task)?;
        if self.owner.tariff_commitment(task)? != r.tariff.commitment() {
            return Err(Error::Revoked);
        }
        let a = task.stage.admission;
        r.tariff.check(
            r.route.stamps,
            now,
            a.request.deadline,
            a.ceiling.tokens,
            a.ceiling.micros,
        )?;
        // Validate without encoding model input before any reservation.
        PreparedTranslation::check(task.stage, r.live, r.approved, now)
            .map_err(|_| Error::Denied)?;
        Ok(())
    }
}

impl<O: Owner> Native for RouteNative<'_, O> {
    type Caller = O::Caller;
    type Grant = O::Grant;

    fn now(&self) -> u64 {
        self.owner.now()
    }

    fn bind(&mut self, caller: &Self::Caller) -> Result<(Principal, JobRef, Cost), Error> {
        self.owner.bind(caller)
    }

    fn authorize(
        &mut self,
        caller: &Self::Caller,
        grant: &Self::Grant,
        task: &Assignment<'_>,
    ) -> Result<Admission, Error> {
        let admitted = self.owner.authorize(caller, grant, task)?;
        if &admitted != task.stage.admission {
            return Err(Error::Denied);
        }
        self.early(task)?;
        Ok(admitted)
    }

    fn current(&self, task: &Assignment<'_>) -> Result<u64, Error> {
        if self.request.stop.is_cancelled()
            || !self.request.route.matches(task)
            || task.stage.review_commitment().ok() != Some(self.request.approved)
            || self.owner.tariff_commitment(task)? != self.request.tariff.commitment()
        {
            return Err(Error::Revoked);
        }
        self.owner.current(task)
    }

    fn invoke_once(
        &mut self,
        task: &Assignment<'_>,
        permit: &ReservedInvocation<'_, '_>,
    ) -> Result<(VerifiedOutput, Opened), Error> {
        self.early(task)?;
        let owner = &*self.owner;
        let r = &self.request;
        let fence = owner.fence(task)?;
        if !fence() {
            return Err(Error::Revoked);
        }
        let candidate = r
            .runtime
            .block_on(route::invoke(
                task,
                permit,
                r.live,
                r.approved,
                r.route,
                r.config,
                r.bindings,
                r.home,
                r.resolver,
                r.account_scope,
                r.output_tokens,
                |request| owner.input_bound(request),
                Arc::clone(&fence),
                || owner.now(),
                r.stop.clone(),
            ))
            // Managed records unknown and fences the entire hold after any
            // failed return; do not reconstruct an outcome from partial data.
            .map_err(|_| Error::Unknown)?;
        candidate.verify_for_settlement(
            task,
            r.batch_id,
            || {
                !r.stop.is_cancelled()
                    && fence()
                    && owner.current(task).is_ok()
                    && owner.tariff_commitment(task).ok() == Some(r.tariff.commitment())
            },
            || owner.now(),
            |stamps, usage| r.tariff.charge(*stamps, owner.now(), usage),
        )
    }
}
