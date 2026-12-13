//! Explicit, per-turn disclosure of three fields of the catalog-bound persona.

use std::sync::Arc;

use harw_agent_dsl::{
    ExecutableAgentIr,
    persona::{PersonaDefinition, PersonaIdentity, PersonaPersonality, PersonaSections},
    roles::AgentRoleId,
};
use harw_context::{Fragment, FragmentLabel, FragmentOrigin, SectionName, Stability, TrustClass};
use harw_core::turn_loop::{PersonalTurnPurpose, TurnControl};
use harw_lens_types::CostEstimate;
use harw_protocol::{
    session_wire::Cursor,
    uia::{DefinitionRef, is_safe_display_name},
};
use harw_types::{ContentDigest, ItemId, ModelId, ProviderId};
use serde::{Deserialize, Serialize};

use super::{
    DisclosureCommit, PersonalTurnCheck, PersonalUiaBinding,
    recall::{PersonalRecallCommitGate, recall_commit_denied},
};
use crate::{RuntimeError, RuntimeResult};

pub type PersonalPersonaSendCheck = Arc<dyn Fn() -> bool + Send + Sync>;

/// The exact data and destination covered by an independently verified Owner
/// grant. The turn includes its canonical instance, session and compiled
/// definition, original message, transcript head, provider and model.
pub struct PersonalPersonaCheck<'a> {
    pub turn: PersonalTurnCheck<'a>,
    pub processor_route: &'a str,
    pub projection_digest: ContentDigest,
}

/// Live approval from the trusted owner policy. The policy must separately
/// record the Owner's approval of canonical conversation readership.
pub struct PersonalPersonaApproval {
    pub allow_canonical_readership: bool,
    pub revalidate: PersonalPersonaSendCheck,
}

/// Trusted coordinator seam for explicit Owner consent. Implementations must
/// authenticate the Owner and originating caller, resolve the exact current
/// grant for this turn and data, and check its expiry, revision and withdrawal
/// on every callback. Consent includes the possibility that the reply repeats
/// these fields to the canonical conversation's authorized readers. Neither
/// UIA membership nor a SendMessage grant supplies this separate consent.
pub trait PersonalPersonaDisclosureAuthority: Send + Sync {
    fn current_disclosure(
        &self,
        check: &PersonalPersonaCheck<'_>,
    ) -> Option<PersonalPersonaApproval>;

    /// Hold the exact Persona revision and consent through the assistant
    /// append, inside the writer's sender guard. Missing authority fails closed.
    fn commit_gate(
        &self,
        _check: &PersonalPersonaCheck<'_>,
    ) -> Option<(PersonalRecallCommitGate, jiff::Timestamp)> {
        None
    }

    /// The trusted coordinator may pin an independently reviewed descriptive
    /// revision for this turn. `current_disclosure` still validates the resulting
    /// exact projection and carries its provider-time currentness check.
    fn owner_overrides(&self) -> Option<&PersonalPersonaOverrides> {
        None
    }
}

/// A prepared projection is consumed only by its original foreground turn.
pub struct PreparedPersonalPersona {
    binding: PersonalUiaBinding,
    expected_head: Cursor,
    message_id: ItemId,
    message_digest: ContentDigest,
    provider: ProviderId,
    model: ModelId,
    purpose: PersonalTurnPurpose,
    processor_route: String,
    fragment: Fragment,
    current: PersonalPersonaSendCheck,
    commit: PersonalRecallCommitGate,
    expires_at: jiff::Timestamp,
}

impl PreparedPersonalPersona {
    pub(super) fn for_turn(
        self,
        turn: &PersonalTurnCheck<'_>,
        processor_route: &str,
        recall: Option<DisclosureCommit>,
    ) -> RuntimeResult<(Fragment, PersonalPersonaSendCheck, DisclosureCommit)> {
        if &self.binding != turn.binding
            || self.expected_head != turn.expected_head
            || &self.message_id != turn.message_id
            || self.message_digest != turn.message_digest
            || &self.provider != turn.provider
            || &self.model != turn.model
            || self.purpose != turn.purpose
            || self.processor_route != processor_route
        {
            return Err(denied());
        }
        // The Persona snapshot precedes the disclosure locks. A separately
        // approved fact still needs its own gate. Check expiry after all I/O.
        let persona = self.commit;
        let expires_at = recall
            .as_ref()
            .map_or(self.expires_at, |(_, until)| self.expires_at.min(*until));
        let commit: PersonalRecallCommitGate = Arc::new(move |append| {
            persona(&mut || {
                let mut publish = || {
                    if jiff::Timestamp::now() >= expires_at {
                        return Err(recall_commit_denied());
                    }
                    append()
                };
                match &recall {
                    Some((gate, _)) => gate(&mut publish),
                    None => publish(),
                }
            })
        });
        Ok((self.fragment, self.current, (commit, expires_at)))
    }
}

