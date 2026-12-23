//! Where the files of a session live: beside all others, or in an isolated part.
//!
//! Spec: `docs/planning/pr180-persistent-uia/24-project-memory.md`, K2, K3, K10.
//!
//! # Layout
//! ```text
//! <root>/<id>.jsonl, …                      ordinary sessions, unchanged
//! <root>/.isolated/<PartId>/<id>.jsonl, …   sessions of one part, same file names
//! <root>/.isolated/routes/<id>.route.json   {"version":1,"session":…,"part":…}
//! ```
//! Directories are `0700`, route files `0600`. A route belongs to exactly one
//! sessions root.
//!
//! # Rules
//! - **The session decides first.** Every path function of this crate takes
//!   (root, session id) and asks [`session_part`]; no caller names a part to
//!   reach a session's files.
//! - **Bind before the first record.** [`bind_session`] makes the route durable
//!   before anything else is stored under the id. A session that already has
//!   records is never converted, and a route is never changed or removed: it
//!   stays as a tombstone after the part was deleted.
//! - **No fallback.** A route that is unreadable, or that contradicts the files
//!   on disk, is an error ([`SessionRouteError`] inside
//!   [`SessionStoreError::Io`] with `InvalidData`). It never looks like a
//!   missing session, because callers read that as "empty, start fresh".
//!
//! # Cost
//! A root without parts pays one `lstat` per resolution. The search for a lost
//! route runs only while a session has no ordinary transcript.

use std::fs::{DirBuilder, symlink_metadata};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use harw_fsutil::{OpenMode, is_symlink_loop, open_nofollow};
use harw_macros::HarwError;
use harw_types::SessionId;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::approval::APPROVALS_DIR;
use crate::durability::sync_parent_directory;
use crate::error::{SessionStoreError, SessionStoreResult};
use crate::meta::META_EXTENSION;
use crate::store::{TRANSCRIPT_EXT, persist_noclobber, safe_session_component};
use crate::title_seed::{TITLE_SEED_SUFFIX, present};

/// Directory below a sessions root that holds all parts and their routes.
const ISOLATED_DIR: &str = ".isolated";

/// Directory of the route files. Never a valid [`PartId`].
const ROUTES_DIR: &str = "routes";

const ROUTE_SUFFIX: &str = ".route.json";
const ROUTE_VERSION: u8 = 1;
const MAX_ROUTE_BYTES: u64 = 4096;

/// Length of a [`PartId`]: a SHA-256 digest in hexadecimal.
const PART_ID_LEN: usize = 64;

/// Why the location of a session could not be established.
///
/// Messages name neither the part nor a path.
#[derive(Debug, HarwError)]
pub enum SessionRouteError {
    /// The text is not a part id.
    #[msg("session part id must be 64 lower-case hexadecimal characters")]
    InvalidPartId,

    /// The route or its surroundings are unreadable, unsafe or contradictory.
    #[msg("session route cannot be verified: {detail}")]
    Unverifiable {
        /// Fixed reason without content.
        detail: &'static str,
    },

    /// The session keeps the part it was first bound to.
    #[msg("session is already bound to another part")]
    BoundElsewhere,

    /// Existing sessions are never converted.
    #[msg("session already has records outside the requested part")]
    AlreadyRecorded,
}

// `InvalidData` keeps a route fault apart from `NotFound` and `CorruptRecord`,
// which callers handle as an empty or a damaged session.
impl From<SessionRouteError> for SessionStoreError {
    fn from(error: SessionRouteError) -> Self {
        Self::Io(std::io::Error::new(ErrorKind::InvalidData, error))
    }
}

fn unverifiable(detail: &'static str) -> SessionStoreError {
    SessionRouteError::Unverifiable { detail }.into()
}

/// Identity of an isolated part: 64 lower-case hexadecimal characters.
///
/// The digest is computed by the caller; this crate only validates its form,
/// which also makes it safe as a directory name. There is no `Display`, and
/// `Debug` hides the value.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PartId(String);

