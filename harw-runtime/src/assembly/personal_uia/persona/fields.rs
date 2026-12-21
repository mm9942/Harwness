//! Owner fields, compiled ceilings and the single effective presentation.
//! Calendar anchors and learning policy are never part of a model projection.

use harw_agent_dsl::{
    ExecutableAgentIr,
    persona::{
        EvolutionMode, Initiative, LearnedField, PersonaAge, PersonaDate, PersonaDefinition,
        PersonaIdentity, PersonaInteraction, PersonaPersonality, PersonaSections,
    },
    roles::AgentRoleId,
};
use harw_core::turn_loop::TurnControl;
use harw_protocol::uia::{DefinitionRef, is_safe_display_name};
use harw_types::ContentDigest;
use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};

use super::{PreferenceField, PreferenceScope, ScopedPreference, denied, preference};
use crate::{RuntimeError, RuntimeResult};

/// The only writable data in an owner override. Absence inherits the immutable
/// definition. For list-valued properties an explicit empty list suppresses
/// the inherited list. No technical settings are representable here.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonaFields {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub communication_style: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gender: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pronouns: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub form_of_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age: Option<PersonaAge>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traits: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interests: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub humor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relationship_style: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initiative: Option<Initiative>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_form_of_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_style: Option<String>,
}

impl PersonaFields {
    pub fn owns(&self, field: PreferenceField) -> bool {
        match field {
            PreferenceField::CommunicationStyle => self.communication_style.is_some(),
            PreferenceField::Interests => self.interests.is_some(),
            PreferenceField::SelfDescription => self.self_description.is_some(),
            PreferenceField::WorkingStyle => self.working_style.is_some(),
        }
    }

    fn validate(&self) -> RuntimeResult<()> {
        if self
            .name
            .as_deref()
            .is_some_and(|name| !is_safe_display_name(name))
        {
            return Err(denied());
        }
        let mut sections = PersonaSections {
            identity: Some(PersonaIdentity {
                gender: self.gender.clone(),
                pronouns: self.pronouns.clone().unwrap_or_default(),
                form_of_address: self.form_of_address.clone(),
                self_description: self.self_description.clone(),
                age: self.age.clone(),
            }),
            personality: Some(PersonaPersonality {
                traits: self.traits.clone().unwrap_or_default(),
                interests: self.interests.clone().unwrap_or_default(),
                humor: self.humor.clone(),
                communication_style: self.communication_style.clone(),
            }),
            interaction: Some(PersonaInteraction {
                relationship_style: self.relationship_style.clone(),
                language: self.language.clone(),
                initiative: self.initiative,
                user_form_of_address: self.user_form_of_address.clone(),
            }),
            ..Default::default()
        };
        PersonaDefinition::try_from(sections.clone()).map_err(|_| denied())?;
        if let Some(style) = &self.working_style {
            // Working style is a label with the same bound as communication style.
            sections.personality = Some(PersonaPersonality {
                communication_style: Some(style.clone()),
                ..Default::default()
            });
            PersonaDefinition::try_from(sections).map_err(|_| denied())?;
        }
        if let Some(
            PersonaAge::BirthDate { timezone, .. } | PersonaAge::Anchored { timezone, .. },
        ) = &self.age
        {
            TimeZone::get(timezone).map_err(|_| denied())?;
        }
        Ok(())
    }

    fn overlay(&self, owner: &Self) -> Self {
        macro_rules! inherit {
            ($($field:ident),+ $(,)?) => {
                Self { $($field: owner.$field.clone().or_else(|| self.$field.clone())),+ }
            };
        }
        inherit!(
            name,
            self_description,
            communication_style,
            gender,
            pronouns,
            form_of_address,
            age,
            traits,
            interests,
            humor,
            relationship_style,
            language,
            initiative,
            user_form_of_address,
            working_style,
        )
    }
}

/// Learned records are attached only by the coordinator after validating the
/// ledger. Serializing the owner baseline never copies a learned projection.
#[derive(Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct PersonalPersonaOverrides {
    fields: PersonaFields,
    #[serde(skip)]
    preferences: Vec<ScopedPreference>,
}

