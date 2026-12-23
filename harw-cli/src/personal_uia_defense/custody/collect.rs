//! The closed set of objects which can become evidence. Choosing one only
//! identifies it. It is read after the confirmation, once, with the rights of
//! the current account and within fixed limits. Limited access is a gap.

use std::{
    fs::File,
    io::{self, Read as _},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use harw_fsutil::{OpenMode, open_beneath, open_dir_nofollow};
use harw_protocol::dod::{DefenseAuditState, MAX_CONTAINMENT_AGE_SECS, Snapshot};
use harw_types::ContentDigest;
use serde_json::{Value, json};
use time::OffsetDateTime;
use zeroize::Zeroizing;

use super::{
    DodEvidenceSelector, Evidence, Frame, Gap, HostError, MAX_CONTENT, Method, Result,
    analysis::trusted_tool, denied, now,
};

const JOURNALCTL: &str = "/usr/bin/journalctl";
const MAX_LINES: usize = 2000;
const MAX_RANGE_SECS: i64 = 24 * 60 * 60;
const JOURNAL_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const MAX_PATH: usize = 1024;
const MAX_HASHED: u64 = 256 << 20;
const UNIT_TYPES: [&str; 7] = [
    ".service", ".socket", ".timer", ".scope", ".slice", ".mount", ".target",
];

/// One object, identified but not read yet.
pub(super) enum Approved {
    FindingRecord,
    DefenseAudit,
    UnitLog {
        unit: String,
        since_unix: i64,
        until_unix: i64,
    },
    /// The open handle keeps exactly the confirmed file.
    File {
        path: String,
        file: File,
    },
}

/// UTF-8 text with one JSON object per line.
pub(super) struct Collected {
    pub content: Zeroizing<Vec<u8>>,
    pub observed_at: i64,
    pub tool_version: String,
    pub gaps: Vec<Gap>,
}

/// An absolute path without empty, `.` or `..` components.
pub(super) fn exact_path(path: &Path) -> Option<&str> {
    path.to_str().filter(|text| {
        text.len() <= MAX_PATH
            && text
                .strip_prefix('/')
                .is_some_and(|rest| rest.split('/').all(|part| !matches!(part, "" | "." | "..")))
    })
}

/// Opens below the root directory. A link in any component is refused.
pub(super) fn open_exact(path: &str) -> io::Result<File> {
    let root = open_dir_nofollow(Path::new("/"))?;
    open_beneath(
        root.as_fd(),
        Path::new(path.trim_start_matches('/')),
        OpenMode::read_only(),
    )
}

/// The journal reader treats `*`, `?` and `[` as patterns, so only the exact
/// characters of a unit name are allowed.
fn exact_unit(unit: &str) -> bool {
    unit.len() <= 256
        && !unit.starts_with('-')
        && unit
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b":_.@\\-".contains(&byte))
        && UNIT_TYPES
            .iter()
            .any(|kind| unit.strip_suffix(kind).is_some_and(|name| !name.is_empty()))
}

fn window(since: Option<&str>, until: Option<&str>, at: i64) -> Result<(i64, i64)> {
    let instant = |value: Option<&str>| {
        value
            .and_then(|value| value.parse::<jiff::Timestamp>().ok())
            .map(jiff::Timestamp::as_second)
            .ok_or_else(|| denied("Beginn und Ende müssen RFC-3339-Zeitstempel sein."))
    };
    let (since, until) = (instant(since)?, instant(until)?);
    if since < 0 || since >= until || until > at || until - since > MAX_RANGE_SECS {
        return Err(denied(
            "Der Zeitraum muss in der Vergangenheit liegen und darf höchstens 24 Stunden umfassen.",
        ));
    }
    Ok((since, until))
}

impl Approved {
    pub fn resolve(
        selector: &DodEvidenceSelector,
        since: Option<&str>,
        until: Option<&str>,
    ) -> Result<Self> {
        match (
            selector.finding_record,
            selector.defense_audit,
            &selector.unit,
            &selector.file,
        ) {
            (true, false, None, None) => Ok(Self::FindingRecord),
            (false, true, None, None) => Ok(Self::DefenseAudit),
            (false, false, Some(unit), None) => {
                if !exact_unit(unit) {
                    return Err(denied(
                        "Die Unit benötigt ihren vollständigen Namen mit Typ, ohne Platzhalter.",
                    ));
                }
                let (since_unix, until_unix) = window(since, until, now())?;
                Ok(Self::UnitLog {
                    unit: unit.clone(),
                    since_unix,
                    until_unix,
                })
            }
            (false, false, None, Some(path)) => {
                let path = exact_path(path).ok_or_else(|| {
                    denied("Die Datei benötigt ihren vollständigen, eindeutigen Pfad.")
                })?;
                if ["/proc", "/sys", "/dev"]
                    .iter()
                    .any(|tree| Path::new(path).starts_with(tree))
                {
                    return Err(denied(
                        "Dateien des Kernels werden nicht als Beleg gesichert.",
                    ));
                }
                open_exact(path)
                    .ok()
                    .filter(|file| file.metadata().is_ok_and(|meta| meta.is_file()))
                    .map(|file| Self::File {
                        path: path.to_owned(),
                        file,
                    })
                    .ok_or_else(unreadable)
            }
            _ => Err(denied("Genau eine Auswahl ergibt einen Beleg.")),
        }
    }

