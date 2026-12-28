//! Explicit, owner-scoped training transcript projection. No automatic logging,
//! no filesystem, no network, no raw reasoning or provider opaque blocks.
#![forbid(unsafe_code)]
use harw_protocol::{
    TurnEvent,
    items::{ToolPlacement, TurnItem},
};
use harw_types::{ToolCallId, TurnId};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};

pub type Digest = [u8; 32];
pub type Result<T> = std::result::Result<T, Error>;
const MAX_EVENTS: usize = 4096;
const MAX_CALLS: usize = 512;
const MAX_REVIEWED_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Denied,
    Stale,
    Invalid,
    Limit,
    Duplicate,
    InvalidOrder,
    Encode,
}

/// Opaque owner-minted references (not user identifiers in exported rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Scope {
    pub tenant: [u8; 16],
    pub workspace: [u8; 16],
    pub subject: [u8; 16],
    pub session: [u8; 16],
    pub dataset: [u8; 16],
    pub consent_generation: u64,
    pub source_revision: u64,
    pub registry_digest: Digest,
    pub recipient_digest: Digest,
}
impl Scope {
    fn valid(self) -> bool {
        [
            self.tenant,
            self.workspace,
            self.subject,
            self.session,
            self.dataset,
        ]
        .iter()
        .all(|x| *x != [0; 16])
            && self.consent_generation > 0
            && self.source_revision > 0
            && self.registry_digest != [0; 32]
            && self.recipient_digest != [0; 32]
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Capture,
    Review,
    Export,
}

/// Must be implemented by the trusted owner, checking explicit opt-in, exact
/// session/tenant/workspace, source rights, revocation generation, grant expiry,
/// reviewer identity, recipient and purpose. A fixture is not production authority.
pub trait OwnerAuthority {
    fn authorize(&self, scope: &Scope, stage: Stage) -> Result<()>;
    fn verify_source(&self, scope: &Scope, turn: &TurnId, events: &[TurnEvent]) -> Result<()>;
    fn admitted_tool(&self, scope: &Scope, name: &str) -> Result<ToolClass>;
    fn verify_review(&self, scope: &Scope, pin: Digest, review_receipt: Digest) -> Result<()>;
}
pub use harw_protocol::training::{Placement, Shape, Terminal, ToolClass};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Success,
    Error,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    UserMessage,
    AssistantMessage,
    ToolRequest {
        ordinal: u16,
        class: ToolClass,
    },
    ToolResult {
        ordinal: u16,
        outcome: Outcome,
        placement: Placement,
    },
    Terminal {
        state: Terminal,
    },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Projection {
    #[serde(skip)]
    scope: Scope,
    #[serde(skip)]
    turn: TurnId,
    schema: &'static str,
    events: Vec<Event>,
    incomplete_calls: u16,
}

/// One chronological, exact turn only. IDs are retained just long enough to
/// pair requests/results; arguments, result values, message content, attachment
/// references, failure text and reasoning are never copied. Multiple concurrent
/// calls may complete out of order; original request ordinal remains stable.
pub fn project(
    owner: &impl OwnerAuthority,
    scope: &Scope,
    turn: &TurnId,
    events: &[TurnEvent],
) -> Result<Projection> {
    if !scope.valid() {
        return Err(Error::Denied);
    }
    owner.authorize(scope, Stage::Capture)?;
    if events.is_empty() || events.len() > MAX_EVENTS {
        return Err(Error::Limit);
    }
    owner.verify_source(scope, turn, events)?;
    let mut started = false;
    let mut terminal = None;
    let mut projected = Vec::new();
    let mut calls: HashMap<ToolCallId, u16> = HashMap::new();
    let mut completed = BTreeSet::new();
    for event in events {
        if terminal.is_some() {
            return Err(Error::InvalidOrder);
        }
        match event {
            TurnEvent::TurnStarted { turn_id, .. } => {
                if started || turn_id != turn {
                    return Err(Error::InvalidOrder);
                }
                started = true;
            }
            TurnEvent::ToolCallRequested {
                turn_id,
                call_id,
                tool_name,
                ..
            } => {
                if !started || turn_id != turn {
                    return Err(Error::InvalidOrder);
                }
                if calls.len() >= MAX_CALLS {
                    return Err(Error::Limit);
                }
                if calls.contains_key(call_id) {
                    return Err(Error::Duplicate);
                }
                let class = owner.admitted_tool(scope, tool_name)?;
                let ordinal = calls.len() as u16;
                calls.insert(call_id.clone(), ordinal);
                projected.push(Event::ToolRequest { ordinal, class });
            }
            TurnEvent::ToolCallCompleted {
                turn_id,
                call_id,
                result,
                placement,
                ..
            } => {
                if !started || turn_id != turn {
                    return Err(Error::InvalidOrder);
                }
                let ordinal = *calls.get(call_id).ok_or(Error::InvalidOrder)?;
                if !completed.insert(ordinal) {
                    return Err(Error::Duplicate);
                }
                let outcome = if result.is_success() {
                    Outcome::Success
                } else {
                    Outcome::Error
                };
                let placement = match placement {
                    Some(ToolPlacement::Host) => Placement::Host,
                    Some(ToolPlacement::Sandbox) => Placement::Sandbox,
                    Some(ToolPlacement::Gateway { .. }) => Placement::Gateway,
                    _ => Placement::Unknown,
                };
                projected.push(Event::ToolResult {
                    ordinal,
                    outcome,
                    placement,
                });
            }
            TurnEvent::ItemAdded { turn_id, item } => {
                if !started || turn_id != turn {
                    return Err(Error::InvalidOrder);
                }
                match item {
                    TurnItem::UserMessage(_) => projected.push(Event::UserMessage),
                    TurnItem::AssistantMessage(_) => projected.push(Event::AssistantMessage),
                    _ => {}
                }
            }
            TurnEvent::TurnCompleted { turn_id, .. } => {
                if !started || turn_id != turn || calls.len() != completed.len() {
                    return Err(Error::InvalidOrder);
                }
                terminal = Some(Terminal::Completed);
            }
            TurnEvent::TurnFailed { turn_id, .. } => {
                if !started || turn_id != turn {
                    return Err(Error::InvalidOrder);
                }
                terminal = Some(Terminal::Failed);
            }
            TurnEvent::TurnAborted { turn_id } => {
                if !started || turn_id != turn {
                    return Err(Error::InvalidOrder);
                }
                terminal = Some(Terminal::Aborted);
            }
            // Deliberately do not read or serialize stream deltas, ReasoningDelta,
            // ReasoningItem or raw provider data. Nontraining events carry no labels.
            _ => {}
        }
    }
    let state = terminal.ok_or(Error::InvalidOrder)?;
    projected.push(Event::Terminal { state });
    owner.authorize(scope, Stage::Capture)?;
    owner.verify_source(scope, turn, events)?;
    Ok(Projection {
        scope: *scope,
        turn: turn.clone(),
        schema: "harw.training.turn-shape.v1",
        events: projected,
        incomplete_calls: (calls.len() - completed.len()) as u16,
    })
}

/// The actual owner must verify the live capture source, complete queue,
/// exact consent generation, registry, recipient and authenticated receipts.
/// Caller-supplied shape vectors alone are not evidence.
pub trait CaptureAuthority: OwnerAuthority {
    fn verify_capture(&self, scope: &Scope, turn: &TurnId, shapes: &[Shape]) -> Result<()>;
}

/// Raw-free projection of the closed event stream. No reconstruction of
/// TurnEvent or fabricated result payloads. Complete calls are not effects.
pub fn project_capture(
    owner: &impl CaptureAuthority,
    scope: &Scope,
    turn: &TurnId,
    shapes: &[Shape],
) -> Result<Projection> {
    if !scope.valid() {
        return Err(Error::Denied);
    }
    owner.authorize(scope, Stage::Capture)?;
    if shapes.len() < 3 || shapes.len() > MAX_EVENTS {
        return Err(Error::Limit);
    }
    owner.verify_capture(scope, turn, shapes)?;
    let mut started = false;
    let mut user = false;
    let mut terminal = false;
    let mut calls = HashMap::<ToolCallId, u16>::new();
    let mut completed = BTreeSet::new();
    let mut events = Vec::new();
    for shape in shapes {
        let id = match shape {
            Shape::Started { turn }
            | Shape::UserMessage { turn }
            | Shape::AssistantMessage { turn }
            | Shape::Requested { turn, .. }
            | Shape::Completed { turn, .. }
            | Shape::Terminal { turn, .. } => turn,
        };
        if id != turn || terminal {
            return Err(Error::InvalidOrder);
        }
        match shape {
            Shape::Started { .. } if !started => {
                started = true;
            }
            Shape::UserMessage { .. } if started && !user => {
                user = true;
                events.push(Event::UserMessage);
            }
            Shape::AssistantMessage { .. } if user => events.push(Event::AssistantMessage),
            Shape::Requested { call, class, .. } if user => {
                if calls.len() >= MAX_CALLS {
                    return Err(Error::Limit);
                }
                let ordinal = calls.len() as u16;
                if calls.insert(call.clone(), ordinal).is_some() {
                    return Err(Error::Duplicate);
                }
                events.push(Event::ToolRequest {
                    ordinal,
                    class: *class,
                });
            }
            Shape::Completed {
                call,
                success,
                placement,
                ..
            } if user => {
                let ordinal = *calls.get(call).ok_or(Error::InvalidOrder)?;
                if !completed.insert(ordinal) {
                    return Err(Error::Duplicate);
                }
                events.push(Event::ToolResult {
                    ordinal,
                    outcome: if *success {
                        Outcome::Success
                    } else {
                        Outcome::Error
                    },
                    placement: *placement,
                });
            }
            Shape::Terminal { state, .. } if user => {
                if *state == Terminal::Completed && calls.len() != completed.len() {
                    return Err(Error::InvalidOrder);
                }
                terminal = true;
                events.push(Event::Terminal { state: *state });
            }
            _ => return Err(Error::InvalidOrder),
        }
    }
    if !terminal {
        return Err(Error::InvalidOrder);
    }
    owner.authorize(scope, Stage::Capture)?;
    owner.verify_capture(scope, turn, shapes)?;
    Ok(Projection {
        scope: *scope,
        turn: turn.clone(),
        schema: "harw.training.turn-shape.v1",
        events,
        incomplete_calls: (calls.len() - completed.len()) as u16,
    })
}

/// Reviewed public-to-session material, supplied separately by a trusted owner.
/// Unlike a raw event stream this is an explicit, redacted, exact review object.
/// No enumeration for hidden reasoning, system instructions, files or debug data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewedPart {
    UserRequest {
        text: String,
    },
    VisibleAnswer {
        text: String,
    },
    DecisionSummary {
        text: String,
    },
    ApprovedToolArguments {
        ordinal: u16,
        value: serde_json::Value,
    },
    ApprovedToolResult {
        ordinal: u16,
        value: serde_json::Value,
    },
    VerifiedEffect {
        ordinal: u16,
        status: EffectStatus,
    },
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectStatus {
    NoEffect,
    Verified,
    Mismatch,
    Unknown,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Example {
    schema: &'static str,
    shape: Projection,
    parts: Vec<ReviewedPart>,
}

fn pin(scope: &Scope, example: &Example) -> Result<Digest> {
    let bytes = serde_json::to_vec(&(
        "harw.training.review.v1",
        scope,
        example.shape.turn.as_str(),
        example,
    ))
    .map_err(|_| Error::Encode)?;
    if bytes.len() > MAX_REVIEWED_BYTES {
        return Err(Error::Limit);
    }
    Ok(*blake3::hash(&bytes).as_bytes())
}
/// Review binds exact payload + shape + consent, without exposing scope in export.
pub fn review_pin(
    owner: &impl OwnerAuthority,
    scope: &Scope,
    shape: &Projection,
    parts: &[ReviewedPart],
) -> Result<Digest> {
    if !scope.valid() || shape.scope != *scope {
        return Err(Error::Denied);
    }
    if parts.len() > MAX_EVENTS {
        return Err(Error::Limit);
    }
    owner.authorize(scope, Stage::Review)?;
    let mut kinds = BTreeSet::new();
    for part in parts {
        let match_event = |i: u16, result: bool| {
            shape.events.iter().any(|e| match e {
                Event::ToolRequest { ordinal, .. } => !result && *ordinal == i,
                Event::ToolResult { ordinal, .. } => result && *ordinal == i,
                _ => false,
            })
        };
        let entry = match part {
            ReviewedPart::ApprovedToolArguments { ordinal, .. } => {
                if !match_event(*ordinal, false) {
                    return Err(Error::Invalid);
                }
                Some((0, *ordinal))
            }
            ReviewedPart::ApprovedToolResult { ordinal, .. } => {
                if !match_event(*ordinal, true) {
                    return Err(Error::Invalid);
                }
                Some((1, *ordinal))
            }
            ReviewedPart::VerifiedEffect { ordinal, .. } => {
                if !match_event(*ordinal, true) {
                    return Err(Error::Invalid);
                }
                Some((2, *ordinal))
            }
            ReviewedPart::UserRequest { text }
            | ReviewedPart::VisibleAnswer { text }
            | ReviewedPart::DecisionSummary { text } => {
                if text.trim().is_empty() || text.contains('\0') {
                    return Err(Error::Invalid);
                }
                None
            }
        };
        if let Some(key) = entry {
            if !kinds.insert(key) {
                return Err(Error::Duplicate);
            }
        }
    }
    pin(
        scope,
        &Example {
            schema: "harw.training.reviewed-example.v1",
            shape: shape.clone(),
            parts: parts.to_vec(),
        },
    )
}
/// Local byte projection only. No disk/network sink; additional owner staging,
/// split custody, erasure and actual execution outcome verification are required.
pub fn export(
    owner: &impl OwnerAuthority,
    scope: &Scope,
    shape: &Projection,
    parts: &[ReviewedPart],
    receipt: Digest,
) -> Result<Vec<u8>> {
    owner.authorize(scope, Stage::Export)?;
    let digest = review_pin(owner, scope, shape, parts)?;
    if receipt == [0; 32] {
        return Err(Error::Denied);
    }
    owner.verify_review(scope, digest, receipt)?;
    let result = serde_json::to_vec(&Example {
        schema: "harw.training.reviewed-example.v1",
        shape: shape.clone(),
        parts: parts.to_vec(),
    })
    .map_err(|_| Error::Encode)?;
    owner.authorize(scope, Stage::Export)?;
    Ok(result)
}
