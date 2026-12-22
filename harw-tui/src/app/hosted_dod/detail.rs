//! Sensor detail and finding attribution as the host reported them. A missing
//! group was not reported, a missing value is unknown, and neither reads as
//! zero or "no". Attribution describes a past observation, not a live process.

use harw_protocol::dod::{
    FindingAttribution, MAX_SENSOR_HISTORY, SensorDetail, SensorFamily, SensorProvenance,
    SensorState,
};

use super::clean;
use crate::i18n::{tr, tr_args};

pub(super) fn sensor(detail: Option<&SensorDetail>) -> Vec<String> {
    let Some(detail) = detail else {
        return vec![
            tr(
                "activity_chrome.dod_sensor_detail_missing",
                "Sensor details not reported by this source",
            )
            .to_owned(),
        ];
    };
    let capability = known(detail.capability.as_deref().map(clean));
    let configured = match detail.configured {
        Some(true) => tr("common.yes", "Yes"),
        Some(false) => tr("common.no", "No"),
        None => unknown(),
    };
    // The wire keeps the oldest change first.
    let changes: Option<Vec<String>> = detail.history.as_ref().map(|history| {
        history
            .iter()
            .rev()
            .take(MAX_SENSOR_HISTORY)
            .map(|change| {
                let row = format!("{} · {}", change.at_unix, state(change.state));
                match &change.reason {
                    Some(reason) => format!("{row} · {}", clean(reason)),
                    None => row,
                }
            })
            .collect()
    });
    let mut lines = vec![
        tr_args(
            "activity_chrome.dod_sensor_kind",
            "Family: {family} · Capability: {capability}",
            &[
                ("family", detail.family.map_or_else(unknown, family)),
                ("capability", &capability),
            ],
        ),
        tr_args(
            "activity_chrome.dod_sensor_origin",
            "Configured: {configured} · Data source: {source}",
            &[
                ("configured", configured),
                ("source", detail.provenance.map_or_else(unknown, source)),
            ],
        ),
        tr_args(
            "activity_chrome.dod_sensor_poll",
            "Last poll: {time} · Dropped since producer start: {dropped}",
            &[
                ("time", &known(detail.last_poll_unix)),
                ("dropped", &known(detail.dropped)),
            ],
        ),
        tr_args(
            "activity_chrome.dod_sensor_history",
            "Retained health changes, newest first: {count}",
            &[("count", &known(changes.as_ref().map(Vec::len)))],
        ),
    ];
    lines.extend(changes.into_iter().flatten());
    lines
}

pub(super) fn attribution(checked: Option<&FindingAttribution>) -> Vec<String> {
    let Some(checked) = checked else {
        return vec![
            tr(
                "activity_chrome.dod_attribution_unchecked",
                "Attribution not checked by this source",
            )
            .to_owned(),
        ];
    };
    let process = checked.process.as_ref();
    let cgroup = checked.cgroup.as_ref();
    let command = process.and_then(|process| process.comm.as_deref());
    vec![
        // The observed process chooses its command name, so nothing follows it.
        tr_args(
            "activity_chrome.dod_attribution_subject",
            "At observation · UID: {uid} · PID: {pid} · Command: {command}",
            &[
                ("uid", &known(checked.uid)),
                ("pid", &known(process.map(|process| process.pid))),
                ("command", &known(command.map(clean))),
            ],
        ),
        tr_args(
            "activity_chrome.dod_attribution_start",
            "Process start (ns since boot): {start}",
            &[(
                "start",
                &known(process.and_then(|process| process.start_boottime_ns)),
            )],
        ),
        tr_args(
            "activity_chrome.dod_attribution_cgroup",
            "Cgroup: {kernel_id} · Target: {digest}",
            &[
                ("kernel_id", &known(cgroup.map(|cgroup| cgroup.kernel_id))),
                (
                    "digest",
                    &known(cgroup.map(|cgroup| clean(&cgroup.target_digest))),
                ),
            ],
        ),
    ]
}

fn unknown() -> &'static str {
    tr("common.unknown", "Unknown")
}

fn known(value: Option<impl ToString>) -> String {
    value.map_or_else(|| unknown().to_owned(), |value| value.to_string())
}

fn family(value: SensorFamily) -> &'static str {
    match value {
        SensorFamily::Cpu => tr("activity_chrome.dod_family_cpu", "CPU"),
        SensorFamily::Memory => tr("activity_chrome.dod_family_memory", "Memory"),
        SensorFamily::Thermal => tr("activity_chrome.dod_family_thermal", "Temperature"),
        SensorFamily::Gpu => tr("activity_chrome.dod_family_gpu", "GPU"),
        SensorFamily::BlockIo => tr("activity_chrome.dod_family_block_io", "Block I/O"),
        SensorFamily::ProcessCgroup => tr(
            "activity_chrome.dod_family_process_cgroup",
            "Processes and cgroups",
        ),
        SensorFamily::Network => tr("activity_chrome.dod_family_network", "Network"),
        SensorFamily::Integrity => tr("activity_chrome.dod_family_integrity", "Integrity"),
        SensorFamily::Container => tr("activity_chrome.dod_family_container", "Containers"),
        SensorFamily::Advisory => tr("activity_chrome.dod_family_advisory", "Advisories"),
        SensorFamily::Probe => tr("activity_chrome.dod_family_probe", "Probes"),
        SensorFamily::Sandbox => tr("activity_chrome.dod_family_sandbox", "Sandbox"),
        SensorFamily::Unknown => unknown(),
    }
}

