//! Descriptor-proven admission of the installed Sentinel export.

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use harw_dod_client::findings::{VerifiedExportTail, VerifiedFindingsExport};
use harw_dod_client::{FindingsTail, MAX_TAIL_BYTES, SYSTEM_EXPORT_DIR};
use harw_types::HostId;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::invalid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SourceIdentity {
    pub host: HostId,
    pub uid: u32,
    pub device: u64,
    pub inode: u64,
}

/// The fixed export installed for this local observation host.
pub struct DodSystemSource {
    export: VerifiedFindingsExport,
    pub(super) identity: SourceIdentity,
}

impl DodSystemSource {
    /// The installed, descriptor-pinned source for an independently authorized
    /// assigned read. No request path or home fallback is accepted.
    #[must_use]
    pub fn verified_export(&self) -> &VerifiedFindingsExport {
        &self.export
    }

    #[must_use]
    pub fn export_host(&self) -> &HostId {
        &self.identity.host
    }

    /// Resolve the dedicated Sentinel UID and kernel hostname from local installation state.
    pub fn open() -> io::Result<Self> {
        let uid = sentinel_uid()?;
        let host =
            HostId::try_from_str(read_bounded(Path::new("/proc/sys/kernel/hostname"), 256)?.trim())
                .map_err(|_| invalid())?;
        for path in ["/", "/var", "/var/lib"] {
            check_directory(Path::new(path), 0)?;
        }
        let path = Path::new(SYSTEM_EXPORT_DIR);
        check_directory(path.parent().ok_or_else(invalid)?, uid)?;
        Self::open_verified(path, uid, host)
    }

    pub(super) fn open_verified(path: &Path, uid: u32, host: HostId) -> io::Result<Self> {
        let export = VerifiedFindingsExport::open(path, uid).map_err(io::Error::other)?;
        let (device, inode) = export.identity();
        Ok(Self {
            export,
            identity: SourceIdentity {
                host,
                uid,
                device,
                inode,
            },
        })
    }

    /// Check the source identity and read a bounded export tail. A verified absent
    /// export is returned as `None`. A damaged line is reported in the capture
    /// and costs only itself. A readable record of a foreign host still refuses
    /// the whole batch: the export then does not belong to this source.
    pub fn tail(&self, now: OffsetDateTime) -> io::Result<Option<VerifiedExportTail>> {
        match self.export.read_checked(MAX_TAIL_BYTES, now) {
            Ok(tail)
                if tail
                    .tail
                    .lines
                    .iter()
                    .all(|line| line.host == self.identity.host) =>
            {
                Ok(Some(tail))
            }
            Err(error) if error.is_not_found() && self.verified_empty()? => Ok(None),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "foreign Sentinel host in findings export",
            )),
            Err(error) => Err(io::Error::other(error)),
        }
    }

    /// Establish an empty history without asserting working sensors.
    pub fn verified_empty(&self) -> io::Result<bool> {
        self.export.verified_empty().map_err(io::Error::other)
    }

    /// Read the verified health report, including stale reports.
    pub fn health_report(&self) -> io::Result<Option<harw_dod_client::HealthReport>> {
        self.export.read_health().map_err(io::Error::other)
    }

    pub(super) fn health_document(
        &self,
    ) -> io::Result<harw_dod_client::health::HealthDocumentRead> {
        self.export.read_health_document().map_err(io::Error::other)
    }

    pub(super) fn health(
        &self,
        now: OffsetDateTime,
    ) -> io::Result<Option<harw_dod_client::HealthReport>> {
        use harw_dod_client::health::HealthDocumentRead;
        let report = match self.health_document()? {
            HealthDocumentRead::Supported(report) => Some(report),
            HealthDocumentRead::Missing | HealthDocumentRead::Unsupported { .. } => None,
        };
        Ok(report.filter(|report| {
            report.written_at <= now && !report.is_stale(now, harw_ops::dod::HEALTH_MAX_AGE)
        }))
    }

    pub(super) fn snapshot(
        &self,
        findings: FindingsTail,
        health: Option<harw_dod_client::HealthReport>,
        now: OffsetDateTime,
    ) -> harw_ops::dod::DodSnapshot {
        use harw_dod_client::{
            ConfigReport, DodStatus, ExportPaths, ExportSource, ExportState, WardenState,
            install_state,
        };
        let summary = findings.summarize(std::time::Duration::from_secs(86_400), now);
        let health_export = if health.is_some() {
            ExportState::Readable
        } else {
            ExportState::Missing
        };
        let status = DodStatus {
            install: install_state(Path::new("/usr/libexec/harw")),
            config: ConfigReport::Unreadable {
                path: "/etc/harw-dod/config.toml".into(),
                reason: "configuration was not assessed by the triage executor".into(),
            },
            units: Vec::new(),
            warden: WardenState::Unknown,
            health,
            unsupported_health_schema_version: None,
            health_export,
            findings: summary,
            findings_export: ExportState::Readable,
            export_paths: ExportPaths::in_dir(Path::new(SYSTEM_EXPORT_DIR), ExportSource::System),
        };
        harw_ops::dod::DodSnapshot {
            status,
            findings: Some(findings),
            as_of: now,
            notes: Vec::new(),
        }
    }
}

pub(super) fn check_directory(path: &Path, owner: u32) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && meta.uid() == owner && meta.mode() & 0o022 == 0 {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "DoD installation directory refused",
        ))
    }
}

fn read_bounded(path: &Path, limit: u64) -> io::Result<String> {
    let mut text = String::new();
    File::open(path)?
        .take(limit + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 <= limit {
        Ok(text)
    } else {
        Err(invalid())
    }
}

fn sentinel_uid() -> io::Result<u32> {
    let passwd = read_bounded(Path::new("/etc/passwd"), 1024 * 1024)?;
    let mut matches = passwd.lines().filter_map(|line| {
        let mut fields = line.split(':');
        (fields.next()? == "harw-sentinel").then_some(fields.nth(1)?.parse::<u32>().ok()?)
    });
    let uid = matches.next().filter(|uid| *uid != 0).ok_or_else(invalid)?;
    if matches.next().is_some() {
        return Err(invalid());
    }
    Ok(uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_verified_empty_and_refuses_a_foreign_host() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let uid = temp.path().metadata()?.uid();
        let now = OffsetDateTime::parse(
            "2026-12-01T00:00:00Z",
            &time::format_description::well_known::Rfc3339,
        )?;
        let source =
            DodSystemSource::open_verified(temp.path(), uid, HostId::try_from_str("host-a")?)?;
        assert!(source.verified_empty()?);
        assert!(source.tail(now)?.is_none());
        fs::write(
            temp.path().join("findings.jsonl"),
            concat!(
                r#"{"finding_id":"legacy-1","host":"host-b","rule_id":"listener-new","severity":"high","summary":"fixture","observed_at":"2026-11-30T00:00:00Z"}"#,
                "\n"
            ),
        )?;
        assert!(source.tail(now).is_err());
        Ok(())
    }
}