impl PartId {
    /// # Errors
    /// [`SessionRouteError::InvalidPartId`] for any other form.
    pub fn parse(value: &str) -> Result<Self, SessionRouteError> {
        if value.len() != PART_ID_LEN
            || !value
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(SessionRouteError::InvalidPartId);
        }
        Ok(Self(value.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PartId {
    type Error = SessionRouteError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<PartId> for String {
    fn from(part: PartId) -> Self {
        part.0
    }
}

impl std::fmt::Debug for PartId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PartId(..)")
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Route {
    version: u8,
    session: SessionId,
    part: PartId,
}

/// The part `session` is bound to, `None` for an ordinary session.
///
/// # Errors
/// - [`SessionStoreError::UnsafeTranscriptPath`]: unsafe id, before any route
///   path is built.
/// - [`SessionRouteError::Unverifiable`]: the route is unreadable, its part is
///   missing, the session also has ordinary data, or a part holds data of a
///   session without a route.
/// - [`SessionStoreError::Io`]: any other read failure.
pub fn session_part(root: &Path, session: &SessionId) -> SessionStoreResult<Option<PartId>> {
    let name = safe_session_component(session)?;
    let isolated = root.join(ISOLATED_DIR);
    if !real_directory(&isolated)? {
        return Ok(None);
    }
    if let Some(part) = read_route(&isolated, session, name)? {
        if !real_directory(&isolated.join(part.as_str()))? {
            return Err(unverifiable("the part directory is missing"));
        }
        if has_data(root, name)? {
            return Err(unverifiable("the session also has ordinary data"));
        }
        return Ok(Some(part));
    }
    if present(&root.join(format!("{name}.{TRANSCRIPT_EXT}")))? {
        return Ok(None);
    }
    // Without a transcript this may be a bound session whose route was lost.
    for part in parts(root)? {
        if has_data(&isolated.join(part.as_str()), name)? {
            return Err(unverifiable("a part holds data without a route"));
        }
    }
    Ok(None)
}

/// Directory that holds all files of `session`: `root` itself or its part.
pub(crate) fn session_dir(root: &Path, session: &SessionId) -> SessionStoreResult<PathBuf> {
    Ok(match session_part(root, session)? {
        Some(part) => root.join(ISOLATED_DIR).join(part.as_str()),
        None => root.to_path_buf(),
    })
}

/// All parts below `root`, sorted.
pub(crate) fn parts(root: &Path) -> SessionStoreResult<Vec<PartId>> {
    let isolated = root.join(ISOLATED_DIR);
    if !real_directory(&isolated)? {
        return Ok(Vec::new());
    }
    let mut parts = Vec::new();
    for entry in std::fs::read_dir(&isolated)? {
        let entry = entry?;
        let Some(part) = entry
            .file_name()
            .to_str()
            .and_then(|name| PartId::parse(name).ok())
        else {
            continue;
        };
        if !entry.file_type()?.is_dir() {
            return Err(unverifiable("a part is not a real directory"));
        }
        parts.push(part);
    }
    parts.sort();
    Ok(parts)
}

/// Sessions directory of `part`, for work on the part as a whole such as
/// retention. `None` if no session was ever bound to it.
///
/// # Errors
/// [`SessionRouteError::Unverifiable`] if the part or its parent is not a real
/// directory, otherwise [`SessionStoreError::Io`].
pub fn part_sessions_root(root: &Path, part: &PartId) -> SessionStoreResult<Option<PathBuf>> {
    let isolated = root.join(ISOLATED_DIR);
    if !real_directory(&isolated)? {
        return Ok(None);
    }
    let directory = isolated.join(part.as_str());
    Ok(real_directory(&directory)?.then_some(directory))
}

/// Binds a new session to `part` for life.
///
/// Call this before the id is used for anything else. `Ok` means the route is
/// durable; repeating the call for the same part is allowed and completes an
/// interrupted attempt.
///
/// # Errors
/// - [`SessionRouteError::BoundElsewhere`]: the session belongs to another part.
/// - [`SessionRouteError::AlreadyRecorded`]: it already has ordinary data.
/// - Otherwise as [`session_part`], or a failed write.
///
/// # Concurrency
/// The route is created without overwriting, so exactly one of several
/// binders wins and the others see its result.
pub fn bind_session(root: &Path, session: &SessionId, part: &PartId) -> SessionStoreResult<()> {
    let name = safe_session_component(session)?;
    let isolated = root.join(ISOLATED_DIR);
    let routes = isolated.join(ROUTES_DIR);
    match session_part(root, session)? {
        // An earlier attempt may have failed between the rename and its fsync.
        Some(bound) if bound == *part => return sync_parent_directory(&routes),
        Some(_) => return Err(SessionRouteError::BoundElsewhere.into()),
        None => {}
    }
    if has_data(root, name)? {
        return Err(SessionRouteError::AlreadyRecorded.into());
    }

    std::fs::create_dir_all(root)?;
    create_private_directory(&isolated)?;
    create_private_directory(&routes)?;
    create_private_directory(&isolated.join(part.as_str()))?;
    sync_parent_directory(root)?;
    sync_parent_directory(&isolated)?;

    let route = serde_json::to_vec(&Route {
        version: ROUTE_VERSION,
        session: session.clone(),
        part: part.clone(),
    })?;
    match persist_noclobber(&routes.join(format!("{name}{ROUTE_SUFFIX}")), &route) {
        Ok(()) => {}
        // A concurrent binder was first; the check below reads its choice.
        Err(SessionStoreError::PersistTargetExists { .. }) => sync_parent_directory(&routes)?,
        Err(error) => return Err(error),
    }
    // Also detects an ordinary record written since the check above.
    match session_part(root, session)? {
        Some(bound) if bound == *part => Ok(()),
        Some(_) => Err(SessionRouteError::BoundElsewhere.into()),
        None => Err(unverifiable("the new route is not visible")),
    }
}

/// Sessions with a transcript, sorted by id.
///
/// `None` lists ordinary sessions only and never looks into parts;
/// `Some(part)` lists exactly that part. Symbolic links and names that are no
/// session id are skipped; a missing directory is an empty list.
///
/// # Errors
/// [`SessionRouteError::Unverifiable`] if a session found in the part is not
/// routed there, otherwise as [`session_part`].
pub fn list_sessions(root: &Path, part: Option<&PartId>) -> SessionStoreResult<Vec<SessionId>> {
    let directory = match part {
        None => root.to_path_buf(),
        Some(part) => match part_sessions_root(root, part)? {
            Some(directory) => directory,
            None => return Ok(Vec::new()),
        },
    };
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut sessions = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(session) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_suffix(TRANSCRIPT_EXT)?.strip_suffix('.'))
            .map(SessionId::from_str)
        else {
            continue;
        };
        if safe_session_component(&session).is_err() || !entry.file_type()?.is_file() {
            continue;
        }
        if part.is_some() && session_part(root, &session)?.as_ref() != part {
            return Err(unverifiable("a session is not routed to its part"));
        }
        sessions.push(session);
    }
    sessions.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    Ok(sessions)
}

/// Stand-in for the path functions that cannot report a route error.
///
/// The interior NUL makes every filesystem call on it, or on a path below it,
/// fail with `InvalidInput` before it reaches the disk. A merely unlikely name
/// would fail with `NotFound`, which callers take as proof of an empty session.
pub(crate) fn unusable_path(root: &Path) -> PathBuf {
    root.join(ISOLATED_DIR).join("unverified\0")
}

/// `path` for log lines and error texts: for a file of a part only what
/// follows the part directory, otherwise the whole path.
pub(crate) fn shown_path(path: &Path) -> std::path::Display<'_> {
    let mut shown = path;
    let mut rest = path.components();
    while let Some(component) = rest.next() {
        if component.as_os_str() == ISOLATED_DIR {
            rest.next();
            shown = rest.as_path();
        }
    }
    shown.display()
}

/// New temporary file in `directory` for an atomic write.
///
/// `tempfile` puts the full path into its error texts. Inside `.isolated` that
/// would name the part, so only the error kind is kept there. For the same
/// reason callers write through `as_file_mut`, never through the
/// `NamedTempFile` itself.
pub(crate) fn temp_file_in(directory: &Path) -> std::io::Result<NamedTempFile> {
    NamedTempFile::new_in(directory).map_err(|error| {
        if directory
            .components()
            .any(|component| component.as_os_str() == ISOLATED_DIR)
        {
            std::io::Error::from(error.kind())
        } else {
            error
        }
    })
}

// `NotADirectory`: `root` itself is a file. The caller then fails on its own
// path exactly as it does without parts.
fn real_directory(path: &Path) -> SessionStoreResult<bool> {
    match symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(true),
        Ok(_) => Err(unverifiable("an isolation entry is not a real directory")),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

fn create_private_directory(path: &Path) -> SessionStoreResult<()> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            if real_directory(path)? {
                Ok(())
            } else {
                Err(unverifiable("an isolation directory disappeared"))
            }
        }
        Err(error) => Err(error.into()),
    }
}

