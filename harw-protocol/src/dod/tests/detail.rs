use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn verified() -> Snapshot {
    let mut snapshot = empty();
    snapshot.source = ExportSource::System;
    snapshot.as_of_unix = 30;
    snapshot.health = ReadState::Readable;
    snapshot.health_schema_version = Some(SCHEMA_V1);
    snapshot.health_written_unix = Some(29);
    snapshot.health_stale = Some(false);
    snapshot.findings_state = ReadState::Readable;
    snapshot
}

fn sensor() -> SensorRow {
    SensorRow {
        id: "cpu-0".into(),
        state: SensorState::Degraded,
        last_ok_unix: Some(20),
        readings: 3,
        errors: 1,
        readings_reported: true,
        errors_reported: true,
        reason: Some("permanent".into()),
        detail: Some(SensorDetail {
            family: Some(SensorFamily::Cpu),
            capability: Some("read-proc-stat".into()),
            configured: Some(true),
            provenance: Some(SensorProvenance::Procfs),
            last_poll_unix: Some(25),
            dropped: Some(0),
            history: Some(vec![SensorTransition {
                at_unix: 25,
                state: SensorState::Degraded,
                reason: Some("permanent".into()),
            }]),
        }),
    }
}

fn finding(attribution: Option<FindingAttribution>) -> FindingRow {
    FindingRow {
        id: "finding".into(),
        rule: "exec".into(),
        severity: "high".into(),
        observed_unix: 5,
        summary: "evidence".into(),
        instance: None,
        sequence: None,
        scope_obfuscated: false,
        basis: None,
        sensor: None,
        record_digest: None,
        containment: None,
        attribution,
        origin: None,
    }
}

fn attributed() -> FindingAttribution {
    FindingAttribution {
        uid: Some(0),
        process: Some(FindingProcess {
            pid: 42,
            comm: Some("curl".into()),
            start_boottime_ns: Some(7),
        }),
        cgroup: Some(FindingCgroup {
            kernel_id: 77,
            target_digest: "ab".repeat(32),
        }),
    }
}

#[test]
fn sensor_detail_is_optional_bounded_and_tolerates_newer_producers() -> TestResult {
    let mut snapshot = verified();
    snapshot.sensors.push(sensor());
    snapshot.validate()?;
    let wire = serde_json::to_value(&snapshot)?;
    assert_eq!(serde_json::from_value::<Snapshot>(wire.clone())?, snapshot);

    let mut legacy = wire.clone();
    legacy["sensors"][0]
        .as_object_mut()
        .ok_or("sensor")?
        .remove("detail");
    let legacy = serde_json::from_value::<Snapshot>(legacy)?;
    legacy.validate()?;
    assert_eq!(legacy.sensors[0].detail, None);

    let mut newer = wire;
    newer["sensors"][0]["detail"] =
        serde_json::json!({"family": "quantum", "provenance": "satellite", "later": 1});
    let newer = serde_json::from_value::<Snapshot>(newer)?;
    newer.validate()?;
    let detail = newer.sensors[0].detail.as_ref().ok_or("detail")?;
    assert_eq!(detail.family, Some(SensorFamily::Unknown));
    assert_eq!(detail.provenance, Some(SensorProvenance::Unknown));
    assert_eq!(detail.dropped, None);
    assert_eq!(detail.history, None);

    for case in 0..4 {
        let mut bad = snapshot.clone();
        let detail = bad.sensors[0].detail.as_mut().ok_or("detail")?;
        let change = SensorTransition {
            at_unix: 1,
            state: SensorState::Bound,
            reason: None,
        };
        match case {
            0 => detail.capability = Some("read proc".into()),
            1 => detail.history = Some(vec![change; MAX_SENSOR_HISTORY + 1]),
            2 => {
                detail.history = Some(vec![SensorTransition {
                    reason: Some("x".repeat(MAX_LABEL_BYTES + 1)),
                    ..change
                }]);
            }
            // An unverified export cannot establish the configured roster.
            _ => bad.source = ExportSource::Unverified,
        }
        assert!(bad.validate().is_err(), "accepted invalid case {case}");
    }
    Ok(())
}

#[test]
fn unknown_attribution_is_explicit_and_only_a_verified_source_carries_it() -> TestResult {
    let unknown = FindingAttribution {
        uid: None,
        process: None,
        cgroup: None,
    };
    let mut snapshot = verified();
    snapshot.findings = vec![
        finding(None),
        finding(Some(unknown.clone())),
        finding(Some(attributed())),
    ];
    snapshot.validate()?;
    let wire = serde_json::to_value(&snapshot)?;
    assert!(wire["findings"][0].get("attribution").is_none());
    assert_eq!(
        wire["findings"][1]["attribution"],
        serde_json::json!({"uid": null, "process": null, "cgroup": null})
    );
    assert_eq!(wire["findings"][2]["attribution"]["uid"], 0);
    assert_eq!(
        wire["findings"][2]["attribution"]["process"]["start_boottime_ns"],
        7
    );
    // An older host sends no start time. It stays absent in both directions.
    let mut older = wire.clone();
    older["findings"][2]["attribution"]["process"]
        .as_object_mut()
        .ok_or("process")?
        .remove("start_boottime_ns");
    let older = serde_json::from_value::<Snapshot>(older)?;
    older.validate()?;
    let process = older.findings[2]
        .attribution
        .as_ref()
        .and_then(|known| known.process.as_ref())
        .ok_or("process")?;
    assert_eq!(process.start_boottime_ns, None);
    assert!(
        serde_json::to_value(&older)?["findings"][2]["attribution"]["process"]
            .get("start_boottime_ns")
            .is_none()
    );
    assert_eq!(serde_json::from_value::<Snapshot>(wire)?, snapshot);

    let mut unverified = empty();
    unverified.source = ExportSource::Unverified;
    unverified.findings_state = ReadState::Readable;
    unverified.findings = vec![finding(None)];
    unverified.validate()?;
    unverified.findings = vec![finding(Some(unknown))];
    assert!(unverified.validate().is_err());

    for case in 0..7 {
        let mut row = finding(Some(attributed()));
        let known = row.attribution.as_mut().ok_or("attribution")?;
        match case {
            0 => known.uid = None,
            1 => known.cgroup = None,
            2 => known.process.as_mut().ok_or("process")?.pid = 0,
            3 => known.process.as_mut().ok_or("process")?.comm = Some("a\nb".into()),
            4 => known.cgroup.as_mut().ok_or("cgroup")?.target_digest = "ab".into(),
            5 => known.process.as_mut().ok_or("process")?.start_boottime_ns = Some(0),
            _ => row.scope_obfuscated = true,
        }
        snapshot.findings = vec![row];
        assert!(snapshot.validate().is_err(), "accepted invalid case {case}");
    }
    Ok(())
}
