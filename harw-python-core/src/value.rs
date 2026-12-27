//! Values that appear in a plan: literals, references and expressions.

use std::fmt;
use std::num::NonZeroU32;
use std::str::FromStr;

use harw_digest::ContentDigest;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::PyError;
use crate::ids::{ArtifactId, ColumnName, FileRef, LiveObjectId, MediaType, StepId};
use crate::ir::named_fields;

/// Longest accepted decimal text of a float in bytes.
pub const MAX_FLOAT_TEXT: usize = 64;

/// A finite 64-bit float. Negative zero is stored as zero, so equal numbers
/// have one representation and one digest.
///
/// The wire form is decimal text, not a JSON number (see the crate docs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FiniteF64(f64);

// Sound because NaN cannot be constructed.
impl Eq for FiniteF64 {}

impl FiniteF64 {
    /// Accepts a finite number.
    ///
    /// # Errors
    /// [`PyError::InvalidNumber`] for NaN and infinities.
    pub fn new(value: f64) -> Result<Self, PyError> {
        if !value.is_finite() {
            return Err(PyError::InvalidNumber);
        }
        // `-0.0 + 0.0` is `0.0`; every other value is unchanged.
        Ok(Self(value + 0.0))
    }

    /// The number.
    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }
}

impl fmt::Display for FiniteF64 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `{:e}` is the shortest text that reads back to the same bits and
        // stays short for very large and very small numbers.
        write!(f, "{:e}", self.0)
    }
}

impl FromStr for FiniteF64 {
    type Err = PyError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let plain = text.len() <= MAX_FLOAT_TEXT
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E'));
        if !plain {
            return Err(PyError::InvalidNumber);
        }
        Self::new(text.parse().map_err(|_| PyError::InvalidNumber)?)
    }
}

impl Serialize for FiniteF64 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for FiniteF64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

/// A constant. `Int(1)` and `Float(1.0)` are different values; nothing is
/// converted implicitly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Literal {
    /// A truth value.
    Bool(bool),
    /// A 64-bit integer.
    Int(i64),
    /// A finite float.
    Float(FiniteF64),
    /// Any Unicode text. Renderers must escape it.
    Text(String),
}

impl Literal {
    /// The type of this constant.
    #[must_use]
    pub const fn scalar_type(&self) -> ScalarType {
        match self {
            Self::Bool(_) => ScalarType::Bool,
            Self::Int(_) => ScalarType::Int,
            Self::Float(_) => ScalarType::Float,
            Self::Text(_) => ScalarType::Text,
        }
    }
}

/// Type of a [`Literal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScalarType {
    /// `bool`
    Bool,
    /// 64-bit integer
    Int,
    /// Finite 64-bit float
    Float,
    /// Unicode text
    Text,
}

/// What a step consumes or produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ValueType {
    /// A constant.
    Scalar(ScalarType),
    /// A workspace file named by the plan.
    File,
    /// An immutable artifact, stored earlier or produced by a step.
    Artifact,
    /// A table that lives inside the worker.
    Dataset,
}

named_fields! {
    /// An exact, immutable artifact version, as the draft *claims* it.
    ///
    /// Nothing here compares the digest and the size with a store. The host does
    /// that for every [`requested_artifacts`](crate::CheckedDraft::requested_artifacts)
    /// entry, before a review and again before dispatch.
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
    pub struct ArtifactRef {
        /// Which artifact.
        pub id: ArtifactId,
        /// Which version of it.
        pub version: NonZeroU32,
        /// Digest of the content.
        pub digest: ContentDigest,
        /// Declared media type.
        pub media_type: MediaType,
        /// Size of the content.
        pub size_bytes: u64,
    }
}

/// Where an input value comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueRef {
    /// A constant in the plan.
    Literal(Literal),
    /// A requested workspace file. Its content is pinned by
    /// [`freeze`](crate::freeze).
    File(FileRef),
    /// An exact stored artifact, as claimed by the draft.
    Artifact(ArtifactRef),
    /// The result of another step.
    Step(StepId),
    /// An object in a running interpreter. Refused by schema version 1.
    Live(LiveObjectId),
}

/// A row expression. It is data and is never evaluated as source text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Expr {
    /// The value of a column.
    Column(ColumnName),
    /// A constant.
    Literal(Literal),
    /// Equality of two values. Each side is a column or a literal.
    #[serde(deserialize_with = "named_operands")]
    Eq {
        /// Left side.
        left: Box<Expr>,
        /// Right side.
        right: Box<Expr>,
    },
    /// True if all of at least two conditions are true.
    And(Vec<Expr>),
    /// True if any of at least two conditions is true.
    Or(Vec<Expr>),
    /// True if the column has no value in this row.
    IsNull(ColumnName),
}

/// Reads the two sides of [`Expr::Eq`] from named fields only.
fn named_operands<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<(Box<Expr>, Box<Expr>), D::Error> {
    let Operands { left, right } = Deserialize::deserialize(deserializer)?;
    Ok((left, right))
}

named_fields! {
    #[derive(Serialize)]
    struct Operands {
        left: Box<Expr>,
        right: Box<Expr>,
    }
}

/// The value of an operation argument.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArgValue {
    /// A constant.
    Literal(Literal),
    /// One column.
    Column(ColumnName),
    /// Several columns, in this order and without repetition.
    Columns(Vec<ColumnName>),
    /// A condition on a row.
    Expr(Expr),
}
