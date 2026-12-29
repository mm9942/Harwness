//! Reviewed, named observation fields. This is a separate wire contract from
//! the V1 model ABIs. It describes structured observations, not tensor slots.
//! Compilation binds the layout only. The live owner must establish permission,
//! source and revision for each observation before projecting a value.

use super::{ArtifactDigest, LinkError, Requirement, canonical_json};
use serde::{Deserialize, Serialize};

/// V1 wire ceiling from harw_knowledge::memory::palace::MAX_DIRECT_LINKS.
/// The compiler has no dependency on the execution or knowledge stores.
pub const MAX_DIRECT_LINKS: u8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayoutSchema {
    #[serde(rename = "harwness.relation-layout/v1")]
    V1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FieldName {
    PalaceLinks,
    OfferedRecords,
    OmittedRecords,
    UsedRecords,
}

const ORDER: [FieldName; 4] = [
    FieldName::PalaceLinks,
    FieldName::OfferedRecords,
    FieldName::OmittedRecords,
    FieldName::UsedRecords,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    /// Reviewed direct edges between readable nodes of the same project.
    ReviewedProjectPalace,
    /// Successful ledger records of the exact admitted session and turn.
    LiveTurnLedger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ValueType {
    DirectReference,
    U32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Cardinality {
    Fixed { count: u8 },
    Variable { min: u8, max: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MaskPolicy {
    KnownOnly,
    KnownUnknownConflicting,
    AbsentOnly,
}

/// A live projection decision. No layout or model supplies an observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mask {
    Known,
    Unknown,
    Conflicting,
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Field {
    pub name: FieldName,
    pub requirement: Requirement,
    pub source: Source,
    pub value_type: ValueType,
    pub cardinality: Cardinality,
    pub masks: MaskPolicy,
}

impl Field {
    /// Inclusive element counts for a known observation. A ledger count of
    /// zero is still one observed u32, unlike a known empty list of links.
    #[must_use]
    pub fn bounds(&self) -> (usize, usize) {
        match self.cardinality {
            Cardinality::Fixed { count } => (usize::from(count), usize::from(count)),
            Cardinality::Variable { min, max } => (usize::from(min), usize::from(max)),
        }
    }

    fn valid(&self) -> bool {
        let masks = match self.requirement {
            Requirement::Required => MaskPolicy::KnownOnly,
            Requirement::Optional => MaskPolicy::KnownUnknownConflicting,
            Requirement::Forbidden => MaskPolicy::AbsentOnly,
        };
        if self.masks != masks {
            return false;
        }
        match self.name {
            FieldName::PalaceLinks => {
                self.source == Source::ReviewedProjectPalace
                    && self.value_type == ValueType::DirectReference
                    && matches!(self.cardinality, Cardinality::Variable {
                        min: 0, max: 1..=MAX_DIRECT_LINKS,
                    })
            }
            FieldName::OfferedRecords | FieldName::OmittedRecords | FieldName::UsedRecords => {
                self.source == Source::LiveTurnLedger
                    && self.value_type == ValueType::U32
                    && matches!(self.cardinality, Cardinality::Fixed { count: 1 })
            }
        }
    }

    /// Check the observation mask and element count together. Forbidden
    /// sources must be skipped entirely. Unknown and conflicting observations
    /// carry no payload and cannot satisfy a required field.
    #[must_use]
    pub fn accepts(&self, mask: Mask, count: usize) -> bool {
        if !self.valid() {
            return false;
        }
        match (self.requirement, mask) {
            (Requirement::Required | Requirement::Optional, Mask::Known) => {
                let (min, max) = self.bounds();
                (min..=max).contains(&count)
            }
            (Requirement::Optional, Mask::Unknown | Mask::Conflicting)
            | (Requirement::Forbidden, Mask::Absent) => count == 0,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelationLayout {
    pub schema: LayoutSchema,
    pub fields: Vec<Field>,
}

/// Immutable, non-wire evidence of a complete, independently pinned layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedLayout {
    digest: ArtifactDigest,
    fields: [Field; ORDER.len()],
}

impl CheckedLayout {
    #[must_use]
    pub fn digest(&self) -> ArtifactDigest {
        self.digest
    }

    #[must_use]
    pub fn fields(&self) -> &[Field] {
        &self.fields
    }
}

impl RelationLayout {
    /// Decode from the original bounded manifest bytes. Decode the typed
    /// form first so duplicate keys cannot disappear in a JSON value map.
    /// The second comparison excludes positional structs and alternate enum
    /// encodings, while allowing JSON whitespace and object-key reordering.
    ///
    /// # Errors
    /// Returns a contract error for malformed or non-named wire data.
    pub fn decode(bytes: &[u8]) -> Result<Self, LinkError> {
        let layout: Self = serde_json::from_slice(bytes).map_err(|_| LinkError::Contract)?;
        let wire: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|_| LinkError::Contract)?;
        if serde_json::to_value(&layout).map_err(|_| LinkError::Contract)? != wire {
            return Err(LinkError::Contract);
        }
        Ok(layout)
    }

    /// Canonical release identity including the schema and every named field.
    ///
    /// # Errors
    /// Returns a contract error if serialization fails.
    pub fn digest(&self) -> Result<ArtifactDigest, LinkError> {
        let value = serde_json::to_value(self).map_err(|_| LinkError::Contract)?;
        Ok(ArtifactDigest::of(&canonical_json(&value)))
    }

    /// Bind an independent review pin. Every field, including a forbidden
    /// one, must appear exactly once in the version's declared order.
    ///
    /// # Errors
    /// Rejects missing, duplicate, reordered, ill-typed or unreviewed fields.
    pub fn compile(&self, reviewed: ArtifactDigest) -> Result<CheckedLayout, LinkError> {
        let fields: [Field; ORDER.len()] = self
            .fields
            .as_slice()
            .try_into()
            .map_err(|_| LinkError::Contract)?;
        if fields.iter().all(|field| field.requirement == Requirement::Forbidden)
            || fields.iter().zip(ORDER).any(|(field, name)| field.name != name || !field.valid())
        {
            return Err(LinkError::Contract);
        }
        let digest = self.digest()?;
        if reviewed.as_bytes() == &[0; 32] || reviewed != digest {
            return Err(LinkError::Interface);
        }
        Ok(CheckedLayout { digest, fields })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const WIRE: &str = include_str!("../../tests/fixtures/direct-context-layout.json");

    #[test]
    fn reviewed_layout_binds_every_named_field_and_preserves_known_empty() -> TestResult {
        let mut layout = RelationLayout::decode(WIRE.as_bytes())?;
        let pin = ArtifactDigest::of(&canonical_json(&serde_json::from_str(WIRE)?));
        let checked = layout.compile(pin)?;
        assert_eq!(checked.digest(), pin);
        assert_eq!(checked.fields(), layout.fields.as_slice());
        assert_eq!(checked.fields()[0].bounds(), (0, 8));
        assert!(checked.fields()[0].accepts(Mask::Known, 0));
        assert!(checked.fields()[0].accepts(Mask::Known, 8));
        assert!(!checked.fields()[0].accepts(Mask::Known, 9));
        assert_eq!(checked.fields()[1].bounds(), (1, 1));
        assert!(!checked.fields()[1].accepts(Mask::Known, 0));
        assert!(checked.fields()[1].accepts(Mask::Known, 1));
        assert!(!checked.fields()[1].accepts(Mask::Known, 2));
        assert_eq!(layout.compile(ArtifactDigest::from_bytes([0; 32])), Err(LinkError::Interface));
        layout.fields[0].cardinality = Cardinality::Variable { min: 0, max: 2 };
        assert_eq!(layout.compile(pin), Err(LinkError::Interface));
        assert_eq!(layout.compile(layout.digest()?)?.fields()[0].bounds(), (0, 2));
        assert_eq!(checked.fields()[0].bounds(), (0, 8));
        Ok(())
    }

    #[test]
    fn strict_decode_rejects_unnamed_missing_duplicate_null_and_foreign_fields() -> TestResult {
        let original: serde_json::Value = serde_json::from_str(WIRE)?;
        let reject = |wire: &serde_json::Value| -> TestResult {
            let bytes = serde_json::to_vec(wire)?;
            assert_eq!(RelationLayout::decode(&bytes), Err(LinkError::Contract));
            Ok(())
        };
        for (pointer, keys) in [
            ("", &["schema", "fields"][..]),
            (
                "/fields/0",
                &["name", "requirement", "source", "value-type", "cardinality", "masks"][..],
            ),
            ("/fields/0/cardinality", &["kind", "min", "max"][..]),
            ("/fields/1/cardinality", &["kind", "count"][..]),
        ] {
            for key in keys {
                let mut wire = original.clone();
                wire.pointer_mut(pointer).and_then(|v| v.as_object_mut())
                    .ok_or("object")?.remove(*key).ok_or("field")?;
                reject(&wire)?;
                wire.pointer_mut(pointer).ok_or("object")?[*key] = json!(null);
                reject(&wire)?;
            }
            let mut wire = original.clone();
            wire.pointer_mut(pointer).ok_or("object")?["unchecked"] = json!(true);
            reject(&wire)?;
        }
        let positional = json!([original["schema"], original["fields"]]);
        let mut unnamed = original;
        unnamed["fields"][0] = json!(["palace-links", "required", "reviewed-project-palace",
            "direct-reference", {"kind":"variable","min":0,"max":8}, "known-only"]);
        for malformed in [
            positional.to_string(),
            unnamed.to_string(),
            WIRE.replace("layout/v1", "layout/v2"),
            WIRE.replace("palace-links", "indirect-links"),
            WIRE.replace("live-turn-ledger", "model"),
            WIRE.replace("u32", "float"),
            WIRE.replace("known-only", "implicit"),
            WIRE.replace(r#""max":8"#, r#""max":7,"max":8"#),
            WIRE.replace(
                r#""name":"palace-links""#,
                r#""name":"used-records","name":"palace-links""#,
            ),
        ] {
            assert_eq!(RelationLayout::decode(malformed.as_bytes()), Err(LinkError::Contract));
        }
        Ok(())
    }

    #[test]
    fn fresh_pin_cannot_repair_wrong_order_source_shape_or_all_forbidden() -> TestResult {
        let layout = RelationLayout::decode(WIRE.as_bytes())?;
        let refused = |candidate: RelationLayout| -> Result<(), LinkError> {
            assert_eq!(candidate.compile(candidate.digest()?), Err(LinkError::Contract));
            Ok(())
        };
        let mut none = layout.clone();
        for field in &mut none.fields {
            field.requirement = Requirement::Forbidden;
            field.masks = MaskPolicy::AbsentOnly;
        }
        refused(none)?;
        for index in 0..ORDER.len() {
            let other = (index + 1) % ORDER.len();
            let mut changed = layout.clone();
            changed.fields.remove(index);
            refused(changed)?;
            let mut changed = layout.clone();
            changed.fields.swap(index, other);
            refused(changed)?;
            let mut changed = layout.clone();
            changed.fields[index] = layout.fields[other];
            refused(changed)?;
            let mut changed = layout.clone();
            changed.fields[index].source = if index == 0 {
                Source::LiveTurnLedger
            } else {
                Source::ReviewedProjectPalace
            };
            refused(changed)?;
            let mut changed = layout.clone();
            changed.fields[index].value_type = if index == 0 {
                ValueType::U32
            } else {
                ValueType::DirectReference
            };
            refused(changed)?;
            for shape in [
                Cardinality::Fixed { count: 0 },
                Cardinality::Fixed { count: 2 },
                Cardinality::Variable { min: 1, max: 8 },
                Cardinality::Variable { min: 0, max: 0 },
                Cardinality::Variable { min: 0, max: 9 },
                if index == 0 {
                    Cardinality::Fixed { count: 1 }
                } else {
                    Cardinality::Variable { min: 0, max: 1 }
                },
            ] {
                let mut changed = layout.clone();
                changed.fields[index].cardinality = shape;
                refused(changed)?;
            }
        }
        Ok(())
    }

    #[test]
    fn unknown_and_conflicting_are_payload_free_and_only_optional() -> TestResult {
        let layout = RelationLayout::decode(WIRE.as_bytes())?;
        for index in 0..ORDER.len() {
            for (requirement, expected) in [
                (Requirement::Required, MaskPolicy::KnownOnly),
                (Requirement::Optional, MaskPolicy::KnownUnknownConflicting),
                (Requirement::Forbidden, MaskPolicy::AbsentOnly),
            ] {
                for masks in [
                    MaskPolicy::KnownOnly,
                    MaskPolicy::KnownUnknownConflicting,
                    MaskPolicy::AbsentOnly,
                ] {
                    let mut candidate = layout.clone();
                    candidate.fields[index].requirement = requirement;
                    candidate.fields[index].masks = masks;
                    let result = candidate.compile(candidate.digest()?);
                    if masks != expected {
                        assert_eq!(result, Err(LinkError::Contract));
                        continue;
                    }
                    let field = result?.fields()[index];
                    for mask in [Mask::Unknown, Mask::Conflicting] {
                        assert_eq!(field.accepts(mask, 0), requirement == Requirement::Optional);
                        assert!(!field.accepts(mask, 1));
                    }
                    let forbidden = requirement == Requirement::Forbidden;
                    assert_eq!(field.accepts(Mask::Absent, 0), forbidden);
                    assert!(!field.accepts(Mask::Absent, 1));
                    assert_eq!(field.accepts(Mask::Known, 1), !forbidden);
                }
            }
        }
        Ok(())
    }
}
