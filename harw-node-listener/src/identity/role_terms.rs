//! Stored ends of device roles, next to the device registry.
//!
//! The file is one fixed canonical form. It is valid JSON for other tools, but
//! it is rendered and compared here as text: `serde` and `serde_json` are
//! optional in this crate, and the identity rules must work in every build.
//!
//! ```text
//! {"version":1,"entries":[
//! {"device":"a","until_unix":1},
//! {"device":"b","until_unix":2}
//! ]}
//! ```

use std::collections::BTreeMap;
use std::io::{self, Read as _};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use harw_fsutil::{AtomicWriteOptions, OpenMode};
use harw_types::DeviceId;

/// File name of the role ends inside the state directory.
pub(super) const TERMS_FILE: &str = "node-device-terms.json";

const HEADER: &str = "{\"version\":1,\"entries\":[\n";
const FOOTER: &str = "]}\n";
const MAX_BYTES: u64 = 256 * 1024;
const MAX_ENTRIES: usize = 1024;
const MAX_DEVICE_BYTES: usize = 128;

/// Role ends by device, in whole seconds since the epoch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct RoleTerms {
    ends: BTreeMap<String, i64>,
}

impl RoleTerms {
    /// Read the file at `path`. Only a missing file means that no role ends.
    ///
    /// # Errors
    /// Every other state: unreadable, not a private regular file, too large or
    /// not in the canonical form. The error never contains file contents.
    pub(super) fn load(path: &Path) -> io::Result<Self> {
        let file = match harw_fsutil::open_nofollow(path, OpenMode::read_only()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        harw_fsutil::ensure_private_regular(&file)?;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(damaged());
        }
        std::str::from_utf8(&bytes)
            .ok()
            .and_then(Self::parse)
            .ok_or_else(damaged)
    }

    fn parse(text: &str) -> Option<Self> {
        let body = text.strip_prefix(HEADER)?.strip_suffix(FOOTER)?;
        let mut terms = Self::default();
        for line in body.lines() {
            let (device, until_unix) = line
                .strip_suffix(',')
                .unwrap_or(line)
                .strip_prefix("{\"device\":\"")?
                .strip_suffix('}')?
                .split_once("\",\"until_unix\":")?;
            if terms.ends.len() >= MAX_ENTRIES || !is_storable(device) {
                return None;
            }
            terms
                .ends
                .insert(device.to_owned(), until_unix.parse().ok()?);
        }
        // Rejects duplicates, another order, `+5`, `007` and extra whitespace.
        (terms.render() == text).then_some(terms)
    }

    fn render(&self) -> String {
        let mut out = String::from(HEADER);
        for (index, (device, until_unix)) in self.ends.iter().enumerate() {
            if index > 0 {
                out.push_str(",\n");
            }
            out.push_str(&format!(
                "{{\"device\":\"{device}\",\"until_unix\":{until_unix}}}"
            ));
        }
        if !self.ends.is_empty() {
            out.push('\n');
        }
        out.push_str(FOOTER);
        out
    }

    /// Replace the file atomically with mode 0600.
    ///
    /// # Errors
    /// Any I/O error, also when only the durability of the new file is
    /// uncertain.
    pub(super) fn store(&self, path: &Path) -> io::Result<()> {
        harw_fsutil::write_atomic(
            path,
            self.render().as_bytes(),
            AtomicWriteOptions::private(),
        )
    }

    /// The stored end of `device`, also when it has passed.
    pub(super) fn end(&self, device: &DeviceId) -> Option<i64> {
        self.ends.get(device.as_str()).copied()
    }

    /// Set or remove (`None`) the end of `device`. Returns whether something
    /// changed. Other entries are never dropped to make room.
    ///
    /// # Errors
    /// `InvalidInput` for an id the file cannot hold, or a new entry above the
    /// limit.
    pub(super) fn set(&mut self, device: &DeviceId, until_unix: Option<i64>) -> io::Result<bool> {
        let Some(until_unix) = until_unix else {
            return Ok(self.ends.remove(device.as_str()).is_some());
        };
        if !is_storable(device.as_str()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "this device id cannot have a role end",
            ));
        }
        if self.ends.len() >= MAX_ENTRIES && !self.ends.contains_key(device.as_str()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "too many devices have a role end",
            ));
        }
        Ok(self.ends.insert(device.as_str().to_owned(), until_unix) != Some(until_unix))
    }
}

/// Whole seconds since the epoch. An unusable clock gives `i64::MAX`, so every
/// role with an end counts as ended.
pub(super) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|age| i64::try_from(age.as_secs()).ok())
        .unwrap_or(i64::MAX)
}

/// Ids that need no escape inside a JSON string.
fn is_storable(device: &str) -> bool {
    !device.trim().is_empty()
        && device.len() <= MAX_DEVICE_BYTES
        && !device
            .chars()
            .any(|c| c == '"' || c == '\\' || c.is_control())
}