/// The complete bounded set of fields the Owner reviews locally. This type
/// carries no consent, and cannot be constructed from user input or a DTO.
#[derive(Serialize)]
pub struct PersonalPersonaProjection {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    self_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    communication_style: Option<String>,
}

/// Only locally reviewed descriptive fields can vary independently of the IR.
/// Missing values inherit the exact installed base.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "OverrideInput")]
pub struct PersonalPersonaOverrides {
    name: Option<String>,
    self_description: Option<String>,
    communication_style: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OverrideInput {
    name: Option<String>,
    self_description: Option<String>,
    communication_style: Option<String>,
}

impl TryFrom<OverrideInput> for PersonalPersonaOverrides {
    type Error = RuntimeError;

    fn try_from(input: OverrideInput) -> RuntimeResult<Self> {
        Self::new(
            input.name,
            input.self_description,
            input.communication_style,
        )
    }
}

impl PersonalPersonaOverrides {
    /// Validate data using the existing discovery and compiled Persona bounds.
    ///
    /// # Errors
    /// Rejects invalid display names and invalid Persona text.
    pub fn new(
        name: Option<String>,
        self_description: Option<String>,
        communication_style: Option<String>,
    ) -> RuntimeResult<Self> {
        if name
            .as_deref()
            .is_some_and(|value| !is_safe_display_name(value))
        {
            return Err(denied());
        }
        PersonaDefinition::try_from(PersonaSections {
            identity: Some(PersonaIdentity {
                self_description: self_description.clone(),
                ..Default::default()
            }),
            personality: Some(PersonaPersonality {
                communication_style: communication_style.clone(),
                ..Default::default()
            }),
            ..Default::default()
        })
        .map_err(|_| denied())?;
        Ok(Self {
            name,
            self_description,
            communication_style,
        })
    }

    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn self_description(&self) -> Option<&str> {
        self.self_description.as_deref()
    }

    pub fn communication_style(&self) -> Option<&str> {
        self.communication_style.as_deref()
    }
}

pub(super) type DeclaredPersona = PersonalPersonaProjection;

impl PersonalPersonaProjection {
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Compute the bounded effective data without touching the installed IR.
    ///
    /// # Errors
    /// Rejects effective data over the foreground disclosure size limit.
    pub fn with_owner_overrides(&self, edits: &PersonalPersonaOverrides) -> RuntimeResult<Self> {
        let fields = Self {
            name: edits.name.clone().or_else(|| self.name.clone()),
            self_description: edits
                .self_description
                .clone()
                .or_else(|| self.self_description.clone()),
            communication_style: edits
                .communication_style
                .clone()
                .or_else(|| self.communication_style.clone()),
        };
        fields.encoded()?;
        Ok(fields)
    }

    /// Resolve the same projection used by the composer from the exact
    /// catalog definition. A similarly named or stale installed UIA fails.
    ///
    /// # Errors
    /// Rejects different identity, digest, role or unavailable fields.
    pub fn from_catalog_definition(
        binding: &DefinitionRef,
        ir: &ExecutableAgentIr,
    ) -> RuntimeResult<Self> {
        if ir.role() != AgentRoleId::UserInterface
            || ir.id().to_string() != binding.id
            || ir.snapshot_id().to_string().parse::<ContentDigest>().ok() != Some(binding.digest)
        {
            return Err(denied());
        }
        let fields = Self::from_definition(ir).ok_or_else(denied)?;
        fields.encoded()?;
        Ok(fields)
    }

    pub(super) fn from_definition(definition: &ExecutableAgentIr) -> Option<Self> {
        let sections = definition.persona()?.sections();
        Some(Self {
            name: definition.persona_name().map(str::to_owned),
            self_description: sections
                .identity
                .as_ref()
                .and_then(|identity| identity.self_description.clone()),
            communication_style: sections
                .personality
                .as_ref()
                .and_then(|personality| personality.communication_style.clone()),
        })
    }

    fn encoded(&self) -> RuntimeResult<String> {
        if self.name.is_none()
            && self.self_description.is_none()
            && self.communication_style.is_none()
        {
            return Err(denied());
        }
        // The canonical top-level name also existed on old definitions and
        // needs its own bound before it is used as presentation data.
        if self.name.as_deref().is_some_and(|name| {
            name.is_empty() || name.trim() != name || name.chars().count() > 96
                || name.chars().any(|ch| ch.is_control() || matches!(ch,
                    '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}'))
        }) {
            return Err(denied());
        }
        let text = serde_json::to_string(self).map_err(|_| denied())?;
        if text.len() > TurnControl::MAX_PERSONAL_PERSONA_BYTES {
            return Err(denied());
        }
        Ok(text)
    }