    pub fn method(&self) -> Method {
        match self {
            Self::FindingRecord => Method::FindingRecord,
            Self::DefenseAudit => Method::DefenseAudit,
            Self::UnitLog {
                unit,
                since_unix,
                until_unix,
            } => Method::UnitLog {
                unit: unit.clone(),
                since_unix: *since_unix,
                until_unix: *until_unix,
            },
            Self::File { path, .. } => Method::FileMetadata { path: path.clone() },
        }
    }

    /// What the owner confirms. The identity of a file is part of it, so a
    /// replaced file needs a new preview.
    pub fn describe(&self) -> Result<Value> {
        let mut view = json!(self.method());
        match self {
            Self::FindingRecord | Self::DefenseAudit => {}
            Self::UnitLog { .. } => {
                view["program"] = json!(JOURNALCTL);
                view["max_lines"] = json!(MAX_LINES);
            }
            Self::File { file, .. } => {
                let meta = file.metadata().map_err(|_| unreadable())?;
                view["device"] = json!(meta.dev());
                view["inode"] = json!(meta.ino());
                view["content_read_for"] = json!("checksum_only");
            }
        }
        Ok(view)
    }

    pub fn read(self, frame: &Frame, evidence: &Evidence) -> Result<Collected> {
        let mut tool_version = format!("harw {}", env!("CARGO_PKG_VERSION"));
        let (content, gaps) = match self {
            Self::FindingRecord => finding_record(frame, evidence)?,
            Self::DefenseAudit => defense_audit(&frame.snapshot, evidence.record)?,
            Self::UnitLog {
                unit,
                since_unix,
                until_unix,
            } => {
                let (tool, raw, limited) = journal(&unit, since_unix, until_unix)?;
                tool_version = format!("{tool_version}; journalctl {tool}");
                let (content, mut gaps) = excerpt(&raw);
                if limited {
                    gaps.push(Gap::AccessLimited);
                }
                (content, gaps)
            }
            Self::File { path, file } => file_metadata(&path, &file)?,
        };
        if content.len() > MAX_CONTENT {
            return Err(denied("Der Beleg überschreitet die Größengrenze."));
        }
        Ok(Collected {
            content,
            observed_at: now(),
            tool_version,
            gaps,
        })
    }
}

fn unreadable() -> HostError {
    denied("Die Datei ist mit den Rechten dieses Kontos nicht eindeutig lesbar.")
}

fn missing() -> HostError {
    denied("Die gewählte Quelle ist nicht sicher lesbar. Kein Beleg gesichert.")
}

fn line(value: &impl serde::Serialize) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| missing())?);
    bytes.push(b'\n');
    Ok(bytes)
}

type Content = (Zeroizing<Vec<u8>>, Vec<Gap>);

/// The exported line itself, unchanged and without a judgement.
fn finding_record(frame: &Frame, evidence: &Evidence) -> Result<Content> {
    let capture = frame
        .source
        .tail(OffsetDateTime::now_utc())
        .ok()
        .flatten()
        .filter(|capture| !capture.unstable)
        .ok_or_else(missing)?;
    let record = evidence.record.to_string();
    let mut rows = capture.tail.lines.iter().filter(|row| {
        row.instance.as_deref() == Some(evidence.position.instance.as_str())
            && row.seq == Some(evidence.position.sequence)
            && row.record_digest.as_deref() == Some(record.as_str())
    });
    let row = rows.next().ok_or_else(missing)?;
    if rows.next().is_some() {
        return Err(missing());
    }
    let mut gaps = Vec::new();
    if evidence.gap || evidence.coverage_incomplete {
        gaps.push(Gap::SourceGap);
    }
    Ok((line(row)?, gaps))
}

