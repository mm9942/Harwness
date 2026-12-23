//! Validated identifiers of the project registry.
//!
//! All identifiers are lower-case hexadecimal and therefore safe as directory
//! names. `Debug` hides the value, so records that contain them can be logged
//! without revealing which project or assistant is meant.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{ProjectMemoryError, ProjectMemoryResult};
use crate::paths::is_valid_profile_name;

/// Source of the random identifiers.
const RANDOM_SOURCE: &str = "/dev/urandom";

/// Domain separation of [`PartId::derive`].
const PART_DOMAIN: &[u8] = b"harw-project-part/v1\0";

/// Longest assistant instance or definition name in a [`UiaPrincipal`].
const MAX_PRINCIPAL_FIELD_BYTES: usize = 256;

macro_rules! hex_id {
    ($(#[$doc:meta])* $name:ident, $len:literal, $kind:literal) => {
        $(#[$doc])*
        #[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// The hexadecimal text.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = ProjectMemoryError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                if value.len() == $len && is_lower_hex(&value) {
                    Ok(Self(value))
                } else {
                    Err(ProjectMemoryError::InvalidId { kind: $kind })
                }
            }
        }

        impl FromStr for $name {
            type Err = ProjectMemoryError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                Self::try_from(value.to_owned())
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> Self {
                id.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "(..)"))
            }
        }
    };
}

hex_id!(
    /// Random, stable identity of a project, independent of its folder:
    /// 32 lower-case hexadecimal characters.
    ProjectId,
    32,
    "project"
);
hex_id!(
    /// Identity of the isolated part of one (UIA, project) pair: a digest of
    /// 64 lower-case hexadecimal characters.
    PartId,
    64,
    "project part"
);
hex_id!(
    /// Random identity of one journaled create, relink or delete operation:
    /// 32 lower-case hexadecimal characters.
    OperationId,
    32,
    "operation"
);

impl ProjectId {
    /// Draws a new identity from the operating system.
    ///
    /// # Errors
    /// The random source cannot be read; there is no weaker fallback.
    pub fn random() -> ProjectMemoryResult<Self> {
        random_hex().map(Self)
    }
}

impl OperationId {
    /// Draws a new identity from the operating system.
    ///
    /// # Errors
    /// The random source cannot be read; there is no weaker fallback.
    pub fn random() -> ProjectMemoryResult<Self> {
        random_hex().map(Self)
    }
}

impl PartId {
    /// The part of `principal` in `project`. The same pair always has the same
    /// part; every other pair has another one.
    #[must_use]
    pub fn derive(project: &ProjectId, principal: &UiaPrincipal) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(PART_DOMAIN);
        hasher.update(project.as_str().as_bytes());
        principal.update(&mut hasher);
        Self(hasher.finalize().to_hex().to_string())
    }
}

/// The assistant whose memory is meant. Never a display name.
///
/// Build it with the constructors; every registry function validates it again.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum UiaPrincipal {
    /// A hosted assistant instance.
    Hosted {
        /// Its stable instance ID.
        instance: String,
    },
    /// A UIA definition that runs locally in a profile.
    LocalDefinition {
        /// The profile.
        profile: String,
        /// The definition name.
        definition: String,
    },
    /// The profile itself, when no UIA is active.
    ProfileRoot {
        /// The profile.
        profile: String,
    },
}

impl UiaPrincipal {
    /// # Errors
    /// [`ProjectMemoryError::InvalidPrincipal`] for an unusable instance ID.
    pub fn hosted(instance: impl Into<String>) -> ProjectMemoryResult<Self> {
        Self::Hosted {
            instance: instance.into(),
        }
        .validated()
    }

    /// # Errors
    /// [`ProjectMemoryError::InvalidPrincipal`] for an unusable name.
    pub fn local_definition(
        profile: impl Into<String>,
        definition: impl Into<String>,
    ) -> ProjectMemoryResult<Self> {
        Self::LocalDefinition {
            profile: profile.into(),
            definition: definition.into(),
        }
        .validated()
    }

    /// # Errors
    /// [`ProjectMemoryError::InvalidPrincipal`] for an unusable profile name.
    pub fn profile_root(profile: impl Into<String>) -> ProjectMemoryResult<Self> {
        Self::ProfileRoot {
            profile: profile.into(),
        }
        .validated()
    }

    /// The profile the principal lives in; `None` for a hosted instance.
    #[must_use]
    pub fn profile(&self) -> Option<&str> {
        match self {
            Self::Hosted { .. } => None,
            Self::LocalDefinition { profile, .. } | Self::ProfileRoot { profile } => Some(profile),
        }
    }

    /// Hashes the variant and its fields. Changing this moves every part.
    pub(super) fn update(&self, hasher: &mut blake3::Hasher) {
        match self {
            Self::Hosted { instance } => {
                hasher.update(&[1]);
                update_field(hasher, instance.as_bytes());
            }
            Self::LocalDefinition {
                profile,
                definition,
            } => {
                hasher.update(&[2]);
                update_field(hasher, profile.as_bytes());
                update_field(hasher, definition.as_bytes());
            }
            Self::ProfileRoot { profile } => {
                hasher.update(&[3]);
                update_field(hasher, profile.as_bytes());
            }
        }
    }