    /// Digest of the bounded fields shown in the owner preview.
    pub fn digest(&self) -> RuntimeResult<ContentDigest> {
        Ok(ContentDigest::of(self.encoded()?.as_bytes()))
    }

    pub(super) fn prepare(
        &self,
        turn: PersonalTurnCheck<'_>,
        processor_route: &str,
        current: &dyn PersonalPersonaDisclosureAuthority,
    ) -> RuntimeResult<PreparedPersonalPersona> {
        let body = self.encoded()?;
        let projection_digest = ContentDigest::of(body.as_bytes());
        let check = PersonalPersonaCheck {
            turn,
            processor_route,
            projection_digest,
        };
        let approval = current
            .current_disclosure(&check)
            .filter(|approval| approval.allow_canonical_readership && (approval.revalidate)())
            .ok_or_else(denied)?;
        let (commit, expires_at) = current.commit_gate(&check).ok_or_else(denied)?;
        let section = TurnControl::PERSONAL_PERSONA_SECTION;
        let fragment = Fragment {
            label: FragmentLabel::try_new(section).map_err(|_| denied())?,
            section: SectionName::try_new(section).map_err(|_| denied())?,
            trust: TrustClass::Data,
            stability: Stability::Fresh,
            origin: FragmentOrigin {
                provider: "runtime.personal-persona".to_owned(),
                namespace: turn.binding.instance.key.instance_id.as_str().to_owned(),
                produced_at: jiff::Timestamp::now(),
            },
            cost: CostEstimate((body.len() as u32).div_ceil(4)),
            digest: projection_digest,
            body,
        };
        Ok(PreparedPersonalPersona {
            binding: turn.binding.clone(),
            expected_head: turn.expected_head,
            message_id: turn.message_id.clone(),
            message_digest: turn.message_digest,
            provider: turn.provider.clone(),
            model: turn.model.clone(),
            purpose: turn.purpose,
            processor_route: processor_route.to_owned(),
            fragment,
            current: approval.revalidate,
            commit,
            expires_at,
        })
    }
}

fn denied() -> RuntimeError {
    RuntimeError::Trust {
        detail: "personal persona disclosure unavailable".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU64,
        sync::atomic::{AtomicBool, Ordering},
    };

    use harw_agent_dsl::{
        layers::DefinitionLayer, lower, parse::parse_toml, resolve::resolve_definition,
    };
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, AssistantScope,
        CoordinatorRef, DefinitionRef,
    };
    use harw_types::{NodeId, SessionId, TenantId};

    use super::*;

    struct Consent {
        agreed_readership: bool,
        expected_route: &'static str,
        expected_digest: ContentDigest,
        live: Arc<AtomicBool>,
        deadline: Option<jiff::Timestamp>,
    }

    impl PersonalPersonaDisclosureAuthority for Consent {
        fn current_disclosure(
            &self,
            check: &PersonalPersonaCheck<'_>,
        ) -> Option<PersonalPersonaApproval> {
            if check.processor_route != self.expected_route
                || check.projection_digest != self.expected_digest
            {
                return None;
            }
            let live = Arc::clone(&self.live);
            Some(PersonalPersonaApproval {
                allow_canonical_readership: self.agreed_readership,
                revalidate: Arc::new(move || live.load(Ordering::Acquire)),
            })
        }

        fn commit_gate(
            &self,
            check: &PersonalPersonaCheck<'_>,
        ) -> Option<(PersonalRecallCommitGate, jiff::Timestamp)> {
            let current = self.current_disclosure(check)?.revalidate;
            let gate: PersonalRecallCommitGate = Arc::new(move |append| {
                if !current() {
                    return Err(recall_commit_denied());
                }
                append()
            });
            Some((gate, self.deadline?))
        }
    }

