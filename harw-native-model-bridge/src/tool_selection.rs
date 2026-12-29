//! Optional local next-tool model ABI using the real current AgentIR catalog.
//! No call, arguments, permissions, approvals, jobs or sudo credentials are
//! constructed or granted here. The actual owner must hold the live lease.
use harw_core::{AgentSession, turn_loop::capabilities::tool_suggestion::{
    Candidate, Choice, Offer, SuggestionRound,
}};
use harw_digest::ContentDigest;
use harw_native_model::{Engine, Error as ModelError, NativeModel, PackagePin};

pub const INTERFACE: &[u8] = b"harw/native/tool-selection/advice/v1";
const MAX_INTENT_BYTES: usize = 2048;

/// Model-facing literal inputs only. Session identifiers, descriptor pins,
/// rights/delegations and credentials are owned by the host, not the engine.
pub struct Request {
    intent: String,
    offers: Vec<Offer>,
}
impl Request {
    pub fn intent(&self) -> &str { &self.intent }
    pub fn offers(&self) -> &[Offer] { &self.offers }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal { Denied, Stale, InvalidInput, InvalidAdvice, InterfaceMismatch, Model(ModelError) }

/// Review via an already admitted engine. The caller must enforce lease,
/// resource budget and source-purpose access, including exact intent text.
/// This function performs no loading or scheduling and never runs a tool.
pub fn review<E>(
    model: &NativeModel<E>, package: PackagePin, session: &AgentSession,
    round: &SuggestionRound, intent: &str,
    mut current: impl FnMut(&AgentSession, &SuggestionRound, &str) -> bool,
) -> Result<Option<Candidate>, Refusal>
where E: Engine<Request = Request, Response = Choice>,
{
    if package.interface != ContentDigest::of(INTERFACE) { return Err(Refusal::InterfaceMismatch); }
    if intent.trim().is_empty() || intent.len() > MAX_INTENT_BYTES { return Err(Refusal::InvalidInput); }
    if !current(session, round, intent) { return Err(Refusal::Denied); }
    round.validate(session).map_err(|_| Refusal::Stale)?;
    let scope = round.catalog_revision();
    let advice = model.infer_pinned(scope, package, Request {
        intent: intent.to_owned(), offers: round.offers().to_vec(),
    }).map_err(Refusal::Model)?;
    if !current(session, round, intent) { return Err(Refusal::Stale); }
    round.validate(session).map_err(|_| Refusal::Stale)?;
    if matches!(advice, Choice::Select(index) if usize::from(index) >= round.offers().len()) {
        return Err(Refusal::InvalidAdvice);
    }
    let candidate = round.resolve(session, advice).map_err(|_| Refusal::Stale)?;
    if model.ready_package(scope).map_err(Refusal::Model)? != package {
        return Err(Refusal::Model(ModelError::PackageMismatch));
    }
    Ok(candidate)
}

/// Local worker-side inference on the actual bounded core mailbox ticket.
/// No live session is moved to the worker. The independently admitted worker
/// owner must verify the live lease and exact literal source. Its result is
/// only an ordinal; the actual current session rechecks it via Completed.
pub fn infer_work<E>(
    model:&NativeModel<E>,package:PackagePin,
    work:&harw_core::turn_loop::capabilities::tool_suggestion::port::Work,
    mut current:impl FnMut()->bool,
)->Result<Choice,Refusal>
where E:Engine<Request=Request,Response=Choice>,
{
    if package.interface!=ContentDigest::of(INTERFACE) { return Err(Refusal::InterfaceMismatch); }
    if !work.is_live() || !current() { return Err(Refusal::Denied); }
    let intent=work.intent();
    if intent.trim().is_empty() || intent.len()>MAX_INTENT_BYTES { return Err(Refusal::InvalidInput); }
    let scope=work.round().catalog_revision();
    let advice=model.infer_pinned_cancellable(scope,package,Request {
        intent:intent.to_owned(),offers:work.round().offers().to_vec(),
    },work.abort_probe()).map_err(Refusal::Model)?;
    if !work.is_live() || !current() { return Err(Refusal::Stale); }
    if matches!(advice,Choice::Select(index) if usize::from(index)>=work.round().offers().len()) {
        return Err(Refusal::InvalidAdvice);
    }
    if model.ready_package(scope).map_err(Refusal::Model)?!=package {
        return Err(Refusal::Model(ModelError::PackageMismatch));
    }
    Ok(advice)
}
