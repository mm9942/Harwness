use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

pub const MAX_NAMESPACE_DEPTH: usize = 16;
pub const MAX_NAMESPACE_SEGMENT_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespaceError {
    InvalidSegment,
    SegmentTooLong,
    DepthLimit,
}

impl fmt::Display for NamespaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidSegment => "invalid namespace segment",
            Self::SegmentTooLong => "namespace segment exceeds byte limit",
            Self::DepthLimit => "namespace path exceeds depth limit",
        })
    }
}
impl std::error::Error for NamespaceError {}

/// One relative component, never an ambient filesystem path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NamespaceSegment(String);

impl NamespaceSegment {
    /// Rejects separators, traversal, control characters and oversized input.
    pub fn new(value: impl AsRef<str>) -> Result<Self, NamespaceError> {
        let value = value.as_ref();
        if value.len() > MAX_NAMESPACE_SEGMENT_BYTES {
            return Err(NamespaceError::SegmentTooLong);
        }
        if value.is_empty()
            || value == "."
            || value == ".."
            || !value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(NamespaceError::InvalidSegment);
        }
        Ok(Self(value.to_owned()))
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl TryFrom<String> for NamespaceSegment {
    type Error = NamespaceError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}
impl From<NamespaceSegment> for String {
    fn from(value: NamespaceSegment) -> Self {
        value.0
    }
}

/// Nonempty hierarchy of validated components. Ancestry is component-wise,
/// and therefore `root-other` never belongs to `root`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct NamespacePath(Vec<NamespaceSegment>);

impl NamespacePath {
    #[must_use]
    pub fn root(segment: NamespaceSegment) -> Self {
        Self(vec![segment])
    }

    /// Adds one component without changing the existing path.
    pub fn child(&self, segment: NamespaceSegment) -> Result<Self, NamespaceError> {
        if self.0.len() >= MAX_NAMESPACE_DEPTH {
            return Err(NamespaceError::DepthLimit);
        }
        let mut path = self.0.clone();
        path.push(segment);
        Ok(Self(path))
    }
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        (self.0.len() > 1).then(|| Self(self.0[..self.0.len() - 1].to_vec()))
    }
    #[must_use]
    pub fn depth(&self) -> usize {
        self.0.len()
    }
    #[must_use]
    pub fn segments(&self) -> &[NamespaceSegment] {
        &self.0
    }
    #[must_use]
    pub fn is_ancestor_of(&self, other: &Self) -> bool {
        self.0.len() < other.0.len() && other.0.starts_with(&self.0)
    }
    /// Equality or a strict ancestor relationship. This is not authorization.
    #[must_use]
    pub fn contains(&self, other: &Self) -> bool {
        other.0.starts_with(&self.0)
    }
}
impl FromStr for NamespacePath {
    type Err = NamespaceError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mut segments = Vec::new();
        for part in value.split('/') {
            if segments.len() == MAX_NAMESPACE_DEPTH {
                return Err(NamespaceError::DepthLimit);
            }
            segments.push(NamespaceSegment::new(part)?);
        }
        Ok(Self(segments))
    }
}
impl TryFrom<String> for NamespacePath {
    type Error = NamespaceError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}
impl From<NamespacePath> for String {
    fn from(value: NamespacePath) -> Self {
        value.to_string()
    }
}
impl fmt::Display for NamespacePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, segment) in self.0.iter().enumerate() {
            if index != 0 {
                f.write_str("/")?;
            }
            f.write_str(segment.as_str())?;
        }
        Ok(())
    }
}
