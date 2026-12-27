//! Adapter for an independently approved small-model destination.
//! Admission and ledger operations run in the owner's existing worker lane.
use std::{path::Path, sync::{Arc, atomic::{AtomicU8, Ordering::SeqCst}}};

use harw_config::ResolvedConfig;
use harw_core::{ConversationHistory, ModelProvider, ModelRequest, model::StopReason};
use harw_extension_api::LoadedInstructions;
use harw_provider_http::ExactRequestAdmission;
use harw_runtime::{SecretResolver, model::build_persistent_uia_model};
use harw_types::{ModelId, ProviderId, cancel::CancelToken};
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::personal_uia_policy::{
    Bound, Budget, Decision, Demand, Reservation, Usage, Want, price_of,
};
use super::{Answer, Limits, Reserved, Work, planner::SYSTEM};

const OPEN: u8 = 0;
const DISPATCHED: u8 = 1;
const CLOSED: u8 = 2;

#[derive(Default)]
struct Fence(AtomicU8);
impl Fence {
    fn dispatch(&self) -> bool {
        self.0.compare_exchange(OPEN, DISPATCHED, SeqCst, SeqCst).is_ok()
    }
    fn close(&self) -> bool { self.0.swap(CLOSED, SeqCst) == DISPATCHED }
}

// Returning this object to the existing settlement lane must be nonblocking.
// Losing a job retains the full durable reservation, as required by the ledger.
pub(crate) struct Settlement {
    reserved: Reservation,
    dispatched: bool,
    measured: Option<Usage>,
}

impl Settlement {
    pub(crate) fn finish(self) {
        if !self.dispatched {
            self.reserved.release();
        } else if let Some(usage) = self.measured {
            self.reserved.settle(usage);
        } else {
            // No reliable usage after a possible dispatch. Keep every ceiling.
            self.reserved.settle(Usage {
                model_calls: Some(1), tokens: None, cost_micro_usd: None,
                wall_seconds: None, web_requests: Some(0), wakes: Some(0),
            });
        }
    }
}

type Return = Box<dyn FnOnce(Settlement) + Send>;

pub(crate) struct Route<'a> {
    pub specialist: &'a super::profile::Selection,
    pub ticket: &'a super::Ticket,
    pub home: &'a Path,
    pub config: &'a ResolvedConfig,
    pub provider: &'a ProviderId,
    pub model: &'a ModelId,
    pub resolver: Option<&'a dyn SecretResolver>,
    // Exact authorization for this payload, thread, actor, route, origin,
    // revision, price and one-use turn, including current VerifiedIdle state.
    // Revalidate the exact owner snapshot at HTTP admission.
    pub current: Arc<dyn Fn() -> bool + Send + Sync>,
    // Verified upper bound for the actual serialized provider wire input.
    // Unknown tokenization is a refusal, never an approximate reservation.
    pub input_bound: &'a dyn Fn(&ModelRequest) -> Option<u32>,
    // Upper-bound owner-pool price for BOTH directions, including extras.
    pub per_million: Option<u64>,
    pub budget: &'a Budget<'a>,
    pub reservation_id: &'a str,
    pub finish: Return,
}

struct Held {
    fence: Arc<Fence>,
    reservation: Option<(Reservation, Return)>,
    usage: Option<Usage>,
}

impl Drop for Held {
    fn drop(&mut self) {
        let dispatched = self.fence.close();
        if let Some((reserved, finish)) = self.reservation.take() {
            finish(Settlement { reserved, dispatched, measured: self.usage.take() });
        }
    }
}

struct Call {
    specialist: super::profile::Selection,
    backend: Arc<dyn ModelProvider>,
    request: ModelRequest,
    held: Held,
    current: Arc<dyn Fn() -> bool + Send + Sync>,
    price: u64,
    deadline: Instant,
}