impl<'de> Deserialize<'de> for PersonalPersonaOverrides {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_from(PersonaFields::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl TryFrom<PersonaFields> for PersonalPersonaOverrides {
    type Error = RuntimeError;

    fn try_from(fields: PersonaFields) -> RuntimeResult<Self> {
        fields.validate()?;
        Ok(Self {
            fields,
            preferences: Vec::new(),
        })
    }
}

impl PersonalPersonaOverrides {
    /// Backward-compatible constructor for the original three fields.
    pub fn new(
        name: Option<String>,
        self_description: Option<String>,
        communication_style: Option<String>,
    ) -> RuntimeResult<Self> {
        Self::try_from(PersonaFields {
            name,
            self_description,
            communication_style,
            ..Default::default()
        })
    }

    pub fn name(&self) -> Option<&str> {
        self.fields.name.as_deref()
    }
    pub fn self_description(&self) -> Option<&str> {
        self.fields.self_description.as_deref()
    }
    pub fn communication_style(&self) -> Option<&str> {
        self.fields.communication_style.as_deref()
    }
    pub fn owner(&self) -> &PersonaFields {
        &self.fields
    }
    pub fn preferences(&self) -> &[ScopedPreference] {
        &self.preferences
    }

    pub fn with_preferences(mut self, records: Vec<ScopedPreference>) -> Self {
        self.preferences = records;
        self
    }
}

/// This serialization is also the exact foreground payload. The birthday,
/// timezone, evidence IDs and grant policy remain local to the coordinator.
#[derive(Clone, Serialize)]
pub struct PersonalPersonaProjection {
    #[serde(flatten)]
    fields: PersonaFields,
    #[serde(skip_serializing_if = "Option::is_none")]
    persona_age_years: Option<u16>,
    #[serde(skip)]
    base: PersonaFields,
    #[serde(skip)]
    edits: PersonalPersonaOverrides,
    #[serde(skip)]
    policy: PersonaSections,
}

impl PersonalPersonaProjection {
    pub fn name(&self) -> Option<&str> {
        self.fields.name.as_deref()
    }

    pub fn age_anchor(&self) -> Option<&PersonaAge> {
        self.edits.owner().age.as_ref().or(self.base.age.as_ref())
    }

    pub fn fields(&self) -> &PersonaFields {
        &self.fields
    }
    pub fn owner_fields(&self) -> &PersonaFields {
        self.edits.owner()
    }

    /// The compiled definition may narrow owner opt-in. An absent declaration
    /// allows review only. Automatic writing requires both explicit ceilings.
    pub fn permits_learning(&self, field: PreferenceField, automatic: bool) -> bool {
        use PreferenceField::{CommunicationStyle, Interests, SelfDescription, WorkingStyle};
        if let Some(learning) = &self.policy.learning {
            let allowed = match field {
                CommunicationStyle => learning.learn_preferences,
                Interests => learning.develop_interests,
                SelfDescription | WorkingStyle => learning.propose_personality_updates,
            };
            if learning.enabled == Some(false) || allowed == Some(false) {
                return false;
            }
        }
        let Some(evolution) = &self.policy.evolution else {
            return !automatic;
        };
        if evolution.mode == EvolutionMode::Off {
            return false;
        }
        if !automatic {
            return true;
        }
        let allowed = match field {
            CommunicationStyle => LearnedField::CommunicationStyle,
            Interests => LearnedField::Interests,
            SelfDescription | WorkingStyle => return false,
        };
        evolution.mode == EvolutionMode::AllowlistedAutomatic
            && evolution.automatic_fields.contains(&allowed)
    }

    pub fn with_owner_overrides(&self, edits: &PersonalPersonaOverrides) -> RuntimeResult<Self> {
        self.at(edits, PreferenceScope::Converse, Timestamp::now())
    }

    /// Compute one purpose-specific view using a caller-supplied trusted clock.
    /// No calendar projection modifies the definition or its revision.
    pub fn at(
        &self,
        edits: &PersonalPersonaOverrides,
        scope: PreferenceScope,
        now: Timestamp,
    ) -> RuntimeResult<Self> {
        let mut fields = self.base.overlay(edits.owner());
        preference::project(&mut fields, edits.owner(), edits.preferences(), scope);
        fields.validate()?;
        let persona_age_years = fields.age.take().as_ref().and_then(|age| age_at(age, now));
        let effective = Self {
            fields,
            persona_age_years,
            base: self.base.clone(),
            edits: edits.clone(),
            policy: self.policy.clone(),
        };
        effective.checked_size()?;
        Ok(effective)
    }

    pub(super) fn age_is_current(&self) -> bool {
        self.persona_age_years
            == self
                .age_anchor()
                .and_then(|age| age_at(age, Timestamp::now()))
    }

    pub(super) fn for_purpose(&self, scope: PreferenceScope) -> RuntimeResult<Self> {
        self.at(&self.edits, scope, Timestamp::now())
    }

    /// Resolve only the installed catalog definition. Empty typed profiles
    /// remain editable even before they have anything to disclose.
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
        Self::from_definition(ir).ok_or_else(denied)
    }

    pub(in crate::assembly::personal_uia) fn from_definition(
        definition: &ExecutableAgentIr,
    ) -> Option<Self> {
        if definition.role() != AgentRoleId::UserInterface {
            return None;
        }
        let sections = definition
            .persona()
            .cloned()
            .unwrap_or_default()
            .into_sections();
        let identity = sections.identity.clone().unwrap_or_default();
        let personality = sections.personality.clone().unwrap_or_default();
        let interaction = sections.interaction.clone().unwrap_or_default();
        let base = PersonaFields {
            name: definition.persona_name().map(str::to_owned),
            self_description: identity.self_description,
            communication_style: personality.communication_style,
            gender: identity.gender,
            pronouns: (!identity.pronouns.is_empty()).then_some(identity.pronouns),
            form_of_address: identity.form_of_address,
            age: identity.age,
            traits: (!personality.traits.is_empty()).then_some(personality.traits),
            interests: (!personality.interests.is_empty()).then_some(personality.interests),
            humor: personality.humor,
            relationship_style: interaction.relationship_style,
            language: interaction.language,
            initiative: interaction.initiative,
            user_form_of_address: interaction.user_form_of_address,
            working_style: None,
        };
        let empty = Self {
            fields: PersonaFields::default(),
            persona_age_years: None,
            base,
            edits: PersonalPersonaOverrides::default(),
            policy: PersonaSections {
                learning: sections.learning,
                evolution: sections.evolution,
                ..Default::default()
            },
        };
        empty.with_owner_overrides(&empty.edits).ok()
    }

    fn checked_size(&self) -> RuntimeResult<String> {
        let text = serde_json::to_string(self).map_err(|_| denied())?;
        if text.len() > TurnControl::MAX_PERSONAL_PERSONA_BYTES {
            return Err(denied());
        }
        Ok(text)
    }

    pub(super) fn encoded(&self) -> RuntimeResult<String> {
        let text = self.checked_size()?;
        if text == "{}" {
            return Err(denied());
        }
        Ok(text)
    }

    pub fn digest(&self) -> RuntimeResult<ContentDigest> {
        Ok(ContentDigest::of(self.encoded()?.as_bytes()))
    }
}

fn age_at(age: &PersonaAge, now: Timestamp) -> Option<u16> {
    let timezone = match age {
        PersonaAge::Unspecified {} => return None,
        PersonaAge::Fixed { years } => return Some(*years),
        PersonaAge::BirthDate { timezone, .. } | PersonaAge::Anchored { timezone, .. } => timezone,
    };
    let date = now.to_zoned(TimeZone::get(timezone).ok()?).date();
    let local = PersonaDate::from_calendar_date(
        i32::from(date.year()),
        date.month().unsigned_abs(),
        date.day().unsigned_abs(),
    )
    .ok()?;
    age.age_on(local)
}

#[cfg(test)]
mod tests {
    use super::super::PreferenceValue;
    use super::*;
    use harw_agent_dsl::persona::{PersonaEvolution, PersonaLearning};
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn empty() -> PersonalPersonaProjection {
        PersonalPersonaProjection {
            fields: PersonaFields::default(),
            base: PersonaFields::default(),
            persona_age_years: None,
            edits: PersonalPersonaOverrides::default(),
            policy: PersonaSections::default(),
        }
    }

