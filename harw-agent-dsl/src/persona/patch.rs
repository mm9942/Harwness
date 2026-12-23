//! Explicit field operators for an inherited persona (§7).
//!
//! `[patch.persona.<section>.<field>]` carries the operators for one field,
//! for example `set = "neutral"`, `append = ["music"]` or `unset = true`. A
//! plain `[persona]` table still replaces the inherited persona as a whole.
//!
//! Descriptive fields accept every operator that fits their type. The learning
//! and evolution limits accept operators too, but only the owner's own layer
//! can widen them. Reflection bindings cannot be patched. They travel with the
//! persona they were declared with and are lowered to a narrowed evolution
//! limit.

use toml::Value;

use super::{
    EvolutionMode, LearnedField, PersonaDefinition, PersonaEvolution, PersonaSections, reflection,
};
use crate::{error::DslError, ids::DefinitionId, raw::persona_error};

const REPLACE: &str = "replace";
/// Another name for [`REPLACE`], as in the owner's own persona edits.
const SET: &str = "set";
/// `unset = true` drops the inherited value.
const UNSET: &str = "unset";

const AUTOMATIC_FIELDS: [&str; 2] = ["evolution", "automatic_fields"];
const EVOLUTION_MODE: [&str; 2] = ["evolution", "mode"];

/// Operators of a list field, in the order in which they apply (the order of
/// [`crate::merge::PATCH_OPERATOR_KEYS`], with [`SET`] next to [`REPLACE`]).
const LIST_OPERATORS: [&str; 6] = [SET, REPLACE, "prepend", "append", "remove", "intersect"];

/// A rejected patch, without the authored value.
#[derive(Debug)]
pub(crate) struct PatchFault {
    path: String,
    reason: &'static str,
}

impl PatchFault {
    fn new(path: &[&str], reason: &'static str) -> Self {
        let mut full = "patch.persona".to_owned();
        for segment in path {
            full.push('.');
            full.push_str(segment);
        }
        Self { path: full, reason }
    }

    pub(crate) fn into_error(self, id: &DefinitionId) -> DslError {
        persona_error(id, &self.path, self.reason)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldKind {
    /// One value, changed as a whole.
    Single,
    List,
}

fn field_kind(path: &[&str]) -> Option<FieldKind> {
    match path {
        ["identity", "pronouns"]
        | ["personality", "traits" | "interests"]
        | ["by_language", _, "pronouns"]
        | ["evolution", "automatic_fields"] => Some(FieldKind::List),
        [
            "identity",
            "gender" | "form_of_address" | "self_description" | "age",
        ]
        | ["personality", "humor" | "communication_style"]
        | [
            "interaction",
            "relationship_style" | "language" | "initiative" | "user_form_of_address",
        ]
        | ["by_language", _, "form_of_address" | "user_form_of_address"]
        | [
            "learning",
            "enabled" | "learn_preferences" | "develop_interests" | "propose_personality_updates",
        ]
        | ["evolution", "mode"] => Some(FieldKind::Single),
        _ => None,
    }
}

fn is_section(path: &[&str]) -> bool {
    match path {
        [] | ["by_language", _] => true,
        [section] => matches!(
            *section,
            "identity" | "personality" | "interaction" | "by_language" | "learning" | "evolution"
        ),
        _ => false,
    }
}

/// Limits rather than descriptions: a patch below the owner only narrows them.
fn is_policy(path: &[&str]) -> bool {
    matches!(path, ["learning" | "evolution", ..])
}

struct FieldPatch<'a> {
    path: Vec<&'a str>,
    kind: FieldKind,
    operators: &'a toml::Table,
}

fn collect<'a>(
    path: &mut Vec<&'a str>,
    value: &'a Value,
    fields: &mut Vec<FieldPatch<'a>>,
) -> Result<(), PatchFault> {
    let Some(table) = value.as_table() else {
        return Err(PatchFault::new(
            path,
            "a persona patch names a field and an explicit operator",
        ));
    };
    if let Some(kind) = field_kind(path) {
        check_operators(path, kind, table)?;
        fields.push(FieldPatch {
            path: path.clone(),
            kind,
            operators: table,
        });
        return Ok(());
    }
    if !is_section(path) {
        return Err(PatchFault::new(
            path,
            "only single descriptive, learning and evolution fields can be patched",
        ));
    }
    for (key, value) in table {
        path.push(key);
        collect(path, value, fields)?;
        path.pop();
    }
    Ok(())
}