// Called only on the admitted lane, after explicit destination and release
// checks. The host must deduplicate replay of a completed turn before this call.
pub(crate) fn reserve(route: Route<'_>, input: &str, limits: Limits,
    stop: &CancelToken) -> Option<Box<dyn Reserved>> {
    if input.is_empty() || input.len() > 1024 || route.reservation_id.is_empty()
        || limits.input_tokens > 512 || limits.output_tokens > 96
        || limits.input_tokens == 0 || limits.output_tokens == 0
        || limits.micro_usd > 100 || stop.is_cancelled() || Instant::now() >= limits.deadline
        || !route.specialist.covers(route.ticket)
        || !route.specialist.matches(route.config, route.provider, route.model)
        || !(route.current)()
    { return None; }
    let price = route.per_million?;
    let mut history = ConversationHistory::new();
    history.push_user_text(input);
    let request = ModelRequest::new(LoadedInstructions {
        system_prompt: SYSTEM.to_owned(), fragments: Vec::new(),
    }, Vec::new(), history, Vec::new())
        .with_provider_id(Some(route.provider.clone()))
        .with_model_id(Some(route.model.clone()))
        .with_max_output_tokens(Some(limits.output_tokens));
    let input_max = (route.input_bound)(&request)?;
    if input_max == 0 || input_max > limits.input_tokens { return None; }
    let tokens = u64::from(limits.input_tokens) + u64::from(limits.output_tokens);
    let cost = price_of(tokens, price);
    if cost > limits.micro_usd { return None; }
    let backend = build_persistent_uia_model(route.home, route.config, route.provider,
        route.model, route.resolver).ok()?;
    if stop.is_cancelled() || !route.specialist.covers(route.ticket)
        || !(route.current)() || Instant::now() >= limits.deadline {
        return None;
    }
    let demand = Demand {
        model_calls: Bound::Known(1), tokens: Bound::Known(tokens),
        cost_micro_usd: Bound::Known(cost), wall_seconds: Bound::Known(1),
        web_requests: Bound::Known(0), wakes: Bound::Known(0),
    };
    let Decision::Granted(reserved) = route.budget.reserve(
        route.reservation_id, &demand, Want::Observe,
    ).ok()? else { return None; };
    let held = Held {
        fence: Arc::new(Fence::default()),
        reservation: Some((reserved, route.finish)), usage: None,
    };
    if stop.is_cancelled() || Instant::now() >= limits.deadline { return None; }
    Some(Box::new(Call { specialist: route.specialist.clone(), backend, request, held, current: route.current,
        price, deadline: limits.deadline }))
}

impl Reserved for Call {
    fn specialist(&self) -> &super::profile::Selection { &self.specialist }
    fn invoke(self: Box<Self>, stop: CancelToken) -> Work<'static, Option<Answer>> {
        Box::pin(async move {
            let Call { specialist, backend, request, mut held, current, price, deadline } = *self;
            if stop.is_cancelled() || Instant::now() >= deadline { return None; }
            let fence = Arc::clone(&held.fence);
            let check = Arc::clone(&current);
            let selected = specialist.clone();
            let guard = stop.clone();
            let request = request.with_cancel_token(stop.clone());
            let response = ExactRequestAdmission::with_scope(
                move || !guard.is_cancelled() && Instant::now() < deadline
                    && selected.current() && check() && selected.current()
                    && !guard.is_cancelled() && Instant::now() < deadline
                    && fence.dispatch(),
                async { backend.respond(request).await },
            ).await.ok()?;
            if held.fence.0.load(SeqCst) != DISPATCHED { return None; }
            let input = response.usage.prompt_tokens();
            let output = response.usage.output_tokens;
            if input == 0 || output == 0 { return None; }
            let tokens = input.checked_add(output)?;
            let cost = price_of(tokens, price);
            held.usage = Some(Usage {
                model_calls: Some(1), tokens: Some(tokens), cost_micro_usd: Some(cost),
                wall_seconds: Some(1), web_requests: Some(0), wakes: Some(0),
            });
            // The exact HTTP check ran on the transport's blocking lane.
            // Revalidate on this admitted lane before exposing even indices.
            if stop.is_cancelled() || Instant::now() >= deadline || !specialist.current() || !current()
                || stop.is_cancelled() || Instant::now() >= deadline
            { return None; }
            Some(Answer {
                body: Zeroizing::new(response.message?.into_bytes()),
                end_turn: response.stop == StopReason::EndTurn,
                tool_calls: response.tool_calls.len(),
                input_tokens: u32::try_from(input).ok()?,
                output_tokens: u32::try_from(output).ok()?,
                micro_usd: cost,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closing_before_delayed_admission_blocks_a_late_send() {
        let fence = Fence::default();
        assert!(!fence.close());
        assert!(!fence.dispatch());
    }
    #[test]
    fn possible_send_is_charged_once_and_retry_is_denied() {
        let fence = Fence::default();
        assert!(fence.dispatch());
        assert!(!fence.dispatch());
        assert!(fence.close());
        assert!(!fence.dispatch());
    }
}