    #[test]
    fn birthday_uses_the_declared_timezone_and_never_exposes_the_anchor() -> TestResult {
        let base = empty();
        let edits: PersonalPersonaOverrides = serde_json::from_str(
            r#"{
            "name":"Test","age":{"mode":"birth-date","birth_date":"2000-02-29","timezone":"Europe/Berlin","leap_day":"march1"}
        }"#,
        )?;
        let before = base.at(
            &edits,
            PreferenceScope::Converse,
            "2025-02-28T22:59:59Z".parse()?,
        )?;
        let after = base.at(
            &edits,
            PreferenceScope::Converse,
            "2025-02-28T23:00:00Z".parse()?,
        )?;
        let rolled_back = base.at(
            &edits,
            PreferenceScope::Converse,
            "2025-02-28T21:59:59Z".parse()?,
        )?;
        assert_eq!(before.persona_age_years, Some(24));
        assert_eq!(after.persona_age_years, Some(25));
        assert_ne!(before.digest()?, after.digest()?);
        assert_eq!(rolled_back.digest()?, before.digest()?);
        assert_eq!(
            after.encoded()?,
            r#"{"name":"Test","persona_age_years":25}"#
        );
        assert_eq!(before.age_anchor(), after.age_anchor());
        Ok(())
    }

