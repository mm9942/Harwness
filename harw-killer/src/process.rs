//! Read procfs metadata, match selectors, and bind selections to kernel handles.
//!
//! Metadata is an owned observation, not an atomic kernel snapshot. Selection
//! brackets pidfd acquisition with identity checks and retains the handle. This
//! module creates no threads or locks and never sends a signal. Optional metadata
//! failures are logged; missing required identity data prevents selection.
//! Requested selectors that led to no target are reported with their reason.
//!
//! # Examples
//! ```no_run
//! let status = std::process::Command::new("killer")
//!     .args(["-p", "cargo", "--dry-run", "--uid", "1000"])
//!     .status()?;
//! # Ok::<(), std::io::Error>(())
//! ```

use crate::{
    cli::Cli,
    error::{Error, Result},
    pidfd::PidFd,
    types::{Process, SkipReason, Skipped, Target},
};
use std::{collections::HashSet, fs, io, path::Path};

/// Longest kernel comm name in bytes (TASK_COMM_LEN without its NUL).
const COMM_BYTES: usize = 15;

/// Parse PPID, kernel start ticks and comm without splitting the comm contents.
///
/// The final closing parenthesis delimits comm, which may itself contain spaces,
/// parentheses or newlines. Input is borrowed; only the resulting comm is owned.
/// # Errors
/// Returns ProcFormat for missing fields, Parse for invalid integers, and
/// IdentityChanged if the record identifies a different PID.
/// # Returns and ownership
/// Returns owned `(parent_pid, start_ticks, comm)` values; `text` remains borrowed.
/// Performs no I/O and creates no threads or locks.
/// # Examples
/// ```ignore
/// let record = format!("42 (cargo) S 7 {} 123", ["0"; 17].join(" "));
/// let (parent, ticks, name) = crate::process::stat(42, &record)?;
/// assert_eq!((parent, ticks, name.as_str()), (7, 123, "cargo"));
/// # Ok::<(), crate::error::Error>(())
/// ```
pub(crate) fn stat(pid: u32, text: &str) -> Result<(u32, u64, String)> {
    let open = text.find('(').ok_or(Error::ProcFormat {
        pid,
        field: "comm opening delimiter",
    })?;
    let close = text.rfind(')').ok_or(Error::ProcFormat {
        pid,
        field: "comm closing delimiter",
    })?;
    if close <= open {
        return Err(Error::ProcFormat {
            pid,
            field: "comm delimiters",
        });
    }
    let input = text[..open].trim();
    let record_pid: u32 = input.parse().map_err(|source| Error::Parse {
        field: "stat PID",
        input: input.to_owned(),
        source,
    })?;
    if record_pid != pid {
        return Err(Error::IdentityChanged { pid });
    }
    let mut fields = text[close + 1..].split_whitespace();
    let state = fields.next().ok_or(Error::ProcFormat {
        pid,
        field: "state",
    })?;
    if state.len() != 1 {
        return Err(Error::ProcFormat {
            pid,
            field: "state",
        });
    }
    let ppid_input = fields
        .next()
        .ok_or(Error::ProcFormat { pid, field: "PPID" })?;
    let ppid = ppid_input.parse().map_err(|source| Error::Parse {
        field: "PPID",
        input: ppid_input.to_owned(),
        source,
    })?;
    // After state (field 3) and PPID (field 4), starttime (field 22) is offset 17.
    let start_input = fields.nth(17).ok_or(Error::ProcFormat {
        pid,
        field: "start ticks",
    })?;
    let start_ticks = start_input.parse().map_err(|source| Error::Parse {
        field: "start ticks",
        input: start_input.to_owned(),
        source,
    })?;
    Ok((ppid, start_ticks, text[open + 1..close].to_owned()))
}