fn read_route(
    isolated: &Path,
    session: &SessionId,
    name: &str,
) -> SessionStoreResult<Option<PartId>> {
    let routes = isolated.join(ROUTES_DIR);
    if !real_directory(&routes)? {
        return Ok(None);
    }
    let path = routes.join(format!("{name}{ROUTE_SUFFIX}"));
    let file = match open_nofollow(&path, OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        // `open_nofollow` refuses links, FIFOs and devices with its own errors.
        Err(error)
            if is_symlink_loop(&error)
                || symlink_metadata(&path).is_ok_and(|metadata| !metadata.is_file()) =>
        {
            return Err(unverifiable("the route is not a regular file"));
        }
        Err(error) => return Err(error.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(unverifiable("the route is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_ROUTE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ROUTE_BYTES {
        return Err(unverifiable("the route is too large"));
    }
    let route: Route =
        serde_json::from_slice(&bytes).map_err(|_| unverifiable("the route is malformed"))?;
    if route.version != ROUTE_VERSION {
        return Err(unverifiable("the route has an unknown version"));
    }
    if route.session != *session {
        return Err(unverifiable("the route names another session"));
    }
    Ok(Some(route.part))
}

// Whether `directory` stores anything for the session. Lock and lease files do
// not count: they can remain from a call that stored nothing.
fn has_data(directory: &Path, name: &str) -> SessionStoreResult<bool> {
    for entry in [
        format!("{name}.{TRANSCRIPT_EXT}"),
        format!("{name}.{META_EXTENSION}"),
        format!("{name}{TITLE_SEED_SUFFIX}"),
        format!("{APPROVALS_DIR}/{name}"),
    ] {
        if present(&directory.join(entry))? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests;
