//! Stable IDs for trusted instruction producers. The text may change without
//! changing the source. A semantic change to a source needs a new version.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstructionSource {
    UiaIdentity,
    UiaPersonality,
    UiaUserContext,
    BoundSkill(String),
    SkillCatalog,
    BuiltinRole,
    AgentInstructions,
    SpawnContract,
}

impl InstructionSource {
    #[must_use]
    pub const fn id(&self) -> &'static str {
        match self {
            Self::UiaIdentity => "harw.uia.identity.v1",
            Self::UiaPersonality => "harw.uia.personality.v1",
            Self::UiaUserContext => "harw.uia.user-context.v1",
            Self::BoundSkill(_) => "harw.skills.bound.v1",
            Self::SkillCatalog => "harw.skills.catalog.v1",
            Self::BuiltinRole => "harw.role.builtin.v1",
            Self::AgentInstructions => "harw.role.instructions.v1",
            Self::SpawnContract => "harw.role.spawn.v1",
        }
    }
}

#[derive(Clone, Debug)]
pub struct NamedInstruction {
    pub source: InstructionSource,
    pub body: String,
}

impl NamedInstruction {
    #[must_use]
    pub fn new(source: InstructionSource, body: String) -> Self {
        Self { source, body }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentIdentity, BaselineInstructionsProvider};
    use harw_extension_api::InstructionsProvider;

    #[test]
    fn instruction_keys_remain_unique_versioned_and_stable_across_optional_files() {
        let sources = [
            InstructionSource::UiaIdentity,
            InstructionSource::UiaPersonality,
            InstructionSource::UiaUserContext,
            InstructionSource::BoundSkill("lint".to_owned()),
            InstructionSource::SkillCatalog,
            InstructionSource::BuiltinRole,
            InstructionSource::AgentInstructions,
            InstructionSource::SpawnContract,
        ];
        let keys: std::collections::BTreeSet<_> =
            sources.iter().map(InstructionSource::id).collect();
        assert_eq!(keys.len(), sources.len());
        assert!(
            keys.iter()
                .all(|id| id.starts_with("harw.") && id.ends_with(".v1"))
        );
        for start in [0, 1, 2] {
            let state = AgentIdentity::new("harw", "/workspace")
                .with_extra_context(vec!["legacy".to_owned()]);
            let provider = BaselineInstructionsProvider::with_named_context(
                state,
                sources
                    .iter()
                    .skip(start)
                    .cloned()
                    .map(|source| NamedInstruction::new(source, "same text".to_owned()))
                    .collect(),
            );
            assert_eq!(provider.fragment_id(0), None);
            assert_eq!(
                provider.fragment_id(3 - start),
                Some("harw.uia.user-context.v1")
            );
            assert_eq!(provider.fragment_member(4 - start), Some("lint"));
        }
    }
}