/// Read required identity fields and best-effort display metadata for one PID.
///
/// Executable access may be denied for foreign owners or absent for kernel
/// threads; then the kernel comm is used. Unreadable argv becomes an empty string,
/// so command-line selectors cannot accidentally match the executable fallback.
/// A name that is not UTF-8 is decoded lossily and never fails the snapshot.
/// # Errors
/// Required stat/status I/O and parsing failures are contextual application errors.
/// # Returns and ownership
/// Returns an owned process snapshot; the numeric PID is only an inspection key.
/// Blocking procfs reads execute on the calling thread without locks or workers.
/// # Examples
/// ```ignore
/// let snapshot = crate::process::read(std::process::id())?;
/// assert_eq!(snapshot.pid, std::process::id());
/// # Ok::<(), crate::error::Error>(())
/// ```
pub(crate) fn read(pid: u32) -> Result<Process> {
    let base = Path::new("/proc").join(pid.to_string());
    let stat_path = base.join("stat");
    // Only comm can hold non-UTF-8 bytes; numbers and delimiters are ASCII.
    let contents = fs::read(&stat_path)
        .map_err(|source| Error::io("read process stat", Some(&stat_path), source))?;
    let (ppid, start_ticks, comm) = stat(pid, &String::from_utf8_lossy(&contents))?;
    let status_path = base.join("status");
    let status = fs::read(&status_path)
        .map_err(|source| Error::io("read process status", Some(&status_path), source))?;
    let status = String::from_utf8_lossy(&status);
    let input = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|line| line.split_whitespace().nth(1))
        .ok_or(Error::ProcFormat {
            pid,
            field: "effective UID",
        })?;
    let uid = input.parse().map_err(|source| Error::Parse {
        field: "effective UID",
        input: input.to_owned(),
        source,
    })?;
    let exe_path = base.join("exe");
    let executable = match fs::read_link(&exe_path) {
        Ok(path) => Some(path.to_string_lossy().into_owned()),
        Err(source)
            if matches!(
                source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            tracing::debug!(pid, error = %source, "executable unavailable; using kernel comm");
            None
        }
        Err(source) => {
            return Err(Error::io(
                "read process executable",
                Some(&exe_path),
                source,
            ));
        }
    };
    let name = executable
        .as_ref()
        .and_then(|path| Path::new(path.strip_suffix(" (deleted)").unwrap_or(path)).file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or(comm);
    let command_path = base.join("cmdline");
    let (command, argv) = match fs::read(&command_path) {
        Ok(bytes) => (
            String::from_utf8_lossy(&bytes)
                .trim_end_matches('\0')
                .replace('\0', " "),
            split_argv(&bytes),
        ),
        Err(source) if source.kind() == io::ErrorKind::PermissionDenied => {
            tracing::debug!(pid, error = %source, "command line unavailable; full matching disabled for this process");
            (String::new(), Vec::new())
        }
        Err(source) => {
            return Err(Error::io(
                "read process command line",
                Some(&command_path),
                source,
            ));
        }
    };
    Ok(Process {
        pid,
        ppid,
        uid,
        start_ticks,
        name,
        executable,
        command,
        argv,
    })
}

