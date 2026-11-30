//! Authored model help may shorten prose, never the callable JSON contract.
//!
//! Descriptions can contain effect or validation conditions that cannot be
//! recovered by cutting at a sentence or character boundary. Providers opt
//! into a separately authored model projection. Unknown providers keep their
//! complete existing spec. Neither projection nor discovery grants authority.

use crate::schema::{AdditionalProperties, JsonSchema};
use crate::spec::ToolSpec;

/// A provider's authored projection changed more than descriptive help, or
/// removed the top-level semantic description entirely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidModelSpec;

impl std::fmt::Display for InvalidModelSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("authored model tool spec changes its callable contract or has empty help")
    }
}

impl std::error::Error for InvalidModelSpec {}

/// Validate explicitly authored concise help against the admitted full spec.
///
/// Only descriptions may differ, including nested array/union/map help.
/// Names, strictness, types, property keys, required fields, defaults, enums,
/// nullability and additional-property policy must remain exactly identical.
/// Callers must still use the original permission, activation and approval
/// path. Human help and `tool.index` continue to use the full catalog.
pub fn authored_model_spec(
    full: &ToolSpec,
    candidate: ToolSpec,
) -> Result<ToolSpec, InvalidModelSpec> {
    let (ToolSpec::Function(original), ToolSpec::Function(projected)) = (full, &candidate);
    if original.name != projected.name
        || original.strict != projected.strict
        || projected.description.trim().is_empty()
        || contract(original.parameters.clone()) != contract(projected.parameters.clone())
    {
        return Err(InvalidModelSpec);
    }
    Ok(candidate)
}

fn contract(mut schema: JsonSchema) -> JsonSchema {
    schema.description = None;
    if let Some(properties) = &mut schema.properties {
        for property in properties.values_mut() {
            *property = contract(std::mem::take(property));
        }
    }
    if let Some(items) = &mut schema.items {
        **items = contract(std::mem::take(items.as_mut()));
    }
    if let Some(variants) = &mut schema.any_of {
        for variant in variants {
            *variant = contract(std::mem::take(variant));
        }
    }
    if let Some(AdditionalProperties::Schema(inner)) = schema.additional_properties.as_deref_mut() {
        **inner = contract(std::mem::take(inner.as_mut()));
    }
    schema
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::JsonSchemaType;
    use crate::{FunctionToolSpec, ToolName};
    use std::collections::BTreeMap;

    fn full() -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: ToolName::new("read.selected"),
            description: "Reads data from the admitted workspace. Requires read permission; never opens another workspace.".into(),
            parameters: JsonSchema {
                schema_type: Some(JsonSchemaType::Object),
                properties: Some(BTreeMap::from([("path".into(), JsonSchema {
                    schema_type: Some(JsonSchemaType::String),
                    description: Some("Relative path in the selected workspace; absolute paths and traversal are forbidden.".into()),
                    enum_values: Some(vec![serde_json::json!("selected.txt")]),
                    default: Some(serde_json::json!("selected.txt")),
                    ..JsonSchema::default()
                })])),
                required: Some(vec!["path".into()]),
                additional_properties: Some(Box::new(AdditionalProperties::Bool(false))),
                ..JsonSchema::default()
            },
            strict: true,
        })
    }

    #[test]
    fn accepts_authored_help_without_changing_provider_constraints() -> Result<(), InvalidModelSpec>
    {
        let full = full();
        let mut candidate = full.clone();
        let ToolSpec::Function(function) = &mut candidate;
        function.description = "Reads selected workspace data with read permission only.".into();
        let path = function
            .parameters
            .properties
            .as_mut()
            .and_then(|p| p.get_mut("path"));
        if let Some(path) = path {
            path.description =
                Some("Workspace-relative path; no absolute paths or traversal.".into());
        }
        let projected = authored_model_spec(&full, candidate.clone())?;
        assert_eq!(projected, candidate);
        assert_ne!(projected, full);
        Ok(())
    }

    #[test]
    fn rejects_changed_name_strictness_required_default_enum_and_extra_properties() {
        let full = full();
        for change in 0..6 {
            let mut candidate = full.clone();
            let ToolSpec::Function(function) = &mut candidate;
            match change {
                0 => function.name = ToolName::new("write.anywhere"),
                1 => function.strict = false,
                2 => function.parameters.required = None,
                3 | 4 => {
                    if let Some(path) = function
                        .parameters
                        .properties
                        .as_mut()
                        .and_then(|p| p.get_mut("path"))
                    {
                        if change == 3 {
                            path.default = None;
                        } else {
                            path.enum_values = None;
                        }
                    }
                }
                _ => {
                    function.parameters.additional_properties =
                        Some(Box::new(AdditionalProperties::Bool(true)))
                }
            }
            assert_eq!(authored_model_spec(&full, candidate), Err(InvalidModelSpec));
        }
    }

    #[test]
    fn nested_map_union_array_contract_is_preserved() -> Result<(), InvalidModelSpec> {
        let mut full = full();
        let ToolSpec::Function(function) = &mut full;
        function.parameters.additional_properties = Some(Box::new(AdditionalProperties::Schema(
            Box::new(JsonSchema {
                items: Some(Box::new(JsonSchema {
                    any_of: Some(vec![JsonSchema {
                        schema_type: Some(JsonSchemaType::Null),
                        description: Some("Nullable entry".into()),
                        ..JsonSchema::default()
                    }]),
                    ..JsonSchema::default()
                })),
                ..JsonSchema::default()
            }),
        )));
        let mut candidate = full.clone();
        let ToolSpec::Function(projected) = &mut candidate;
        if let Some(AdditionalProperties::Schema(map)) =
            projected.parameters.additional_properties.as_deref_mut()
        {
            if let Some(entry) = map
                .items
                .as_mut()
                .and_then(|array| array.any_of.as_mut())
                .and_then(|union| union.first_mut())
            {
                entry.description = Some("May be null".into());
            }
        }
        authored_model_spec(&full, candidate.clone())?;
        let ToolSpec::Function(projected) = &mut candidate;
        if let Some(AdditionalProperties::Schema(map)) =
            projected.parameters.additional_properties.as_deref_mut()
        {
            if let Some(entry) = map
                .items
                .as_mut()
                .and_then(|array| array.any_of.as_mut())
                .and_then(|union| union.first_mut())
            {
                entry.schema_type = Some(JsonSchemaType::String);
            }
        }
        assert_eq!(authored_model_spec(&full, candidate), Err(InvalidModelSpec));
        Ok(())
    }

    #[test]
    fn refuses_empty_semantic_help() {
        let full = full();
        let mut candidate = full.clone();
        let ToolSpec::Function(function) = &mut candidate;
        function.description = "  ".into();
        assert_eq!(authored_model_spec(&full, candidate), Err(InvalidModelSpec));
    }
}