fn damaged() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the stored role ends are damaged",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn device(raw: &str) -> TestResult<DeviceId> {
        Ok(DeviceId::try_from_str(raw)?)
    }

    fn two() -> TestResult<RoleTerms> {
        let mut terms = RoleTerms::default();
        assert!(terms.set(&device("b")?, Some(-2))?);
        assert!(terms.set(&device("a")?, Some(1))?);
        Ok(terms)
    }

    #[test]
    fn the_canonical_form_round_trips_and_is_json() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(TERMS_FILE);
        assert_eq!(RoleTerms::load(&path)?, RoleTerms::default());

        let terms = two()?;
        terms.store(&path)?;
        let text = std::fs::read_to_string(&path)?;
        assert_eq!(
            text,
            "{\"version\":1,\"entries\":[\n\
             {\"device\":\"a\",\"until_unix\":1},\n\
             {\"device\":\"b\",\"until_unix\":-2}\n\
             ]}\n"
        );
        let json: serde_json::Value = serde_json::from_str(&text)?;
        assert_eq!(json["version"], 1);
        assert_eq!(json["entries"][1]["until_unix"], -2);
        let mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(RoleTerms::load(&path)?, terms);

        RoleTerms::default().store(&path)?;
        let text = std::fs::read_to_string(&path)?;
        assert_eq!(text, "{\"version\":1,\"entries\":[\n]}\n");
        serde_json::from_str::<serde_json::Value>(&text)?;
        assert_eq!(RoleTerms::load(&path)?, RoleTerms::default());
        Ok(())
    }

    #[test]
    fn any_other_text_is_damaged() -> TestResult {
        let good = two()?.render();
        assert!(RoleTerms::parse(&good).is_some());
        for bad in [
            String::new(),
            "{}".to_owned(),
            good.trim_end().to_owned(),
            good.replace("\"version\":1", "\"version\":2"),
            // Duplicate device and wrong order.
            good.replace("\"device\":\"b\"", "\"device\":\"a\""),
            good.replace("\"device\":\"a\"", "\"device\":\"c\""),
            // Unknown field.
            good.replace("\"until_unix\":1", "\"until_unix\":1,\"by\":\"x\""),
            good.replace("\"until_unix\":1", "\"until_unix\":+1"),
            good.replace("\"until_unix\":1", "\"until_unix\":01"),
            good.replace("\"until_unix\":1", "\"until_unix\": 1"),
            good.replace("\"until_unix\":1", "\"until_unix\":null"),
            good.replace("\"until_unix\":1", "\"until_unix\":9223372036854775808"),
            good.replace("\"device\":\"a\"", "\"device\":\"\""),
            good.replace("},\n", "}\n"),
            good.replace('\n', "\r\n"),
        ] {
            assert!(RoleTerms::parse(&bad).is_none(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn only_a_private_bounded_regular_file_is_read() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(TERMS_FILE);
        two()?.store(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        assert!(RoleTerms::load(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        assert!(RoleTerms::load(&path).is_ok());

        let target = dir.path().join("target");
        std::fs::rename(&path, &target)?;
        std::os::unix::fs::symlink(&target, &path)?;
        assert!(RoleTerms::load(&path).is_err());
        std::fs::remove_file(&target)?;
        assert!(RoleTerms::load(&path).is_err(), "a dangling link is damage");
        std::fs::remove_file(&path)?;

        let oversize = vec![b' '; usize::try_from(MAX_BYTES)? + 1];
        harw_fsutil::write_atomic(&path, &oversize, AtomicWriteOptions::private())?;
        let error = RoleTerms::load(&path).err().ok_or("oversize was read")?;
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        Ok(())
    }

    #[test]
    fn set_reports_changes_and_refuses_what_the_file_cannot_hold() -> TestResult {
        let mut terms = two()?;
        assert!(!terms.set(&device("a")?, Some(1))?);
        assert!(terms.set(&device("a")?, Some(3))?);
        assert_eq!(terms.end(&device("a")?), Some(3));
        assert!(terms.set(&device("a")?, None)?);
        assert!(!terms.set(&device("a")?, None)?);
        assert_eq!(terms.end(&device("a")?), None);

        let before = terms.clone();
        for raw in [
            " ".to_owned(),
            "a\"b".to_owned(),
            "a\\b".to_owned(),
            "a\nb".to_owned(),
            "x".repeat(MAX_DEVICE_BYTES + 1),
        ] {
            let error = terms.set(&DeviceId::from_str(raw), Some(1)).err();
            assert_eq!(
                error.map(|error| error.kind()),
                Some(io::ErrorKind::InvalidInput)
            );
        }
        assert_eq!(terms, before);
        assert!(terms.set(&device(&"x".repeat(MAX_DEVICE_BYTES))?, Some(1))?);
        Ok(())
    }

    #[test]
    fn a_full_file_refuses_new_entries_and_still_loads() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(TERMS_FILE);
        let mut terms = RoleTerms::default();
        for index in 0..MAX_ENTRIES {
            let id = format!("{index:0width$}", width = MAX_DEVICE_BYTES);
            assert!(terms.set(&device(&id)?, Some(i64::MIN))?);
        }
        let full = terms.clone();
        assert!(terms.set(&device("one-more")?, Some(1)).is_err());
        assert_eq!(terms, full);
        terms.store(&path)?;
        assert_eq!(RoleTerms::load(&path)?, terms);
        let first = device(&"0".repeat(MAX_DEVICE_BYTES))?;
        assert!(terms.set(&first, Some(1))?, "an existing entry can change");
        Ok(())
    }
}