fn check_operators(
    path: &[&str],
    kind: FieldKind,
    operators: &toml::Table,
) -> Result<(), PatchFault> {
    if let Some(value) = operators.get(UNSET) {
        if operators.len() == 1 && value.as_bool() == Some(true) && !is_policy(path) {
            return Ok(());
        }
        return Err(PatchFault::new(
            path,
            "unset = true stands alone and applies only to descriptive fields",
        ));
    }
    if operators.contains_key(SET) && operators.contains_key(REPLACE) {
        return Err(PatchFault::new(
            path,
            "set and replace are the same operator, use only one of them",
        ));
    }
    let known = match kind {
        FieldKind::Single => operators.keys().all(|key| key == REPLACE || key == SET),
        FieldKind::List => operators
            .keys()
            .all(|key| LIST_OPERATORS.contains(&key.as_str())),
    };
    if operators.is_empty() || !known {
        return Err(PatchFault::new(
            path,
            "a list accepts set (or replace), prepend, append, remove, intersect and unset, any other field only set (or replace) and unset",
        ));
    }
    if kind == FieldKind::List && !operators.values().all(Value::is_array) {
        return Err(PatchFault::new(
            path,
            "a list operator requires a list of values",
        ));
    }
    Ok(())
}

/// Check the closed shape of a `[patch.persona]` table without a base.
pub(crate) fn validate(patch: &Value) -> Result<(), PatchFault> {
    collect(&mut Vec::new(), patch, &mut Vec::new())
}

/// Apply a patch to the inherited persona. Fields without an operator keep
/// their inherited value, and the result passes the ordinary validation.
///
/// `may_widen` allows the patch to raise the learning and evolution limits.
pub(crate) fn apply(
    inherited: PersonaDefinition,
    patch: &Value,
    may_widen: bool,
) -> Result<PersonaDefinition, PatchFault> {
    let mut fields = Vec::new();
    collect(&mut Vec::new(), patch, &mut fields)?;
    let (policy, descriptive): (Vec<_>, Vec<_>) =
        fields.into_iter().partition(|field| is_policy(&field.path));
    let mut persona = inherited;
    for field in &descriptive {
        let sections = if field.operators.contains_key(UNSET) {
            unset_field(persona.sections(), &field.path)?
        } else {
            apply_field(persona.sections(), field).ok_or_else(|| invalid_value(&field.path))?
        };
        persona = PersonaDefinition::try_from(sections).map_err(|_| invalid_value(&field.path))?;
    }
    if policy.is_empty() {
        return Ok(persona);
    }
    apply_policy(persona.sections(), &policy, may_widen)
}

fn invalid_value(path: &[&str]) -> PatchFault {
    PatchFault::new(path, "the resulting field value is invalid")
}