    fn validated(self) -> ProjectMemoryResult<Self> {
        self.validate()?;
        Ok(self)
    }

    /// The variants are public, so stored and passed values are checked again.
    pub(crate) fn validate(&self) -> ProjectMemoryResult<()> {
        let valid = match self {
            Self::Hosted { instance } => is_valid_field(instance),
            Self::LocalDefinition {
                profile,
                definition,
            } => is_valid_profile_name(profile) && is_valid_field(definition),
            Self::ProfileRoot { profile } => is_valid_profile_name(profile),
        };
        if valid {
            Ok(())
        } else {
            Err(ProjectMemoryError::InvalidPrincipal)
        }
    }
}

impl fmt::Debug for UiaPrincipal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Hosted { .. } => "Hosted(..)",
            Self::LocalDefinition { .. } => "LocalDefinition(..)",
            Self::ProfileRoot { .. } => "ProfileRoot(..)",
        })
    }
}

fn is_valid_field(value: &str) -> bool {
    (1..=MAX_PRINCIPAL_FIELD_BYTES).contains(&value.len()) && !value.chars().any(char::is_control)
}

fn is_lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Hashes a field with its length (`u64` little-endian), so that neighbouring
/// fields cannot be shifted into each other.
pub(super) fn update_field(hasher: &mut blake3::Hasher, field: &[u8]) {
    let len = u64::try_from(field.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(field);
}

/// 16 random bytes as 32 lower-case hexadecimal characters.
fn random_hex() -> ProjectMemoryResult<String> {
    let mut bytes = [0_u8; 16];
    File::open(Path::new(RANDOM_SOURCE))
        .and_then(|mut source| source.read_exact(&mut bytes))
        .map_err(|error| ProjectMemoryError::io(RANDOM_SOURCE, error))?;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        for nibble in [byte >> 4, byte & 0x0f] {
            text.push(char::from_digit(u32::from(nibble), 16).unwrap_or('0'));
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestResult;

    #[test]
    fn ids_accept_only_their_exact_form() -> TestResult {
        let text = "0123456789abcdef0123456789abcdef";
        let id: ProjectId = text.parse()?;
        assert_eq!(id.as_str(), text);
        assert_eq!(id.to_string(), text);
        let long = text.repeat(2);
        assert_eq!(long.parse::<PartId>()?.to_string(), long);

        for bad in [
            "",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdef0",
            "0123456789ABCDEF0123456789ABCDEF",
            "0123456789abcdef0123456789abcdeg",
            "../3456789abcdef0123456789abcdef",
        ] {
            assert!(bad.parse::<ProjectId>().is_err(), "{bad:?}");
            assert!(bad.parse::<OperationId>().is_err(), "{bad:?}");
            assert!(bad.parse::<PartId>().is_err(), "{bad:?}");
        }
        Ok(())
    }

    #[test]
    fn debug_and_errors_hide_the_value() -> TestResult {
        let id = ProjectId::random()?;
        assert_eq!(format!("{id:?}"), "ProjectId(..)");
        let principal = UiaPrincipal::hosted("private-instance")?;
        assert_eq!(format!("{principal:?}"), "Hosted(..)");
        let Err(error) = "secret-value".parse::<ProjectId>() else {
            return Err(crate::test_support::TestError::Missing("parse error"));
        };
        assert!(!error.to_string().contains("secret-value"));
        Ok(())
    }

    #[test]
    fn random_ids_are_valid_and_differ() -> TestResult {
        let first = ProjectId::random()?;
        let second = ProjectId::random()?;
        assert_ne!(first, second);
        assert_eq!(first.as_str().parse::<ProjectId>()?, first);
        assert_eq!(OperationId::random()?.as_str().len(), 32);
        Ok(())
    }

    #[test]
    fn part_id_is_stable_and_separates_project_principal_and_variant() -> TestResult {
        let project: ProjectId = "0123456789abcdef0123456789abcdef".parse()?;
        let other: ProjectId = "fedcba9876543210fedcba9876543210".parse()?;
        let principals = [
            UiaPrincipal::profile_root("work")?,
            UiaPrincipal::hosted("work")?,
            UiaPrincipal::local_definition("work", "mia")?,
            UiaPrincipal::local_definition("wor", "kmia")?,
            UiaPrincipal::profile_root("private")?,
        ];
        let mut seen = std::collections::BTreeSet::new();
        for project in [&project, &other] {
            for principal in &principals {
                let part = PartId::derive(project, principal);
                assert_eq!(part, PartId::derive(project, principal));
                assert_eq!(part.as_str().parse::<PartId>()?, part);
                assert!(seen.insert(part), "every pair needs its own part");
            }
        }
        Ok(())
    }

    #[test]
    fn principals_reject_unusable_names() {
        assert!(UiaPrincipal::hosted("").is_err());
        assert!(UiaPrincipal::hosted("a\nb").is_err());
        assert!(UiaPrincipal::hosted("x".repeat(257)).is_err());
        assert!(UiaPrincipal::profile_root("../escape").is_err());
        assert!(UiaPrincipal::local_definition("default", "").is_err());
        assert!(
            UiaPrincipal::ProfileRoot {
                profile: "a/b".to_owned()
            }
            .validate()
            .is_err()
        );
    }
}
