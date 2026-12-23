//! Typed reflection bindings, `[persona.reflection.<field-id>]`.
//!
//! A binding is a typed selector for owner-reviewed learning of one persona
//! field. It is no script, grant or writer and can only narrow the learning
//! and evolution limits of its persona. The runtime decides whether it
//! supports a binding and reports one that it does not support as disabled.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{
    EvolutionMode, LearnedField, MAX_DESCRIPTION_CHARS, MAX_LABEL_CHARS, MAX_LABELS, PersonaError,
    PersonaEvolution, labels, safe_text,
};

/// Descriptive fields that a binding can name. Name, gender, pronouns, age,
/// language, initiative and forms of address are deliberately absent.
///
/// The variant order is the map order and so part of the definition digest:
/// append new variants at the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReflectedField {
    SelfDescription,
    Traits,
    Interests,
    Humor,
    CommunicationStyle,
    RelationshipStyle,
    WorkingStyle,
}

impl ReflectedField {
    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::SelfDescription => "self-description",
            Self::Traits => "traits",
            Self::Interests => "interests",
            Self::Humor => "humor",
            Self::CommunicationStyle => "communication-style",
            Self::RelationshipStyle => "relationship-style",
            Self::WorkingStyle => "working-style",
        }
    }

    const fn is_list(self) -> bool {
        matches!(self, Self::Traits | Self::Interests)
    }

    /// The bound of the text, or of each entry of a list.
    const fn max_chars(self) -> usize {
        match self {
            Self::SelfDescription => MAX_DESCRIPTION_CHARS,
            _ => MAX_LABEL_CHARS,
        }
    }

    const fn fits(self, purpose: ReflectionPurpose) -> bool {
        match self {
            Self::SelfDescription | Self::Traits | Self::Humor => {
                matches!(purpose, ReflectionPurpose::Identity)
            }
            Self::Interests => matches!(
                purpose,
                ReflectionPurpose::Identity | ReflectionPurpose::Research
            ),
            Self::CommunicationStyle | Self::RelationshipStyle => {
                matches!(purpose, ReflectionPurpose::Interaction)
            }
            Self::WorkingStyle => matches!(purpose, ReflectionPurpose::Work),
        }
    }

    /// The name of this field in the automatic allow-list, if it has one.
    const fn learned(self) -> Option<LearnedField> {
        match self {
            Self::Interests => Some(LearnedField::Interests),
            Self::CommunicationStyle => Some(LearnedField::CommunicationStyle),
            Self::SelfDescription
            | Self::Traits
            | Self::Humor
            | Self::RelationshipStyle
            | Self::WorkingStyle => None,
        }
    }
}

/// Class of evidence that a reflection may read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReflectionSource {
    ExplicitFeedback,
    VerifiedWork,
    Conversation,
    Diary,
    Dream,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReflectionPurpose {
    Identity,
    Interaction,
    Work,
    Research,
}

/// Authored starting value: a list for traits and interests, text otherwise.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ReflectionSeed {
    Text(String),
    Labels(Vec<String>),
}

/// Limits below the general schema limits of the field.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReflectionBounds {
    /// Characters of the text, or of each entry of a list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<u16>,
    /// Entries of a list field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_entries: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReflectionBinding {
    pub sources: Vec<ReflectionSource>,
    pub purpose: ReflectionPurpose,
    /// Permitted update mode. `off` means the owner edits the field by hand.
    pub mode: EvolutionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<ReflectionSeed>,
    /// Stays last because TOML writes it as a sub-table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<ReflectionBounds>,
}

/// Check every binding on its own and against the evolution limit. Declared
/// field values are not compared: a child definition may patch them.
pub(super) fn validate(
    bindings: &BTreeMap<ReflectedField, ReflectionBinding>,
    evolution: Option<&PersonaEvolution>,
) -> Result<(), PersonaError> {
    for (&field, binding) in bindings {
        check(field, binding, evolution)
            .map_err(|reason| PersonaError::Reflection(field, reason))?;
    }
    Ok(())
}

