//! An independent look at the new target. It only reads the kernel state of
//! one cgroup and the current DoD page, and an unknown reading is never healthy.

use std::{
    fs::File,
    io::{self, Read as _},
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    path::Path,
};

use harw_fsutil::{OpenMode, open_beneath, open_dir_nofollow};
use harw_protocol::dod::{FindingRow, Snapshot};
use harw_session_host::HostError;
use harw_types::{ContentDigest, ImpactSeverity, dod_audit::observed_cgroup};
use serde::Serialize;

use super::{Result, assessment};

const MOUNT: &str = "/sys/fs/cgroup";
const CGROUP2_MAGIC: i128 = 0x6367_7270;
const MAX_EVENTS: u64 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reading {
    Absent,
    Present(Sample),
}

/// `target` commits to boot, path and inode, like the target of a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Sample {
    pub target: ContentDigest,
    pub running: Option<bool>,
    pub frozen: Option<bool>,
}

fn unreadable() -> HostError {
    HostError::Storage("Das Ziel ist nicht sicher lesbar, sein Zustand ist unbekannt.".into())
}

/// An error is an unknown state and never an absent target.
pub(super) fn read(scope: &str) -> Result<Reading> {
    let root = open_dir_nofollow(Path::new(MOUNT))
        .map(File::from)
        .map_err(|_| unreadable())?;
    let system = rustix::fs::fstatfs(&root).map_err(|_| unreadable())?;
    if i128::from(system.f_type) != CGROUP2_MAGIC {
        return Err(unreadable());
    }
    let mut boot = String::new();
    File::open("/proc/sys/kernel/random/boot_id")
        .and_then(|file| file.take(64).read_to_string(&mut boot))
        .map_err(|_| unreadable())?;
    let boot = boot.trim_end_matches('\n');
    if !harw_dod_client::is_uuid_v4(boot) {
        return Err(unreadable());
    }
    read_beneath(&root, boot, scope)
}

pub(super) fn read_beneath(root: &File, boot: &str, scope: &str) -> Result<Reading> {
    let relative = scope
        .strip_prefix("/sys/fs/cgroup/")
        .map(Path::new)
        .ok_or_else(unreadable)?;
    let open = || open_beneath(root.as_fd(), relative, OpenMode::read_only());
    let directory = match open() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Reading::Absent),
        other => other.map_err(|_| unreadable())?,
    };
    let identity = |file: &File| -> Result<(u64, u64)> {
        let meta = file.metadata().map_err(|_| unreadable())?;
        meta.is_dir()
            .then(|| (meta.dev(), meta.ino()))
            .ok_or_else(unreadable)
    };
    let (device, inode) = identity(&directory)?;
    if device != identity(root)?.0 {
        return Err(unreadable());
    }
    let target = observed_cgroup(boot, scope, inode).ok_or_else(unreadable)?;
    let events = events(&directory);
    let flag = |name: &str| events.as_deref().and_then(|text| flag(text, name));
    let (running, frozen) = (flag("populated"), flag("frozen"));
    // The same path can name another cgroup by now.
    let again = open().map_err(|_| unreadable())?;
    if identity(&again)? != (device, inode) {
        return Err(unreadable());
    }
    Ok(Reading::Present(Sample {
        target,
        running,
        frozen,
    }))
}

fn events(directory: &File) -> Option<String> {
    let path = Path::new("cgroup.events");
    let file = open_beneath(directory.as_fd(), path, OpenMode::read_only()).ok()?;
    let mut text = String::new();
    file.take(MAX_EVENTS + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= MAX_EVENTS).then_some(text)
}

/// None for a missing, repeated or malformed line.
fn flag(text: &str, name: &str) -> Option<bool> {
    let mut values = text
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(key, _)| *key == name)
        .map(|(_, value)| value);
    match (values.next(), values.next()) {
        (Some("0"), None) => Some(false),
        (Some("1"), None) => Some(true),
        _ => None,
    }
}

/// Why the new target is not verified yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Unmet {
    StepsOpen,
    TargetUnreadable,
    TargetAbsent,
    TargetChanged,
    TooEarly,
    NotRunning,
    Frozen,
    HealthNotNewer,
    SensorsIncomplete,
    FindingOnTarget,
    FindingsUnclear,
    NewOccurrence,
}

impl Unmet {
    pub fn text(self) -> &'static str {
        match self {
            Self::StepsOpen => "Nicht alle Schritte bis zum frischen Start sind erledigt.",
            Self::TargetUnreadable => "Das neue Ziel ist nicht lesbar, sein Zustand ist unbekannt.",
            Self::TargetAbsent => "Das neue Ziel existiert nicht.",
            Self::TargetChanged => "Das Ziel ist nicht mehr das beim frischen Start festgehaltene.",
            Self::TooEarly => "Der frische Start liegt noch keine Minute zurück.",
            Self::NotRunning => "Dass am neuen Ziel Prozesse laufen, ist nicht bestätigt.",
            Self::Frozen => "Dass das neue Ziel nicht angehalten ist, ist nicht bestätigt.",
            Self::HealthNotNewer => {
                "Der Gesundheitsbericht des Sentinels ist nicht neuer als der frische Start."
            }
            Self::SensorsIncomplete => "Nicht alle erwarteten Sensoren melden sich.",
            Self::FindingOnTarget => "Zum neuen Ziel liegt ein Befund vor.",
            Self::FindingsUnclear => {
                "Befunde seit dem frischen Start sind unvollständig oder nicht zuordenbar."
            }
            Self::NewOccurrence => "Der Vorfall hat seit dem frischen Start neue Befunde.",
        }
    }
}

/// Whether the sensors cover the time since the start without a finding on
/// the target. The count names lower findings of an unknown origin.
pub(super) fn protection(
    snapshot: &Snapshot,
    target: ContentDigest,
    started_unix: i64,
) -> (Vec<Unmet>, usize) {
    let target = target.to_string();
    let on_target = |row: &FindingRow| {
        let origin = row.attribution.as_ref().and_then(|row| row.cgroup.as_ref());
        origin.is_some_and(|cgroup| cgroup.target_digest == target)
            || row
                .containment
                .as_ref()
                .is_some_and(|sample| sample.target_digest == target)
    };
    let unassigned = |row: &&FindingRow| {
        row.observed_unix >= started_unix
            && row.containment.is_none()
            && row
                .attribution
                .as_ref()
                .is_none_or(|origin| origin.cgroup.is_none())
    };
    // An unknown severity counts as a high one.
    let (lower, serious): (Vec<_>, Vec<_>) =
        snapshot.findings.iter().filter(unassigned).partition(|row| {
            row.severity
                .parse::<ImpactSeverity>()
                .is_ok_and(|severity| severity < ImpactSeverity::High)
        });
    // A shortened page is enough only if it reaches back before the start.
    let uncovered = !snapshot.findings_complete
        && snapshot
            .findings
            .iter()
            .all(|row| row.observed_unix >= started_unix);
    let unmet = [
        (
            snapshot
                .health_written_unix
                .is_none_or(|written| written <= started_unix),
            Unmet::HealthNotNewer,
        ),
        (
            assessment::sensors_incomplete(snapshot),
            Unmet::SensorsIncomplete,
        ),
        (
            snapshot.findings.iter().any(on_target),
            Unmet::FindingOnTarget,
        ),
        (!serious.is_empty() || uncovered, Unmet::FindingsUnclear),
    ];
    (
        unmet
            .into_iter()
            .filter_map(|(present, reason)| present.then_some(reason))
            .collect(),
        lower.len(),
    )
}