/// Split a raw `/proc/<pid>/cmdline` buffer into lossy UTF-8 argv elements.
/// All trailing NULs are dropped: processes that rewrite their title
/// (setproctitle: nginx, postgres) NUL-pad the old argv area, and each padding
/// byte would otherwise count as an empty argument. Empty arguments in the
/// middle are preserved so that the argument count stays exact. Pure, infallible.
pub(crate) fn split_argv(bytes: &[u8]) -> Vec<String> {
    let end = bytes
        .iter()
        .rposition(|byte| *byte != 0)
        .map_or(0, |index| index.saturating_add(1));
    let body = bytes.get(..end).unwrap_or_default();
    if body.is_empty() {
        return Vec::new();
    }
    body.split(|byte| *byte == 0)
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

/// Protect PID 1, this application and every observable invoking ancestor.
/// # Errors
/// An unreadable ancestor or cyclic ancestry fails closed instead of returning an
/// incomplete protection set. A namespace root with PPID zero ends the chain.
/// # Returns and ownership
/// Returns an owned set of observed ancestor PIDs, including this process and 1.
/// Ancestry is an observation, not a guarantee against later reparenting. Procfs
/// reads block the calling thread; no locks or worker threads are created.
/// # Examples
/// ```ignore
/// let ids = crate::process::protected()?;
/// assert!(ids.contains(&1) && ids.contains(&std::process::id()));
/// # Ok::<(), crate::error::Error>(())
/// ```
pub(crate) fn protected() -> Result<HashSet<u32>> {
    let mut ids = HashSet::from([1]);
    let mut pid = std::process::id();
    while pid > 1 {
        if !ids.insert(pid) {
            return Err(Error::ProcFormat {
                pid,
                field: "acyclic process ancestry",
            });
        }
        pid = read(pid)?.ppid;
    }
    Ok(ids)
}

/// Compare a borrowed metadata snapshot against UID and selector constraints.
/// Names and PIDs are additive; the optional UID constraint applies to both.
/// A name that was not valid UTF-8 matches by PID only.
/// # Returns and ownership
/// Returns whether a name or PID matches and the UID filter permits it.
/// Borrows every input; no I/O, allocation, locks or threads.
/// # Examples
/// ```ignore
/// use clap::Parser;
/// let cli = crate::cli::Cli::parse_from(["killer", "-p", "cargo"]);
/// let snapshot = crate::process::read(std::process::id())?;
/// let selected = crate::process::matches(&cli, &snapshot);
/// # Ok::<(), crate::error::Error>(())
/// ```
pub(crate) fn matches(cli: &Cli, process: &Process) -> bool {
    uid_allowed(cli, process) && requested(cli, process)
}

/// Whether the optional effective-UID filter permits this process.
fn uid_allowed(cli: &Cli, process: &Process) -> bool {
    cli.uid.is_none_or(|uid| uid == process.uid)
}

/// Whether a PID or name selector names this process, ignoring the UID filter.
fn requested(cli: &Cli, process: &Process) -> bool {
    cli.pid.contains(&process.pid) || requested_name(cli, process).is_some()
}

/// Return the requested name equal to the process name.
///
/// A lossily decoded name never matches: different byte sequences share the same
/// replacement characters, so equality would not prove the requested process.
fn requested_name<'a>(cli: &'a Cli, process: &Process) -> Option<&'a String> {
    if process.name.contains(char::REPLACEMENT_CHARACTER) {
        return None;
    }
    cli.process.iter().find(|name| **name == process.name)
}

/// Return the requested name that a non-UTF-8 process name could stand for.
///
/// That is the literal lossy text, or a longer requested name whose kernel comm
/// was cut inside a multi-byte character. A hit is only reported, never killed.
fn possible_name<'a>(cli: &'a Cli, process: &Process) -> Option<&'a String> {
    let (prefix, rest) = process.name.split_once(char::REPLACEMENT_CHARACTER)?;
    // A cut character leaves at most three of its bytes behind.
    let truncated =
        process.executable.is_none() && rest.is_empty() && prefix.len() + 3 >= COMM_BYTES;
    cli.process.iter().find(|name| {
        **name == process.name || (truncated && name.len() > COMM_BYTES && name.starts_with(prefix))
    })
}

/// Describe a discovered process that did not become a target.
fn skip(cli: &Cli, process: &Process, reason: SkipReason) -> Skipped {
    Skipped {
        pid: Some(process.pid),
        name: requested_name(cli, process).cloned(),
        reason,
    }
}