fn check(
    field: ReflectedField,
    binding: &ReflectionBinding,
    evolution: Option<&PersonaEvolution>,
) -> Result<(), &'static str> {
    let distinct: BTreeSet<_> = binding.sources.iter().collect();
    if distinct.is_empty() || distinct.len() != binding.sources.len() {
        return Err("sources must be a nonempty list of distinct source classes");
    }
    if !field.fits(binding.purpose) {
        return Err("the purpose does not fit this field");
    }
    if binding.sources.contains(&ReflectionSource::VerifiedWork)
        && !matches!(
            binding.purpose,
            ReflectionPurpose::Identity | ReflectionPurpose::Work
        )
    {
        return Err("verified-work requires the purpose identity or work");
    }
    let bounds = binding.bounds.unwrap_or_default();
    check_bounds(field, bounds)?;
    if let Some(seed) = &binding.seed {
        check_seed(field, seed, bounds)?;
    }
    check_mode(field, binding.mode, evolution)
}

fn check_bounds(field: ReflectedField, bounds: ReflectionBounds) -> Result<(), &'static str> {
    if bounds
        .max_chars
        .is_some_and(|max| !(1..=field.max_chars()).contains(&usize::from(max)))
    {
        return Err("bounds.max_chars must be between 1 and the general limit of this field");
    }
    let Some(max) = bounds.max_entries else {
        return Ok(());
    };
    if !field.is_list() {
        return Err("bounds.max_entries applies only to list fields");
    }
    if !(1..=MAX_LABELS).contains(&usize::from(max)) {
        return Err("bounds.max_entries must be between 1 and the general list limit");
    }
    Ok(())
}

fn check_seed(
    field: ReflectedField,
    seed: &ReflectionSeed,
    bounds: ReflectionBounds,
) -> Result<(), &'static str> {
    let max_chars = bounds.max_chars.map_or(field.max_chars(), usize::from);
    match seed {
        ReflectionSeed::Text(_) if field.is_list() => Err("the seed must be a list of labels"),
        ReflectionSeed::Labels(_) if !field.is_list() => Err("the seed must be a single text"),
        ReflectionSeed::Text(text) => {
            if safe_text(text, max_chars) {
                Ok(())
            } else {
                Err("the seed must be nonempty safe text within its bounds")
            }
        }
        ReflectionSeed::Labels(entries) => {
            let max_entries = bounds.max_entries.map_or(MAX_LABELS, usize::from);
            if entries.is_empty()
                || entries.len() > max_entries
                || entries
                    .iter()
                    .any(|entry| entry.chars().count() > max_chars)
                || labels(field.id(), entries).is_err()
            {
                return Err("the seed must contain distinct safe labels within its bounds");
            }
            Ok(())
        }
    }
}

/// Lower every binding that exceeds a narrowed evolution limit to the highest
/// mode that still fits. A binding is never raised.
pub(super) fn narrow(
    bindings: &mut BTreeMap<ReflectedField, ReflectionBinding>,
    evolution: Option<&PersonaEvolution>,
) {
    for (&field, binding) in bindings {
        for lower in [EvolutionMode::Proposals, EvolutionMode::Off] {
            if lower < binding.mode && check_mode(field, binding.mode, evolution).is_err() {
                binding.mode = lower;
            }
        }
    }
}

/// Without an evolution table the runtime allows review only.
fn check_mode(
    field: ReflectedField,
    mode: EvolutionMode,
    evolution: Option<&PersonaEvolution>,
) -> Result<(), &'static str> {
    match mode {
        EvolutionMode::Off => Ok(()),
        EvolutionMode::Proposals => {
            if evolution.is_some_and(|evolution| evolution.mode == EvolutionMode::Off) {
                return Err("proposals exceed the evolution mode off");
            }
            Ok(())
        }
        EvolutionMode::AllowlistedAutomatic => {
            let allowed = field.learned().is_some_and(|learned| {
                evolution.is_some_and(|evolution| {
                    evolution.mode == EvolutionMode::AllowlistedAutomatic
                        && evolution.automatic_fields.contains(&learned)
                })
            });
            if !allowed {
                return Err("automatic updates require this field in evolution.automatic_fields");
            }
            Ok(())
        }
    }
}