    #[test]
    fn persona_projection_requires_canonical_readership_and_binds_the_original_turn()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = r#"
schema = "harwness.agent/v1"
id = "user.agent.persona-projection@1"
version = "1.0.0"
role = "user-interface"
specialization = "terminal-ui"
name = "Example assistant"
description = "private generic job description"
[persona.identity]
self_description = "synthetic self description"
pronouns = ["they", "them"]
[persona.identity.age]
mode = "birth-date"
birth_date = 2000-02-29
timezone = "Etc/UTC"
[persona.personality]
communication_style = "concise"
traits = ["curious"]
[persona.interaction]
initiative = "proactive"
"#;
        let definition = parse_toml(source)?;
        let id = definition.id.clone();
        let ir = lower(&resolve_definition(
            &id,
            &[(DefinitionLayer::UserGlobal, definition)],
            time::OffsetDateTime::UNIX_EPOCH,
        )?)?;
        let declared = DeclaredPersona::from_definition(&ir).ok_or("expected compiled persona")?;
        let body = declared.encoded()?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body)?,
            serde_json::json!({
                "name": "Example assistant",
                "self_description": "synthetic self description",
                "communication_style": "concise",
            })
        );
        let issuer = NodeId::try_from_str("local-issuer")?;
        let binding = PersonalUiaBinding {
            instance: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    scope: AssistantScope {
                        issuer: issuer.clone(),
                        issuer_key_fingerprint: [1; 32],
                        tenant: TenantId::from_str("tenant"),
                        user_id: "owner".to_owned(),
                    },
                    instance_id: AssistantInstanceId::parse("projection-fixture")?,
                },
                coordinator: CoordinatorRef {
                    node: issuer,
                    key_fingerprint: [1; 32],
                    epoch: NonZeroU64::MIN,
                },
            },
            canonical_session: SessionId::new(),
            definition: DefinitionRef {
                id: id.to_string(),
                revision: NonZeroU64::MIN,
                digest: ir.snapshot_id().to_string().parse()?,
            },
            config_revision: NonZeroU64::MIN,
        };
        let provider = ProviderId::from("fixture-provider");
        let model = ModelId::from("fixture-model");
        let message = ItemId::new();
        let turn = PersonalTurnCheck {
            binding: &binding,
            expected_head: Cursor::default(),
            message_id: &message,
            message_digest: ContentDigest::of(b"original text"),
            provider: &provider,
            model: &model,
            purpose: PersonalTurnPurpose::Converse,
        };
        let route = "verified-local-fixture-route";
        let live = Arc::new(AtomicBool::new(true));
        let mut consent = Consent {
            agreed_readership: false,
            expected_route: route,
            expected_digest: declared.digest()?,
            live: Arc::clone(&live),
            deadline: Some(jiff::Timestamp::MAX),
        };
        assert!(declared.prepare(turn, route, &consent).is_err());
        consent.agreed_readership = true;
        consent.deadline = None;
        assert!(declared.prepare(turn, route, &consent).is_err());
        consent.deadline = Some(jiff::Timestamp::MAX);
        assert!(declared.prepare(turn, "foreign-route", &consent).is_err());
        let changed = PersonalTurnCheck {
            message_digest: ContentDigest::of(b"changed text"),
            ..turn
        };
        assert!(
            declared
                .prepare(turn, route, &consent)?
                .for_turn(&changed, route, None)
                .is_err()
        );
        let moved = PersonalTurnCheck {
            expected_head: Cursor::start(1),
            ..turn
        };
        assert!(
            declared
                .prepare(turn, route, &consent)?
                .for_turn(&moved, route, None)
                .is_err()
        );
        let (fragment, current, (commit, _)) = declared
            .prepare(turn, route, &consent)?
            .for_turn(&turn, route, None)?;
        assert_eq!(fragment.trust, TrustClass::Data);
        assert_eq!(fragment.body, body);
        let mut writes = 0;
        let mut append = || {
            writes += 1;
            Ok(())
        };
        commit(&mut append)?;
        // Both approvals must survive through the one append. Neither can
        // extend the earlier deadline, regardless of which one expires first.
        let earlier = jiff::Timestamp::MAX.checked_sub(jiff::SignedDuration::from_secs(1))?;
        let fact_held = Arc::new(AtomicBool::new(false));
        let held = Arc::clone(&fact_held);
        let allow_fact: PersonalRecallCommitGate = Arc::new(move |publish| {
            held.store(true, Ordering::Release);
            let result = publish();
            held.store(false, Ordering::Release);
            result
        });
        let (_, _, (combined, until)) = declared.prepare(turn, route, &consent)?.for_turn(
            &turn,
            route,
            Some((allow_fact, earlier)),
        )?;
        assert_eq!(until, earlier);
        combined(&mut || {
            assert!(fact_held.load(Ordering::Acquire));
            append()
        })?;
        assert!(!fact_held.load(Ordering::Acquire));

        consent.deadline = Some(earlier);
        let deny_fact: PersonalRecallCommitGate = Arc::new(|_| Err(recall_commit_denied()));
        let (_, _, (denied, until)) = declared.prepare(turn, route, &consent)?.for_turn(
            &turn,
            route,
            Some((deny_fact, jiff::Timestamp::MAX)),
        )?;
        assert_eq!(until, earlier);
        assert!(denied(&mut append).is_err());

        // Approval can be withdrawn after the final provider-side check.
        assert!(current());
        live.store(false, Ordering::Release);
        assert!(commit(&mut append).is_err());
        assert!(combined(&mut append).is_err());
        assert_eq!(writes, 2);
        assert!(!current());
        assert!(declared.prepare(turn, route, &consent).is_err());
        Ok(())
    }
}