/// No row for this finding is a valid answer. A missing audit is none.
fn defense_audit(snapshot: &Snapshot, record: ContentDigest) -> Result<Content> {
    let state = snapshot.defense_audit_state(Duration::from_secs(MAX_CONTAINMENT_AGE_SECS));
    let audit = match state {
        DefenseAuditState::Missing | DefenseAuditState::Invalid => None,
        DefenseAuditState::Stale | DefenseAuditState::Verified => snapshot.defense_audit.as_ref(),
    }
    .ok_or_else(missing)?;
    let rows: Vec<_> = audit
        .rows
        .iter()
        .filter(|row| row.record_digest == record)
        .collect();
    let mut gaps = Vec::new();
    if audit.truncated {
        gaps.push(Gap::Truncated);
    }
    if state != DefenseAuditState::Verified {
        gaps.push(Gap::SourceGap);
    }
    let content = line(&json!({
        "written_unix":audit.written_unix, "truncated":audit.truncated, "rows":rows,
    }))?;
    Ok((content, gaps))
}

/// Runs the fixed journal reader once, without a shell and with an empty
/// environment. Returns its identity, at most one byte over the limit and
/// whether it reported limited access. Its messages are never kept.
fn journal(
    unit: &str,
    since_unix: i64,
    until_unix: i64,
) -> Result<(ContentDigest, Zeroizing<Vec<u8>>, bool)> {
    let refused = || denied("Das Systemprotokoll ist nicht sicher lesbar. Kein Beleg gesichert.");
    let (tool, _checked) = trusted_tool(Path::new(JOURNALCTL)).map_err(|_| refused())?;
    let mut child = Command::new(JOURNALCTL)
        .args([
            "--no-pager",
            "--output=json",
            "--output-fields=MESSAGE,PRIORITY,_PID,_SYSTEMD_UNIT",
            "--reverse",
        ])
        .arg(format!("--lines={MAX_LINES}"))
        .arg(format!("--since=@{since_unix}"))
        .arg(format!("--until=@{until_unix}"))
        .arg(format!("--unit={unit}"))
        .env_clear()
        .env("LC_ALL", "C")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| refused())?;
    let stdout = child.stdout.take();
    let output = std::thread::spawn(move || {
        let mut bytes = Zeroizing::new(Vec::new());
        // Closing the pipe at the limit ends the reader.
        stdout
            .ok_or(io::ErrorKind::BrokenPipe)?
            .take(MAX_CONTENT as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok::<_, io::Error>(bytes)
    });
    let stderr = child.stderr.take();
    let warnings = std::thread::spawn(move || {
        let mut stderr = stderr.ok_or(io::ErrorKind::BrokenPipe)?;
        // Read to its end, or a full pipe would block the reader.
        Ok::<_, io::Error>(io::copy(&mut stderr, &mut io::sink())? > 0)
    });
    let deadline = Instant::now() + JOURNAL_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL_INTERVAL),
            _ => {
                // Best effort: the child is ours and is reaped right after.
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let output = output.join().ok().and_then(io::Result::ok);
    let limited = warnings.join().ok().and_then(io::Result::ok);
    match (status, output, limited) {
        (Some(status), Some(output), Some(limited))
            if status.success() || output.len() > MAX_CONTENT =>
        {
            Ok((tool, output, limited))
        }
        _ => Err(refused()),
    }
}

/// Keeps only complete entries. The newest come first, so a limit drops the
/// oldest ones.
fn excerpt(raw: &[u8]) -> Content {
    let mut truncated = raw.len() > MAX_CONTENT;
    let mut content = Zeroizing::new(Vec::new());
    let mut rows = 0;
    for row in raw[..raw.len().min(MAX_CONTENT)].split_inclusive(|byte| *byte == b'\n') {
        // The reader also prints a line of text if there is no entry.
        if !row.starts_with(b"{") {
            continue;
        }
        if !row.ends_with(b"\n") || std::str::from_utf8(row).is_err() {
            truncated = true;
            continue;
        }
        content.extend_from_slice(row);
        rows += 1;
    }
    let mut gaps = Vec::new();
    if truncated || rows >= MAX_LINES {
        gaps.push(Gap::Truncated);
    } else if rows == 0 {
        gaps.push(Gap::NoEntries);
    }
    (content, gaps)
}