    #[test]
    fn explicit_unspecified_prevents_an_inherited_age() -> TestResult {
        let mut base = empty();
        base.base.age = Some(PersonaAge::Fixed { years: 40 });
        base.base.name = Some("Example".to_owned());
        let edits: PersonalPersonaOverrides =
            serde_json::from_str(r#"{"age":{"mode":"unspecified"}}"#)?;
        let now = Timestamp::UNIX_EPOCH;
        let omitted = base.at(&edits, PreferenceScope::Converse, now)?;
        assert_eq!(omitted.persona_age_years, None);
        assert_eq!(omitted.encoded()?, r#"{"name":"Example"}"#);
        let reset = base.at(
            &PersonalPersonaOverrides::default(),
            PreferenceScope::Converse,
            now,
        )?;
        assert_eq!(reset.persona_age_years, Some(40));
        Ok(())
    }

    #[test]
    fn purpose_projection_preserves_owners_and_excludes_source_metadata() -> TestResult {
        let mut base = empty();
        let now = Timestamp::UNIX_EPOCH;
        assert!(base.digest().is_err());
        let source = ContentDigest::of(b"private-evidence");
        let records = vec![
            ScopedPreference {
                source,
                scope: PreferenceScope::Plan,
                value: PreferenceValue::Detailed,
                explicit: true,
            },
            ScopedPreference {
                source,
                scope: PreferenceScope::Instance,
                value: PreferenceValue::VerifiedCheckpoint,
                explicit: false,
            },
        ];
        let learned = PersonalPersonaOverrides::default().with_preferences(records.clone());
        let plan = base.at(&learned, PreferenceScope::Plan, now)?;
        let chat = base.at(&learned, PreferenceScope::Converse, now)?;
        assert_eq!(plan.fields.communication_style.as_deref(), Some("detailed"));
        assert!(chat.fields.communication_style.is_none());
        assert!(chat.fields.self_description.is_some());
        assert!(!plan.encoded()?.contains(&source.to_string()));
        assert!(!serde_json::to_string(&learned)?.contains("detailed"));
        base.base.self_description = Some("owner seed".to_owned());
        let pinned = PersonalPersonaOverrides::new(None, None, Some("direct".into()))?
            .with_preferences(records);
        let plan = base.at(&pinned, PreferenceScope::Plan, now)?;
        assert_eq!(plan.fields.communication_style.as_deref(), Some("direct"));
        assert_eq!(plan.fields.self_description.as_deref(), Some("owner seed"));
        Ok(())
    }

    #[test]
    fn compiled_automatic_ceiling_cannot_be_extended_by_the_owner_overlay() {
        let mut base = empty();
        assert!(base.permits_learning(PreferenceField::SelfDescription, false));
        assert!(!base.permits_learning(PreferenceField::CommunicationStyle, true));
        base.policy.evolution = Some(PersonaEvolution {
            mode: EvolutionMode::AllowlistedAutomatic,
            automatic_fields: vec![LearnedField::CommunicationStyle],
        });
        assert!(base.permits_learning(PreferenceField::CommunicationStyle, true));
        for other in [
            PreferenceField::Interests,
            PreferenceField::WorkingStyle,
            PreferenceField::SelfDescription,
        ] {
            assert!(!base.permits_learning(other, true));
        }
        base.policy.learning = Some(PersonaLearning {
            enabled: Some(false),
            ..Default::default()
        });
        assert!(!base.permits_learning(PreferenceField::CommunicationStyle, true));
        assert!(!base.permits_learning(PreferenceField::CommunicationStyle, false));
        for raw in [
            r#"{"role":"admin"}"#,
            r#"{"evolution":{"mode":"allowlisted-automatic"}}"#,
            r#"{"preferences":[{"scope":"instance","value":"music"}]}"#,
            r#"{"age":{"mode":"birth-date","timezone":"NoSuch/Place","birth_date":"2000-02-29"}}"#,
            r#"{"pronouns":["x","x"]}"#,
            r#"{"interests":["bad\u202e"]}"#,
        ] {
            assert!(serde_json::from_str::<PersonalPersonaOverrides>(raw).is_err());
        }
    }
}