/// The limits are only valid in combination, so they are changed together and
/// validated once at the end.
fn apply_policy(
    before: &PersonaSections,
    fields: &[FieldPatch<'_>],
    may_widen: bool,
) -> Result<PersonaDefinition, PatchFault> {
    let states = |path: [&str; 2]| fields.iter().any(|field| field.path == path);
    let mut after = before.clone();
    if after.evolution.is_none() && (states(EVOLUTION_MODE) || states(AUTOMATIC_FIELDS)) {
        // An absent table allows review, while a table without a mode is off.
        after.evolution = Some(PersonaEvolution {
            mode: EvolutionMode::Proposals,
            automatic_fields: Vec::new(),
        });
    }
    for field in fields {
        after = apply_field(&after, field).ok_or_else(|| invalid_value(&field.path))?;
        if !may_widen && widens(before, &after) {
            return Err(PatchFault::new(
                &field.path,
                "a patch can only narrow learning and evolution, declare the whole persona to widen them",
            ));
        }
    }
    // Narrowing one half of the evolution limit narrows the other half with
    // it. Two stated halves that contradict each other stay an error.
    if let Some(evolution) = &mut after.evolution {
        let automatic = evolution.mode == EvolutionMode::AllowlistedAutomatic;
        if !automatic && !states(AUTOMATIC_FIELDS) {
            evolution.automatic_fields.clear();
        } else if automatic && evolution.automatic_fields.is_empty() && !states(EVOLUTION_MODE) {
            evolution.mode = EvolutionMode::Proposals;
        }
    }
    reflection::narrow(&mut after.reflection, after.evolution.as_ref());
    PersonaDefinition::try_from(after).map_err(|_| {
        PatchFault::new(
            &["evolution"],
            "the resulting mode and automatic_fields do not fit together",
        )
    })
}

/// Whether `after` permits anything that `before` denied, in the meaning of
/// the runtime: an absent flag denies nothing and an absent evolution table
/// allows review.
fn widens(before: &PersonaSections, after: &PersonaSections) -> bool {
    let denied_flag_lifted = learning_flags(before)
        .into_iter()
        .zip(learning_flags(after))
        .any(|(before, after)| before == Some(false) && after != Some(false));
    let (mode_before, fields_before) = evolution_limit(before);
    let (mode_after, fields_after) = evolution_limit(after);
    denied_flag_lifted
        || mode_after > mode_before
        || fields_after
            .iter()
            .any(|field| !fields_before.contains(field))
}

fn learning_flags(sections: &PersonaSections) -> [Option<bool>; 4] {
    let learning = sections.learning.clone().unwrap_or_default();
    [
        learning.enabled,
        learning.learn_preferences,
        learning.develop_interests,
        learning.propose_personality_updates,
    ]
}

fn evolution_limit(sections: &PersonaSections) -> (EvolutionMode, &[LearnedField]) {
    match &sections.evolution {
        Some(evolution) => (evolution.mode, evolution.automatic_fields.as_slice()),
        None => (EvolutionMode::Proposals, &[]),
    }
}

fn unset_field(sections: &PersonaSections, path: &[&str]) -> Result<PersonaSections, PatchFault> {
    let mut root = toml::Table::try_from(sections).map_err(|_| invalid_value(path))?;
    if !remove_field(&mut root, path) {
        return Err(PatchFault::new(
            path,
            "there is no inherited value to unset",
        ));
    }
    root.try_into().map_err(|_| invalid_value(path))
}

/// Remove one field and every table that this leaves empty, so that the result
/// equals a persona that never declared the field.
fn remove_field(table: &mut toml::Table, path: &[&str]) -> bool {
    match path {
        [] => false,
        [name] => table.remove(*name).is_some(),
        [name, rest @ ..] => {
            let Some(child) = table.get_mut(*name).and_then(Value::as_table_mut) else {
                return false;
            };
            let removed = remove_field(child, rest);
            if child.is_empty() {
                table.remove(*name);
            }
            removed
        }
    }
}

/// Apply the operators of one field without validating the persona.
fn apply_field(sections: &PersonaSections, field: &FieldPatch<'_>) -> Option<PersonaSections> {
    let mut root = toml::Table::try_from(sections).ok()?;
    let (name, parents) = field.path.split_last()?;
    let mut table = &mut root;
    for parent in parents {
        table = table
            .entry(*parent)
            .or_insert_with(|| Value::Table(toml::Table::new()))
            .as_table_mut()?;
    }
    match field.kind {
        FieldKind::Single => {
            let value = field
                .operators
                .get(REPLACE)
                .or_else(|| field.operators.get(SET))?;
            table.insert((*name).to_owned(), value.clone());
        }
        FieldKind::List => {
            // An absent list is an empty list in this schema.
            let list = table
                .entry(*name)
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()?;
            for operator in LIST_OPERATORS {
                if let Some(values) = field.operators.get(operator) {
                    apply_list_operator(list, operator, values.as_array()?);
                }
            }
        }
    }
    root.try_into().ok()
}

/// Adding an inherited entry again is not a duplicate: `prepend` moves it to
/// the front and `append` leaves it where it is.
fn apply_list_operator(list: &mut Vec<Value>, operator: &str, values: &[Value]) {
    match operator {
        "prepend" => {
            list.retain(|entry| !values.contains(entry));
            let mut front = values.to_vec();
            front.append(list);
            *list = front;
        }
        "append" => {
            let added: Vec<Value> = values
                .iter()
                .filter(|value| !list.contains(value))
                .cloned()
                .collect();
            list.extend(added);
        }
        "remove" => list.retain(|entry| !values.contains(entry)),
        "intersect" => list.retain(|entry| values.contains(entry)),
        _ => *list = values.to_vec(),
    }
}