/// Metadata and a checksum. The content passes only through the checksum.
fn file_metadata(path: &str, file: &File) -> Result<Content> {
    let before = file.metadata().map_err(|_| unreadable())?;
    let mut gaps = Vec::new();
    let mut read = before.len();
    let hash = if before.len() > MAX_HASHED {
        gaps.push(Gap::HashOmitted);
        None
    } else {
        let mut hasher = blake3::Hasher::new();
        read = io::copy(&mut file.take(MAX_HASHED + 1), &mut hasher).map_err(|_| unreadable())?;
        Some(hasher.finalize().to_hex().to_string())
    };
    let after = file.metadata().map_err(|_| unreadable())?;
    if read != before.len()
        || after.len() != before.len()
        || (after.ctime(), after.ctime_nsec()) != (before.ctime(), before.ctime_nsec())
    {
        gaps.push(Gap::ChangedWhileReading);
    }
    let content = line(&json!({
        "path":path, "dev":after.dev(), "ino":after.ino(), "size":after.len(),
        "mode":format!("{:04o}", after.mode() & 0o7777),
        "uid":after.uid(), "gid":after.gid(), "nlink":after.nlink(),
        "mtime":[after.mtime(), after.mtime_nsec()], "ctime":[after.ctime(), after.ctime_nsec()],
        "blake3":hash,
    }))?;
    Ok((content, gaps))
}

