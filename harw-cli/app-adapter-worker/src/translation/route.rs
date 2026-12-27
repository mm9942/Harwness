//! Exact Harwness provider route for a previously approved private job.
//! The caller is the retained owner worker, not a wire request or UI.
use std::{collections::BTreeMap, path::Path, sync::{Arc, atomic::{AtomicBool, Ordering}}};
use harw_app_adapter::private_job::Digest;
use harw_config::{ModelRef, ResolvedConfig, app_models::{AppModelBindings, AppModelRole}};
use harw_core::{ConversationHistory, ModelRequest, model::StopReason};
use harw_extension_api::LoadedInstructions;
use harw_provider_http::{ExactRequestAdmission, SecretResolver, build_exact_backend_with_admission};
use harw_types::{ModelId, ProviderId, TokenUsage, cancel::CancelToken};
use harw_protocol::app_adapter::page::PageBatch;
use harw_translation_memory::{Error, Result};
use zeroize::Zeroizing;
use crate::{execution::owner::{Assignment, managed::ReservedInvocation}, page::LivePage};
use super::{PreparedTranslation, INSTRUCTION};

/// Bind named account, effective endpoint, provider and model before review.
/// These commitments contain no raw credentials and confer no authority.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RouteStamps {
    pub account: Digest,
    pub route: Digest,
    pub model: Digest,
    pub resolution: Digest,
}

pub struct ExactRoute {
    target: ModelRef,
    pub stamps: RouteStamps,
}

fn digest<T: serde::Serialize>(domain: &'static str, data: &T) -> Result<Digest> {
    let encoded = Zeroizing::new(serde_json::to_vec(data).map_err(|_| Error::Invalid)?);
    Ok(blake3::derive_key(domain, &encoded))
}

impl ExactRoute {
    /// Account is the independently verified provider-account binding from
    /// owner custody, never a credential or a value supplied by an app.
    pub fn resolve(
        config: &ResolvedConfig, bindings: &AppModelBindings, account: Digest,
        account_scope: Option<&str>,
    ) -> Result<Self> {
        if account == [0; 32] { return Err(Error::Denied); }
        let target = bindings.resolve(config, AppModelRole::Translation)
            .map_err(|_| Error::Denied)?.ok_or(Error::Denied)?;
        let provider = config.providers.get(&target.provider).ok_or(Error::Denied)?;
        if !provider.enabled || provider.api_key.is_some() { return Err(Error::Denied); }
        let model = config.find_model(&target).ok_or(Error::Denied)?;
        let endpoint = ExactRequestAdmission::effective_endpoint(provider).map_err(|_| Error::Denied)?;
        let headers: BTreeMap<_,_> = provider.headers.iter().collect();
        let mut pinned=provider.clone();
        pinned.headers.clear();
        let route = digest("harwness.app-adapter.exact-route.v1",
            &(&target.provider, endpoint, pinned, headers, account_scope))?;
        let model = digest("harwness.app-adapter.exact-model.v1", &(&target.provider, model))?;
        let resolution = digest("harwness.app-adapter.exact-resolution.v1", &(account, route, model))?;
        Ok(Self { target, stamps: RouteStamps { account, route, model, resolution } })
    }

    fn matches(&self, assignment:&Assignment<'_>) -> bool {
        self.stamps.account==assignment.account && self.stamps.route==assignment.route
            && self.stamps.model==assignment.model
            && self.stamps.resolution==assignment.stage.admission.request.budget_reservation.resolution
    }

    fn request(&self, prepared:&PreparedTranslation, output_tokens:u32, stop:CancelToken) -> Result<ModelRequest> {
        let provider=ProviderId::try_from_str(self.target.provider.as_str()).map_err(|_| Error::Invalid)?;
        let model=ModelId::try_from_str(self.target.id.as_str()).map_err(|_| Error::Invalid)?;
        let mut history=ConversationHistory::new();
        history.push_user_text(prepared.input());
        Ok(ModelRequest::new(LoadedInstructions {system_prompt:INSTRUCTION.into(),fragments:Vec::new()},
            Vec::new(),history,Vec::new()).with_provider_id(Some(provider))
            .with_model_id(Some(model)).with_max_output_tokens(Some(output_tokens))
            .with_cancel_token(stop))
    }
}

