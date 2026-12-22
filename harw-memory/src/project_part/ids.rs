//! Geprüfte Kennungen für Projekte und Projektanteile.
//!
//! Beide Typen nehmen nur bereits vergebene Werte entgegen; Erzeugung und
//! Ableitung liegen in `harw-home`. Ein abgelehnter Wert erscheint nie in der
//! Fehlermeldung.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::ProjectPartError;

/// `true`, wenn `value` aus genau `len` Zeichen `0-9a-f` besteht.
pub(super) fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Stabile Kennung eines Projekts: 32 Zeichen `0-9a-f`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ProjectId(String);

impl ProjectId {
    /// Länge der Kennung in Zeichen.
    const LEN: usize = 32;

    /// Prüft und übernimmt eine Kennung.
    ///
    /// # Errors
    /// [`ProjectPartError::InvalidId`] bei falscher Länge oder anderen Zeichen.
    pub fn parse(value: &str) -> Result<Self, ProjectPartError> {
        Self::try_from(value.to_owned())
    }

    /// Die Kennung als Text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ProjectId {
    type Error = ProjectPartError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if is_lower_hex(&value, Self::LEN) {
            Ok(Self(value))
        } else {
            Err(ProjectPartError::InvalidId { kind: "project" })
        }
    }
}

impl From<ProjectId> for String {
    fn from(id: ProjectId) -> Self {
        id.0
    }
}

impl fmt::Display for ProjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Kennung des Anteils einer UIA an einem Projekt: 64 Zeichen `0-9a-f`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PartId(String);

impl PartId {
    /// Länge der Kennung in Zeichen.
    const LEN: usize = 64;

    /// Prüft und übernimmt eine Kennung.
    ///
    /// # Errors
    /// [`ProjectPartError::InvalidId`] bei falscher Länge oder anderen Zeichen.
    pub fn parse(value: &str) -> Result<Self, ProjectPartError> {
        Self::try_from(value.to_owned())
    }

    /// Die Kennung als Text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PartId {
    type Error = ProjectPartError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if is_lower_hex(&value, Self::LEN) {
            Ok(Self(value))
        } else {
            Err(ProjectPartError::InvalidId { kind: "part" })
        }
    }
}

impl From<PartId> for String {
    fn from(id: PartId) -> Self {
        id.0
    }
}

impl fmt::Display for PartId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