/// The current boot of this machine. None is unknown.
pub(super) fn boot() -> Option<String> {
    let mut text = String::new();
    File::open("/proc/sys/kernel/random/boot_id")
        .ok()?
        .take(64)
        .read_to_string(&mut text)
        .ok()?;
    let boot = text.trim();
    harw_dod_client::is_uuid_v4(boot).then(|| boot.to_owned())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use harw_types::dod_audit::{DefenseAction, DefenseAudit, DefenseAuditRow, DefenseOutcome};

    use super::super::tests::{TestResult, remote};
    use super::*;

    fn selector(unit: Option<&str>, file: Option<PathBuf>) -> DodEvidenceSelector {
        DodEvidenceSelector {
            finding_record: false,
            defense_audit: false,
            unit: unit.map(str::to_owned),
            file,
        }
    }

    #[test]
    fn only_an_exact_unit_name_is_accepted() {
        for unit in [
            "ssh.service",
            "user@1000.service",
            "dev-disk\\x2d1.mount",
            "a:b_c.timer",
        ] {
            assert!(exact_unit(unit), "{unit}");
        }
        for unit in [
            "",
            "ssh",
            ".service",
            "*.service",
            "ssh?.service",
            "[a]ssh.service",
            "-u.service",
            "--file=x.service",
            "ssh.service\n",
            "a b.service",
            "a/b.service",
            "ssh.automount",
        ] {
            assert!(!exact_unit(unit), "{unit}");
        }
        assert!(!exact_unit(&format!("{}.service", "a".repeat(256))));
    }

    #[test]
    fn a_log_range_is_past_ordered_and_at_most_one_day() -> TestResult {
        let at = "2026-10-11T12:00:00Z"
            .parse::<jiff::Timestamp>()?
            .as_second();
        let open = |since, until| window(Some(since), Some(until), at);
        assert_eq!(
            open("2026-10-10T12:00:00Z", "2026-10-11T12:00:00Z")?,
            (at - MAX_RANGE_SECS, at)
        );
        for (since, until) in [
            ("2026-10-10T11:59:59Z", "2026-10-11T12:00:00Z"),
            ("2026-10-11T11:00:00Z", "2026-10-11T12:00:01Z"),
            ("2026-10-11T11:00:00Z", "2026-10-11T11:00:00Z"),
            ("2026-10-11T11:00:00Z", "2026-10-11T10:00:00Z"),
            ("yesterday", "2026-10-11T10:00:00Z"),
        ] {
            assert!(open(since, until).is_err(), "{since} {until}");
        }
        assert!(window(None, Some("2026-10-11T10:00:00Z"), at).is_err());
        Ok(())
    }

    #[test]
    fn a_file_is_named_exactly_and_never_through_a_link() -> TestResult {
        let (root, _directory) = remote()?;
        let base = root.path().canonicalize()?;
        fs::create_dir(base.join("real"))?;
        fs::write(base.join("real/data"), b"private content")?;
        std::os::unix::fs::symlink(base.join("real"), base.join("link"))?;
        std::os::unix::fs::symlink(base.join("real/data"), base.join("real/alias"))?;
        let resolve = |path: PathBuf| Approved::resolve(&selector(None, Some(path)), None, None);
        for path in [
            base.join("link/data"),
            base.join("real/alias"),
            base.join("real"),
            base.join("real/missing"),
            base.join("real/../real/data"),
            PathBuf::from("relative/data"),
            PathBuf::from("/"),
            PathBuf::from("//etc/hostname"),
            PathBuf::from("/proc/self/environ"),
            PathBuf::from("/sys/kernel/uevent_seqnum"),
            PathBuf::from("/dev/null"),
        ] {
            assert!(resolve(path.clone()).is_err(), "{}", path.display());
        }

        let approved = resolve(base.join("real/data"))?;
        let described = approved.describe()?;
        let Approved::File { path, file } = &approved else {
            return Err("file".into());
        };
        let (content, gaps) = file_metadata(path, file)?;
        assert!(gaps.is_empty());
        let text = std::str::from_utf8(&content)?;
        assert!(!text.contains("private content"));
        let value: Value = serde_json::from_str(text)?;
        assert_eq!(value["size"], json!(15));
        assert_eq!(
            value["blake3"],
            json!(blake3::hash(b"private content").to_hex().to_string())
        );

        // Another file under the same name needs a new preview.
        fs::write(base.join("next"), b"private content")?;
        fs::rename(base.join("next"), base.join("real/data"))?;
        assert_ne!(resolve(base.join("real/data"))?.describe()?, described);
        Ok(())
    }

    #[test]
    fn a_large_file_keeps_an_unknown_checksum() -> TestResult {
        let (root, _directory) = remote()?;
        let path = root.path().join("large");
        File::create(&path)?.set_len(MAX_HASHED + 1)?;
        let (content, gaps) = file_metadata("/large", &File::open(&path)?)?;
        assert!(gaps == [Gap::HashOmitted]);
        let value: Value = serde_json::from_slice(&content)?;
        assert_eq!(value["blake3"], Value::Null);
        Ok(())
    }

    #[test]
    fn exactly_one_object_is_selected() {
        let mut none = selector(None, None);
        assert!(Approved::resolve(&none, None, None).is_err());
        none.finding_record = true;
        assert!(Approved::resolve(&none, None, None).is_ok());
        none.defense_audit = true;
        assert!(Approved::resolve(&none, None, None).is_err());
        assert!(Approved::resolve(&selector(Some("a.service"), None), None, None).is_err());
    }

    #[test]
    fn a_log_excerpt_keeps_complete_entries_and_names_what_is_missing() {
        let (content, gaps) = excerpt(b"{\"a\":1}\n-- No entries --\n{\"b\":2}\n");
        assert_eq!(content.as_slice(), b"{\"a\":1}\n{\"b\":2}\n");
        assert!(gaps.is_empty());

        let (content, gaps) = excerpt(b"-- No entries --\n");
        assert!(content.is_empty() && gaps == [Gap::NoEntries]);

        let (content, gaps) = excerpt(b"{\"a\":1}\n{\"b\"");
        assert_eq!(content.as_slice(), b"{\"a\":1}\n");
        assert!(gaps == [Gap::Truncated]);

        let (content, gaps) = excerpt(b"{\"a\":\"\xff\"}\n");
        assert!(content.is_empty() && gaps == [Gap::Truncated]);

        let many = b"{}\n".repeat(MAX_LINES);
        assert!(excerpt(&many).1 == [Gap::Truncated]);

        // The first row does not fit twice, only the newer one stays.
        let mut long = vec![b'{'];
        long.resize(MAX_CONTENT - 10, b' ');
        long.push(b'\n');
        let newest = long.clone();
        long.extend_from_slice(&newest);
        let (content, gaps) = excerpt(&long);
        assert!(content.as_slice() == newest && gaps == [Gap::Truncated]);
    }

    #[test]
    fn a_missing_audit_is_refused_and_an_empty_one_is_not() -> TestResult {
        let record = ContentDigest::of(b"record");
        let mut snapshot = Snapshot::no_assignments();
        snapshot.as_of_unix = 100;
        assert!(defense_audit(&snapshot, record).is_err());
        let row = |record_digest| DefenseAuditRow {
            record_digest,
            issued_unix: 60,
            action: DefenseAction::Freeze,
            outcome: DefenseOutcome::Unresolved,
        };
        let foreign = row(ContentDigest::of(b"other"));
        snapshot.defense_audit = Some(DefenseAudit::capture(90, false, vec![foreign]));
        let (content, gaps) = defense_audit(&snapshot, record)?;
        let value: Value = serde_json::from_slice(&content)?;
        assert!(gaps.is_empty());
        assert_eq!(value["rows"], json!([]));

        let rows = vec![foreign, row(record)];
        snapshot.defense_audit = Some(DefenseAudit::capture(90, false, rows));
        snapshot.as_of_unix = 200;
        let (content, gaps) = defense_audit(&snapshot, record)?;
        let value: Value = serde_json::from_slice(&content)?;
        assert!(gaps == [Gap::SourceGap]);
        assert_eq!(value["rows"], json!([row(record)]));
        snapshot.defense_audit_unreadable = true;
        assert!(defense_audit(&snapshot, record).is_err());
        Ok(())
    }
}