/// Candidate and actual provider-reported token usage only. Never a
/// VerifiedOutput, charge, settlement, or permission to apply a page.
pub struct Candidate {
    pub batch: PageBatch,
    pub usage: TokenUsage,
}

/// The native owner supplies independent live admission, fresh time and
/// a verified upper bound on input tokens. It must reserve before invoking;
/// this method does not create approval, price, budget or ledger entries.
/// A failed/ambiguous call must be fenced by the existing Managed runner.
pub async fn invoke(
    assignment:&Assignment<'_>, permit:&ReservedInvocation<'_,'_>, live:&LivePage<'_>, approved:Digest,
    route:&ExactRoute, config:&ResolvedConfig, bindings:&AppModelBindings,
    home:&Path, resolver:Option<&dyn SecretResolver>, account_scope:Option<&str>,
    output_tokens:u32, input_bound:impl FnOnce(&ModelRequest)->Option<u64>,
    current:Arc<dyn Fn()->bool+Send+Sync>, now:impl Fn()->u64,
    stop:CancelToken,
) -> Result<Candidate> {
    if !permit.consume(assignment) || !route.matches(assignment) || output_tokens==0 || stop.is_cancelled() || !current() {
        return Err(Error::Denied);
    }
    let fresh=ExactRoute::resolve(config,bindings,route.stamps.account,account_scope)?;
    if fresh.stamps!=route.stamps {return Err(Error::Stale);}
    let prepared=PreparedTranslation::prepare(assignment.stage,live,approved,now())?;
    let request=route.request(&prepared,output_tokens,stop.clone())?;
    let input_max=input_bound(&request).filter(|n|*n>0).ok_or(Error::Denied)?;
    let total=input_max.checked_add(u64::from(output_tokens)).ok_or(Error::Limit)?;
    if total>assignment.stage.admission.ceiling.tokens {return Err(Error::Limit);}
    let mut scoped=config.clone();
    scoped.harness.default_provider=Some(route.target.provider.clone());
    scoped.harness.default_model=Some(route.target.id.clone());
    let backend=build_exact_backend_with_admission(&scoped,&route.target.provider,home,resolver,
        account_scope,Some(ExactRequestAdmission::require_scope())).map_err(|_| Error::Denied)?;
    let fence=Arc::new(AtomicBool::new(false));
    let dispatched=Arc::clone(&fence);
    let authorized=Arc::clone(&current);
    let guard=stop.clone();
    let response=tokio::time::timeout(std::time::Duration::from_secs(30),
        ExactRequestAdmission::with_scope(move || {
            !guard.is_cancelled() && authorized() &&
                dispatched.compare_exchange(false,true,Ordering::SeqCst,Ordering::SeqCst).is_ok()
        },backend.respond(request))).await.map_err(|_|Error::Custody)?
        .map_err(|_|Error::Custody)?;
    if !fence.load(Ordering::SeqCst) || !current() || stop.is_cancelled()
        || response.stop!=StopReason::EndTurn || !response.tool_calls.is_empty()
    {return Err(Error::Denied);}
    let input=response.usage.prompt_tokens();
    let output=response.usage.output_tokens;
    if input==0 || output==0 || input>input_max || output>u64::from(output_tokens)
        || input.checked_add(output).is_none_or(|n|n>assignment.stage.admission.ceiling.tokens)
    {return Err(Error::Limit);}
    let body=Zeroizing::new(response.message.ok_or(Error::Invalid)?);
    let batch=prepared.bind_result(assignment.stage,live,now(),body.as_str())?;
    Ok(Candidate {batch,usage:response.usage})
}