/// Obtain deduplicated candidates from procfs or the explicit CLI PID list.
/// Directory names that are not numeric are metadata entries, not process errors.
/// # Errors
/// Directory traversal failures and malformed explicit PIDs are reported.
fn candidate_ids(cli: &Cli) -> Result<Vec<u32>> {
    let mut ids = if !cli.process.is_empty() {
        let directory = Path::new("/proc");
        let entries = fs::read_dir(directory)
            .map_err(|source| Error::io("enumerate processes", Some(directory), source))?;
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| {
                Error::io("read process directory entry", Some(directory), source)
            })?;
            let name = entry.file_name();
            let Some(text) = name.to_str() else {
                continue;
            };
            if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                continue;
            }
            let pid = text.parse().map_err(|source| Error::Parse {
                field: "procfs PID",
                input: text.to_owned(),
                source,
            })?;
            ids.push(pid);
        }
        ids
    } else {
        // Own a copy because sorting must not mutate the parsed CLI arguments.
        cli.pid.to_vec()
    };
    if ids.iter().any(|&pid| pid == 0 || pid > i32::MAX as u32) {
        return Err(Error::InvalidInput {
            field: "pid",
            reason: "must be within 1..=2147483647".to_owned(),
        });
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// Selected targets plus every requested selector that led to none.
pub(crate) struct Candidates {
    /// Matching process instances with their live pidfds.
    pub(crate) targets: Vec<Target>,
    /// Requested selectors and processes without a target, with their reason.
    pub(crate) skipped: Vec<Skipped>,
}

/// Select matching process instances, dropping the report of skipped selectors.
///
/// Same selection, errors and ownership as [`select_reported`]; for callers that
/// only display the targets.
/// # Examples
/// ```ignore
/// use clap::Parser;
/// let cli = crate::cli::Cli::parse_from(["killer", "-p", "cargo", "--dry-run"]);
/// let targets = crate::process::select(&cli)?;
/// assert!(targets.iter().all(|target| target.process.name == "cargo"));
/// # Ok::<(), crate::error::Error>(())
/// ```
pub(crate) fn select(cli: &Cli) -> Result<Vec<Target>> {
    Ok(select_reported(cli)?.targets)
}

/// Select matching process instances while retaining their original pidfds.
///
/// Vanished processes are traced and skipped. Inaccessible processes discovered
/// during enumeration are logged and skipped; explicit PID access failures and
/// malformed required identity records are errors. Identity changes never select
/// a replacement process. Protected ancestors are excluded even for explicit IDs.
/// Every requested PID and name without a target is returned as [`Skipped`].
/// # Errors
/// Invalid selectors, ancestry failures, enumeration errors and unavailable pidfd
/// support fail the selection without a numeric-PID signalling fallback.
/// # Returns and ownership
/// Borrows CLI inputs and returns owned snapshots plus live pidfds and skip entries.
/// Callers must retain these handles through preview, approval and execution.
/// Blocks for procfs/kernel inspection; no threads or locks are created.
/// # Examples
/// ```ignore
/// use clap::Parser;
/// let cli = crate::cli::Cli::parse_from(["killer", "-p", "cargo", "--dry-run"]);
/// let found = crate::process::select_reported(&cli)?;
/// assert!(found.targets.iter().all(|target| target.process.name == "cargo"));
/// # Ok::<(), crate::error::Error>(())
/// ```
pub(crate) fn select_reported(cli: &Cli) -> Result<Candidates> {
    let excluded = protected()?;
    let mut targets = Vec::new();
    let mut skipped = Vec::new();
    for pid in candidate_ids(cli)? {
        if excluded.contains(&pid) {
            // Read only to report a name match; protection holds either way.
            let process = read(pid).ok();
            let name = process
                .as_ref()
                .and_then(|process| requested_name(cli, process));
            if cli.pid.contains(&pid) {
                tracing::warn!(pid, "protected process excluded");
                skipped.push(Skipped {
                    pid: Some(pid),
                    name: name.cloned(),
                    reason: SkipReason::Protected,
                });
            } else if let (Some(process), Some(_)) = (&process, name) {
                // A name match outside the UID filter was not requested at all.
                let reason = if uid_allowed(cli, process) {
                    SkipReason::Protected
                } else {
                    SkipReason::UidMismatch
                };
                skipped.push(skip(cli, process, reason));
            }
            continue;
        }
        let before = match read(pid) {
            Ok(process) => process,
            Err(error) if error.is_gone() => {
                tracing::trace!(pid, error = %error, "process vanished before selection");
                continue;
            }
            Err(Error::Io { source, .. })
                if source.kind() == io::ErrorKind::PermissionDenied && cli.pid.is_empty() =>
            {
                tracing::debug!(pid, error = %source, "process identity inaccessible; skipped");
                continue;
            }
            Err(error) => return Err(error),
        };
        if !requested(cli, &before) {
            let possible = if uid_allowed(cli, &before) {
                possible_name(cli, &before)
            } else {
                None
            };
            if let Some(name) = possible {
                skipped.push(Skipped {
                    pid: Some(pid),
                    name: Some(name.clone()),
                    reason: SkipReason::UnreadableName,
                });
            } else if before.name.contains(char::REPLACEMENT_CHARACTER) {
                tracing::debug!(pid, "process name is not UTF-8; not matched by name");
            }
            continue;
        }
        if !uid_allowed(cli, &before) {
            skipped.push(skip(cli, &before, SkipReason::UidMismatch));
            continue;
        }
        let fd = match PidFd::open(pid) {
            Ok(fd) => fd,
            Err(error) if error.is_gone() => {
                tracing::trace!(pid, error = %error, "process vanished before pidfd acquisition");
                skipped.push(skip(cli, &before, SkipReason::AlreadyExited));
                continue;
            }
            Err(error) => return Err(error),
        };
        let after = match read(pid) {
            Ok(process) => process,
            Err(error) if error.is_gone() => {
                tracing::trace!(pid, error = %error, "process vanished after pidfd acquisition");
                skipped.push(skip(cli, &before, SkipReason::AlreadyExited));
                continue;
            }
            Err(error) => return Err(error),
        };
        if before.start_ticks != after.start_ticks || before.uid != after.uid {
            tracing::warn!(pid, "process identity changed during selection; skipped");
            skipped.push(skip(cli, &before, SkipReason::IdentityChanged));
            continue;
        }
        if fd.exited()? {
            tracing::trace!(pid, "selected process already exited");
            skipped.push(skip(cli, &before, SkipReason::AlreadyExited));
            continue;
        }
        if matches(cli, &after) {
            targets.push(Target { process: after, fd });
        }
    }
    let selected: Vec<(u32, &str)> = targets
        .iter()
        .map(|target| (target.process.pid, target.process.name.as_str()))
        .collect();
    let skipped = complete_skips(cli, &selected, skipped);
    for entry in &skipped {
        // Explicitly requested protected processes were already reported above.
        if entry.reason != SkipReason::Protected {
            tracing::info!(
                pid = ?entry.pid,
                name = ?entry.name,
                reason = ?entry.reason,
                "requested selector has no target"
            );
        }
    }
    Ok(Candidates { targets, skipped })
}

/// Account for every requested PID and name after the discovery loop.
///
/// Filtered or exited processes are no loss when only their name was requested
/// and that name produced another target; those entries are dropped. Selectors
/// with neither a target (`targets` holds PID and name) nor an entry become
/// [`SkipReason::NotFound`]. Pure and infallible.
fn complete_skips(cli: &Cli, targets: &[(u32, &str)], mut skipped: Vec<Skipped>) -> Vec<Skipped> {
    // A lossy target name was selected by PID and proves nothing about a name.
    let produced = |name: &str| {
        !name.contains(char::REPLACEMENT_CHARACTER)
            && targets.iter().any(|(_, target)| *target == name)
    };
    skipped.retain(|entry| {
        let droppable = matches!(
            entry.reason,
            SkipReason::UidMismatch | SkipReason::AlreadyExited
        );
        let explicit = entry.pid.is_some_and(|pid| cli.pid.contains(&pid));
        !droppable || explicit || !entry.name.as_deref().is_some_and(produced)
    });
    for &pid in &cli.pid {
        if !targets.iter().any(|(target, _)| *target == pid)
            && !skipped.iter().any(|entry| entry.pid == Some(pid))
        {
            skipped.push(Skipped {
                pid: Some(pid),
                name: None,
                reason: SkipReason::NotFound,
            });
        }
    }
    for name in &cli.process {
        if !produced(name)
            && !skipped
                .iter()
                .any(|entry| entry.name.as_ref() == Some(name))
        {
            skipped.push(Skipped {
                pid: None,
                name: Some(name.clone()),
                reason: SkipReason::NotFound,
            });
        }
    }
    skipped
}

#[cfg(test)]
mod tests {
    //! Pure procfs parser and selector tests without host process dependencies.
    use super::{complete_skips, matches, possible_name, split_argv, stat};
    use crate::{
        cli::Cli,
        error::Error,
        types::{Process, SkipReason, Skipped},
    };
    use clap::Parser;

    /// Assemble field 3..22 with controlled comm and starttime.
    fn stat_record(name: &str, start: &str) -> String {
        format!("42 ({name}) S 7 {} {start}", ["0"; 17].join(" "))
    }

    /// Parentheses and line breaks inside comm are data, not record delimiters.
    #[test]
    fn test_stat_handles_complex_comm() -> std::result::Result<(), Error> {
        for name in ["cargo", "a (b) c)", "one\ntwo", ")((", ""] {
            let parsed = stat(42, &stat_record(name, "98765"))?;
            assert_eq!(parsed, (7, 98765, name.to_owned()));
        }
        Ok(())
    }

    /// Invalid bytes inside comm leave the numeric identity fields intact.
    #[test]
    fn test_stat_tolerates_non_utf8_comm() -> std::result::Result<(), Error> {
        let mut record = b"42 (a\xff)\xc3".to_vec();
        record.extend_from_slice(b") S 7 ");
        record.extend_from_slice(["0"; 17].join(" ").as_bytes());
        record.extend_from_slice(b" 98765");
        let (ppid, ticks, name) = stat(42, &String::from_utf8_lossy(&record))?;
        assert_eq!((ppid, ticks), (7, 98765));
        assert_eq!(name, "a\u{fffd})\u{fffd}");
        Ok(())
    }

    /// Required delimiters, fields and numbers cannot silently default.
    #[test]
    fn test_stat_rejects_malformed_records() {
        for input in [
            "",
            "42 cargo S 7",
            "42 )x( S 7",
            "42 (x)",
            "42 (x) S",
            "42 (x) S 7",
        ] {
            assert!(stat(42, input).is_err());
        }
        assert!(matches!(
            stat(42, &stat_record("x", "oops")),
            Err(Error::Parse {
                field: "start ticks",
                ..
            })
        ));
        assert!(matches!(
            stat(43, &stat_record("x", "10")),
            Err(Error::IdentityChanged { pid: 43 })
        ));
    }

    /// Stable in-memory process fixture for pure selector tests.
    fn process() -> Process {
        Process {
            pid: 42,
            ppid: 7,
            uid: 1000,
            start_ticks: 55,
            name: "cargo".to_owned(),
            executable: Some("/usr/bin/cargo".to_owned()),
            command: "cargo build --release".to_owned(),
            argv: vec![
                "cargo".to_owned(),
                "build".to_owned(),
                "--release".to_owned(),
            ],
        }
    }

    // argv boundaries survive, including empty middle arguments.
    #[test]
    fn test_split_argv_keeps_boundaries() {
        assert_eq!(split_argv(b"a\0b c\0\0d\0"), ["a", "b c", "", "d"]);
        assert!(split_argv(b"").is_empty());
        assert!(split_argv(b"\0").is_empty());
        assert!(split_argv(b"\0\0\0").is_empty());
        assert_eq!(split_argv(b"solo"), ["solo"]);
    }

    // NUL padding of a rewritten process title does not inflate argc.
    #[test]
    fn test_split_argv_drops_title_padding() {
        assert_eq!(split_argv(b"title\0\0\0"), ["title"]);
        assert_eq!(
            split_argv(b"nginx: worker process\0\0\0\0\0\0"),
            ["nginx: worker process"]
        );
        assert_eq!(split_argv(b"a\0\0b\0\0\0"), ["a", "", "b"]);
    }

    // The union of exact names and IDs is then restricted by effective UID.
    #[test]
    fn test_matching_union_and_uid() {
        let mut snapshot = process();
        for (args, expected) in [
            (vec!["killer", "-p", "cargo", "node"], true),
            (vec!["killer", "-p", "car"], false),
            (vec!["killer", "-p", ".*"], false),
            (vec!["killer", "-p", "node", "--pid", "42"], true),
            (vec!["killer", "-p", "cargo", "--pid", "43"], true),
            (vec!["killer", "-p", "cargo", "--uid", "1001"], false),
            (vec!["killer", "--pid", "42"], true),
            (vec!["killer", "--pid", "43"], false),
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            assert_eq!(matches(&cli, &snapshot), expected);
        }
        snapshot.name = "rustc-wrapper".to_owned();
        let cli = Cli::try_parse_from(["killer", "-p", "rustc", "rust-analyzer"]).unwrap();
        assert!(!matches(&cli, &snapshot));
        snapshot.name = "rust-analyzer".to_owned();
        assert!(matches(&cli, &snapshot));
    }

    // A lossy name proves no identity, not even against the same request text.
    #[test]
    fn test_matching_rejects_lossy_names() {
        let mut snapshot = process();
        snapshot.name = "car\u{fffd}o".to_owned();
        let cli = Cli::try_parse_from(["killer", "-p", "car\u{fffd}o"]).unwrap();
        assert!(!matches(&cli, &snapshot));
        assert!(possible_name(&cli, &snapshot).is_some());
        let cli = Cli::try_parse_from(["killer", "--pid", "42"]).unwrap();
        assert!(matches(&cli, &snapshot));
    }

    // Only a comm cut inside a character can stand for a longer requested name.
    #[test]
    fn test_possible_name_for_truncated_comm() {
        let mut snapshot = process();
        snapshot.name = "abcdefghijklmn\u{fffd}".to_owned();
        snapshot.executable = None;
        let request = ["killer", "-p", "node", "abcdefghijklmn\u{e9}xyz"];
        let long = Cli::try_parse_from(request).unwrap();
        assert_eq!(
            possible_name(&long, &snapshot).map(String::as_str),
            Some("abcdefghijklmn\u{e9}xyz")
        );
        for request in ["abcdefghijklmn", "unrelated-long-process-name"] {
            let cli = Cli::try_parse_from(["killer", "-p", request]).unwrap();
            assert_eq!(possible_name(&cli, &snapshot), None, "{request}");
        }
        // A readable executable name is complete, so nothing was cut.
        snapshot.executable = Some("/opt/abcdefghijklmn\u{fffd}".to_owned());
        assert_eq!(possible_name(&long, &snapshot), None);
        // A short prefix cannot result from the kernel limit.
        snapshot.executable = None;
        snapshot.name = "abc\u{fffd}".to_owned();
        assert_eq!(possible_name(&long, &snapshot), None);
    }

    /// Build one skip entry without a live process.
    fn skipped(pid: Option<u32>, name: Option<&str>, reason: SkipReason) -> Skipped {
        Skipped {
            pid,
            name: name.map(str::to_owned),
            reason,
        }
    }

    // Requested PIDs and names without any trace are reported once each.
    #[test]
    fn test_complete_skips_reports_missing_selectors_once() {
        let cli = Cli::try_parse_from([
            "killer", "--pid", "42", "43", "43", "-p", "cargo", "node", "node",
        ])
        .unwrap();
        assert_eq!(
            complete_skips(&cli, &[(42, "cargo")], Vec::new()),
            [
                skipped(Some(43), None, SkipReason::NotFound),
                skipped(None, Some("node"), SkipReason::NotFound),
            ]
        );
    }

    // A filtered or exited name match counts only while the name has no target.
    #[test]
    fn test_complete_skips_filters_covered_names() {
        let cli = Cli::try_parse_from(["killer", "-p", "cargo", "--uid", "1000"]).unwrap();
        let filtered = skipped(Some(50), Some("cargo"), SkipReason::UidMismatch);
        let exited = skipped(Some(51), Some("cargo"), SkipReason::AlreadyExited);
        let entries = vec![filtered, exited];
        assert!(complete_skips(&cli, &[(42, "cargo")], entries.clone()).is_empty());
        assert_eq!(complete_skips(&cli, &[], entries.clone()), entries);
        // An explicitly requested PID stays visible despite the covered name.
        let cli = Cli::try_parse_from(["killer", "-p", "cargo", "--pid", "50"]).unwrap();
        assert_eq!(
            complete_skips(&cli, &[(42, "cargo")], entries.clone()),
            entries[..1]
        );
    }

    // A protected request keeps its single entry beside a selected target.
    #[test]
    fn test_complete_skips_keeps_protected_entry() {
        let cli = Cli::try_parse_from(["killer", "--pid", "42", "1"]).unwrap();
        let entries = vec![skipped(Some(1), None, SkipReason::Protected)];
        assert_eq!(
            complete_skips(&cli, &[(42, "cargo")], entries.clone()),
            entries
        );
    }

    // A lossy target selected by PID does not satisfy the same lossy name.
    #[test]
    fn test_complete_skips_ignores_lossy_target_names() {
        let cli = Cli::try_parse_from(["killer", "--pid", "42", "-p", "car\u{fffd}o"]).unwrap();
        assert_eq!(
            complete_skips(&cli, &[(42, "car\u{fffd}o")], Vec::new()),
            [skipped(None, Some("car\u{fffd}o"), SkipReason::NotFound)]
        );
    }
}