/// Kernel interfaces keep their own names in every language.
fn source(value: SensorProvenance) -> &'static str {
    match value {
        SensorProvenance::Procfs => "procfs",
        SensorProvenance::Sysfs => "sysfs",
        SensorProvenance::Cgroupfs => "cgroupfs",
        SensorProvenance::LocalFiles => tr("activity_chrome.dod_source_local_files", "Local files"),
        SensorProvenance::ProbeIpc => tr("activity_chrome.dod_source_probe_ipc", "Probe IPC"),
        SensorProvenance::Unknown => unknown(),
    }
}

/// Producer tokens, as in the state of the row above.
fn state(value: SensorState) -> &'static str {
    match value {
        SensorState::Bound => "bound",
        SensorState::Retrying => "retrying",
        SensorState::Degraded => "degraded",
        SensorState::NotPresent => "not_present",
        SensorState::Unknown => unknown(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::with_language;
    use harw_config::UiLanguage;
    use harw_protocol::dod::{FindingCgroup, FindingProcess, SensorTransition};

    fn change(at_unix: i64, reason: Option<&str>) -> SensorTransition {
        SensorTransition {
            at_unix,
            state: SensorState::Degraded,
            reason: reason.map(str::to_owned),
        }
    }

    #[test]
    fn missing_sensor_detail_unknown_values_and_real_zeros_stay_distinct() {
        with_language(UiLanguage::English, || {
            assert_eq!(sensor(None), ["Sensor details not reported by this source"]);
            assert_eq!(
                sensor(Some(&SensorDetail::default())),
                [
                    "Family: Unknown · Capability: Unknown",
                    "Configured: Unknown · Data source: Unknown",
                    "Last poll: Unknown · Dropped since producer start: Unknown",
                    "Retained health changes, newest first: Unknown",
                ]
            );
            let zero = SensorDetail {
                family: Some(SensorFamily::BlockIo),
                capability: Some("disk_stats".into()),
                configured: Some(false),
                provenance: Some(SensorProvenance::Procfs),
                last_poll_unix: Some(0),
                dropped: Some(0),
                history: Some(Vec::new()),
            };
            assert_eq!(
                sensor(Some(&zero)),
                [
                    "Family: Block I/O · Capability: disk_stats",
                    "Configured: No · Data source: procfs",
                    "Last poll: 0 · Dropped since producer start: 0",
                    "Retained health changes, newest first: 0",
                ]
            );
        });
    }

    #[test]
    fn history_is_bounded_newest_first_and_one_line_per_change() {
        with_language(UiLanguage::English, || {
            let mut history: Vec<_> = (1..=10).map(|time| change(time, None)).collect();
            history.push(change(11, Some("a\u{1b}[31mb\nc")));
            let detail = SensorDetail {
                history: Some(history),
                ..SensorDetail::default()
            };
            let lines = sensor(Some(&detail));
            assert_eq!(lines.len(), 4 + MAX_SENSOR_HISTORY);
            assert_eq!(lines[3], "Retained health changes, newest first: 8");
            assert!(lines[4].starts_with("11 · degraded · a"));
            assert!(lines[4].ends_with("b c"));
            assert!(!lines[4].chars().any(char::is_control));
            assert_eq!(lines[5], "10 · degraded");
            assert_eq!(lines[11], "4 · degraded");
        });
    }

    #[test]
    fn names_from_a_newer_producer_read_as_unknown() {
        with_language(UiLanguage::English, || {
            let detail: SensorDetail = serde_json::from_value(serde_json::json!({
                "family": "quantum",
                "provenance": "elsewhere",
                "history": [
                    {"at_unix": 7, "state": "not_present"},
                    {"at_unix": 8, "state": "paused"},
                ],
            }))
            .expect("newer detail");
            let lines = sensor(Some(&detail));
            assert_eq!(lines[0], "Family: Unknown · Capability: Unknown");
            assert_eq!(lines[1], "Configured: Unknown · Data source: Unknown");
            assert_eq!(lines[4], "8 · Unknown");
            assert_eq!(lines[5], "7 · not_present");
        });
    }

    #[test]
    fn unchecked_unknown_and_root_attribution_stay_distinct() {
        with_language(UiLanguage::English, || {
            assert_eq!(
                attribution(None),
                ["Attribution not checked by this source"]
            );
            let mut checked = FindingAttribution {
                uid: None,
                process: None,
                cgroup: None,
            };
            assert_eq!(
                attribution(Some(&checked)),
                [
                    "At observation · UID: Unknown · PID: Unknown · Command: Unknown",
                    "Process start (ns since boot): Unknown",
                    "Cgroup: Unknown · Target: Unknown",
                ]
            );
            let digest = "ab".repeat(32);
            checked.uid = Some(0);
            checked.process = Some(FindingProcess {
                pid: 42,
                comm: None,
                start_boottime_ns: Some(7),
            });
            checked.cgroup = Some(FindingCgroup {
                kernel_id: 9,
                target_digest: digest.clone(),
            });
            assert_eq!(
                attribution(Some(&checked)),
                [
                    "At observation · UID: 0 · PID: 42 · Command: Unknown".to_owned(),
                    "Process start (ns since boot): 7".to_owned(),
                    format!("Cgroup: 9 · Target: {digest}"),
                ]
            );
        });
    }

    #[test]
    fn a_hostile_command_name_cannot_steer_the_terminal() {
        with_language(UiLanguage::English, || {
            let checked = FindingAttribution {
                uid: Some(1000),
                process: Some(FindingProcess {
                    pid: 42,
                    comm: Some("sh\n\u{1b}[2J\u{202e}x".into()),
                    start_boottime_ns: None,
                }),
                cgroup: None,
            };
            let lines = attribution(Some(&checked));
            assert_eq!(lines.len(), 3);
            assert!(lines[0].starts_with("At observation · UID: 1000 · PID: 42 · Command: sh "));
            assert!(!lines[0].chars().any(char::is_control));
            assert!(!lines[0].contains('\u{202e}'));
        });
    }
}
