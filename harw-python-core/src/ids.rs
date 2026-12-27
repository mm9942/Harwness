//! Validated names. A value of one of these types always satisfies its rule,
//! whether it was built in Rust or decoded.

use std::fmt;
use std::num::NonZeroU32;
use std::str::FromStr;

use harw_digest::ContentDigest;
use harw_macros::{HarwError, HarwId};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Longest token-like identifier in bytes.
const MAX_TOKEN: usize = 128;
/// Longest step or parameter name in bytes.
const MAX_NAME: usize = 64;
/// Longest column name in bytes.
const MAX_COLUMN: usize = 256;
/// Longest workspace-relative path in bytes.
const MAX_PATH: usize = 1024;
/// Longest single path component in bytes.
const MAX_PATH_COMPONENT: usize = 255;

/// Which kind of name was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdKind {
    /// [`StepId`]
    Step,
    /// [`ArgName`]
    Parameter,
    /// [`OperationName`]
    OperationName,
    /// [`OperationId`]
    Operation,
    /// [`EnvRevisionId`]
    EnvRevision,
    /// [`ArtifactId`]
    Artifact,
    /// [`LiveObjectId`]
    LiveObject,
    /// [`AdapterId`]
    Adapter,
    /// [`PlanId`]
    Plan,
    /// [`MediaType`]
    MediaType,
    /// [`ColumnName`]
    Column,
    /// [`FileRef`]
    File,
    /// [`HostName`]
    Host,
}

impl IdKind {
    const fn describe(self) -> &'static str {
        match self {
            Self::Step => "step id",
            Self::Parameter => "parameter name",
            Self::OperationName => "operation name",
            Self::Operation => "operation id (expected `name@version`)",
            Self::EnvRevision => "environment revision",
            Self::Artifact => "artifact id",
            Self::LiveObject => "live object id",
            Self::Adapter => "adapter id",
            Self::Plan => "plan id",
            Self::MediaType => "media type",
            Self::Column => "column name",
            Self::File => "workspace-relative file path",
            Self::Host => "host name",
        }
    }
}

impl fmt::Display for IdKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.describe())
    }
}

/// A refused name. The rejected text is not kept, because it is untrusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, HarwError)]
pub enum InvalidId {
    /// The value breaks the rule of its kind.
    #[msg("invalid {kind}")]
    Malformed {
        /// The kind of name.
        kind: IdKind,
    },
}

/// `Result` with [`InvalidId`].
pub type InvalidIdResult<T> = Result<T, InvalidId>;

fn ensure(kind: IdKind, ok: bool) -> InvalidIdResult<()> {
    if ok {
        Ok(())
    } else {
        Err(InvalidId::Malformed { kind })
    }
}

/// `[a-z][a-z0-9_]*`, optionally with `-`.
fn is_name(value: &str, hyphen: bool) -> bool {
    value.len() <= MAX_NAME
        && value.starts_with(|c: char| c.is_ascii_lowercase())
        && value.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || (hyphen && b == b'-')
        })
}

/// `[A-Za-z0-9][A-Za-z0-9._@+-]*`.
fn is_token(value: &str) -> bool {
    value.len() <= MAX_TOKEN
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'@' | b'+' | b'-'))
}

fn check_step(value: &str) -> InvalidIdResult<()> {
    ensure(IdKind::Step, is_name(value, true))
}

fn check_parameter(value: &str) -> InvalidIdResult<()> {
    ensure(IdKind::Parameter, is_name(value, false))
}

fn check_operation_name(value: &str) -> InvalidIdResult<()> {
    ensure(
        IdKind::OperationName,
        value.len() <= MAX_TOKEN
            && value.contains('.')
            && value.split('.').all(|part| is_name(part, false)),
    )
}

fn check_env(value: &str) -> InvalidIdResult<()> {
    ensure(IdKind::EnvRevision, is_token(value))
}

fn check_artifact(value: &str) -> InvalidIdResult<()> {
    ensure(IdKind::Artifact, is_token(value))
}

fn check_live(value: &str) -> InvalidIdResult<()> {
    ensure(IdKind::LiveObject, is_token(value))
}

fn check_adapter(value: &str) -> InvalidIdResult<()> {
    ensure(IdKind::Adapter, is_token(value))
}

fn check_plan(value: &str) -> InvalidIdResult<()> {
    ensure(IdKind::Plan, is_token(value))
}

fn check_media_type(value: &str) -> InvalidIdResult<()> {
    let part = |text: &str| {
        text.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
            && text.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-')
            })
    };
    ensure(
        IdKind::MediaType,
        value.len() <= MAX_TOKEN
            && value
                .split_once('/')
                .is_some_and(|(kind, subtype)| part(kind) && part(subtype)),
    )
}

/// Whether a name shows every character it contains.
///
/// `harw_untrusted_text` leaves marks and fillers alone because they occur in
/// running text. In a name that a person approves they would make two different
/// names look the same.
fn is_visible(value: &str) -> bool {
    harw_untrusted_text::is_clean(value)
        && !value.contains(|c: char| {
            matches!(
                c,
                '\u{034f}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{180b}'
                    ..='\u{180f}' | '\u{3164}' | '\u{ffa0}'
            )
        })
}

fn check_column(value: &str) -> InvalidIdResult<()> {
    ensure(
        IdKind::Column,
        !value.is_empty() && value.len() <= MAX_COLUMN && is_visible(value),
    )
}

fn check_file(value: &str) -> InvalidIdResult<()> {
    let component = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part.len() <= MAX_PATH_COMPONENT
            // `a.csv ` and `a.csv` look the same in a review.
            && part.trim() == part
    };
    // `C:x` is a drive-relative path on Windows and has no use here.
    let drive = value.as_bytes().get(1) == Some(&b':');
    ensure(
        IdKind::File,
        value.len() <= MAX_PATH
            && !drive
            && !value.contains('\\')
            && is_visible(value)
            && value.split('/').all(component),
    )
}

fn check_host(value: &str) -> InvalidIdResult<()> {
    let label = |part: &str| {
        !part.is_empty()
            && part.len() <= 63
            && !part.starts_with('-')
            && !part.ends_with('-')
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    // The last label of a host name starts with a letter; this keeps IP
    // literals out in every spelling (`127.0.0.1`, `2130706433`, `0x7f.1`).
    let named = value
        .rsplit('.')
        .next()
        .is_some_and(|last| last.starts_with(|c: char| c.is_ascii_lowercase()));
    ensure(
        IdKind::Host,
        value.len() <= 253 && named && value.split('.').all(label),
    )
}

macro_rules! string_id {
    ($(#[$doc:meta])* $name:ident, $check:literal) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, HarwId)]
        #[serde(transparent)]
        #[harw_id(error = "crate::ids::InvalidId", validate = $check)]
        pub struct $name(String);

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Self::try_new(String::deserialize(deserializer)?).map_err(de::Error::custom)
            }
        }
    };
}

string_id!(
    /// Names one step of a plan: `[a-z][a-z0-9_-]*`, at most 64 bytes.
    StepId,
    "check_step"
);
string_id!(
    /// Names an input or argument of an operation: `[a-z][a-z0-9_]*`, at most
    /// 64 bytes.
    ArgName,
    "check_parameter"
);
string_id!(
    /// Dotted operation name such as `dataset.filter`, at most 128 bytes.
    OperationName,
    "check_operation_name"
);
string_id!(
    /// Names an immutable environment revision, for example `analysis@rev3`.
    EnvRevisionId,
    "check_env"
);
string_id!(
    /// Names a stored artifact.
    ArtifactId,
    "check_artifact"
);
string_id!(
    /// Names an object in a running interpreter. Refused by schema version 1.
    LiveObjectId,
    "check_live"
);
string_id!(
    /// Names the implementation that carries out an operation.
    AdapterId,
    "check_adapter"
);
string_id!(
    /// Names a stored plan record. It identifies the record, not its content;
    /// the content is identified by [`PlanDigest`].
    PlanId,
    "check_plan"
);
string_id!(
    /// Lowercase media type without parameters, for example `text/csv`.
    MediaType,
    "check_media_type"
);
string_id!(
    /// Name of a table column: 1 to 256 bytes without invisible characters.
    ColumnName,
    "check_column"
);
string_id!(
    /// A workspace-relative path as the plan *requests* it.
    ///
    /// Components are separated by `/`. Absolute paths, `.`, `..`, empty
    /// components, backslashes, drive prefixes, invisible characters and spaces
    /// around a component are refused. This says nothing about the real file:
    /// links, existence and permission are checked by whoever resolves the
    /// request.
    FileRef,
    "check_file"
);
string_id!(
    /// Lowercase DNS name. IP literals are refused.
    HostName,
    "check_host"
);

/// One version of an operation, written `name@version`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OperationId {
    // Visible to the crate so that the digest can take the struct apart.
    pub(crate) name: OperationName,
    pub(crate) version: NonZeroU32,
}

impl OperationId {
    /// Combines a name and a version.
    #[must_use]
    pub const fn new(name: OperationName, version: NonZeroU32) -> Self {
        Self { name, version }
    }

    /// The name without the version.
    #[must_use]
    pub const fn name(&self) -> &OperationName {
        &self.name
    }

    /// The version, starting at 1.
    #[must_use]
    pub const fn version(&self) -> NonZeroU32 {
        self.version
    }
}

impl fmt::Display for OperationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.name, self.version)
    }
}

impl FromStr for OperationId {
    type Err = InvalidId;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let malformed = InvalidId::Malformed {
            kind: IdKind::Operation,
        };
        let (name, version) = value.split_once('@').ok_or(malformed)?;
        let name = OperationName::try_new(name)?;
        // One spelling per version: no sign and no leading zero.
        if !version.bytes().all(|b| b.is_ascii_digit()) || version.starts_with('0') {
            return Err(malformed);
        }
        let version = version.parse().map_err(|_| malformed)?;
        Ok(Self { name, version })
    }
}

impl Serialize for OperationId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for OperationId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

/// Identity of a frozen plan: draft, contracts and resolved bindings.
///
/// Decoding one from the wire yields a *claim*. It becomes meaningful only by
/// comparison with a digest computed here
/// ([`FrozenPlan::ensure_digest`](crate::FrozenPlan::ensure_digest)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PlanDigest(pub(crate) ContentDigest);

impl PlanDigest {
    /// The raw digest.
    #[must_use]
    pub const fn as_content_digest(&self) -> &ContentDigest {
        &self.0
    }
}

impl fmt::Display for PlanDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
