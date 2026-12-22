//! Integrationstest: der volle Lebenszyklus einer `Sentinel`-Instanz, wie
//! ihn das Binary aus Knoten AW2-19 durchläuft — mehrere Sensoren mit
//! unterschiedlichem Schicksal, mehrere Abrufrunden, Telemetrie, Einfrieren
//! zu einem zitierfähigen Beleg.
//!
//! Nutzt ausschließlich die öffentliche API von `harw-dod-sentinel`
//! (`Sentinel`, `SentinelConfig`, `EvidenceBuffer`, `health`, `metrics`) und
//! zwei kleine, hier definierte Mock-Sensoren — kein `harw-dod-*`-Sensor,
//! keine reale Quelle.

mod common;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::{TestError, TestResult, ctx};
use harw_dod_cap::{Bound, Capability, ReadScope, SensorError, SensorHandle};
use harw_dod_sentinel::health::{DegradeReason, NOT_PRESENT_RECHECK, RetryPolicy, SensorHealth};
use harw_dod_sentinel::{Sentinel, SentinelConfig};
use harw_dod_signals::{EventKind, HostSample, Sensor, SensorReading};
use harw_observe::{FieldName, FieldValue, MetricKey, MetricValue, TelemetrySink};
use harw_types::SensorId;
use jiff::{SignedDuration, Timestamp};

/// Sensor mit vorab festgelegten Ergebnissen (FIFO); nach Erschöpfung immer
/// `Ok(SensorReading::default())`.
#[derive(Debug)]
struct ScriptedSensor {
    handle: SensorHandle<Bound>,
    script: Mutex<VecDeque<Result<SensorReading, SensorError>>>,
    calls: AtomicUsize,
}

impl ScriptedSensor {
    fn new(
        id: &str,
        capability: Capability,
        script: Vec<Result<SensorReading, SensorError>>,
    ) -> Arc<Self> {
        let handle = SensorHandle::new(SensorId::from_str(id), capability)
            .bind(ReadScope::from_roots([std::path::PathBuf::from("/proc")]));
        Arc::new(Self {
            handle,
            script: Mutex::new(script.into()),
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Sensor for ScriptedSensor {
    fn handle(&self) -> &SensorHandle<Bound> {
        &self.handle
    }

    fn poll(&self, _now: Timestamp) -> Result<SensorReading, SensorError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.script
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
            .unwrap_or_else(|| Ok(SensorReading::default()))
    }
}

/// Rückgabetyp-Koerzion `Arc<ScriptedSensor>` -> `Arc<dyn Sensor>`, ohne den
/// konkreten `Arc` beim Aufrufer zu verbrauchen (für `.calls()` danach).
fn as_sensor(mock: &Arc<ScriptedSensor>) -> Arc<dyn Sensor> {
    // Zwischenbindung nötig: `Arc::clone` leitet sein `T` sonst aus dem
    // Rückgabetyp ab und erwartet dann `&Arc<dyn Sensor>`. Erst mit
    // festgelegtem `T` greift die Unsizing-Koerzion an der Rückgabe.
    let cloned: Arc<ScriptedSensor> = Arc::clone(mock);
    cloned
}

fn sample(sensor: &str, metric: &'static str, value: f64, now: Timestamp) -> HostSample {
    HostSample {
        sensor: SensorId::from_str(sensor),
        observed_at: now,
        metric: std::borrow::Cow::Borrowed(metric),
        value,
    }
}

/// Ein Sink, der jeden `record()`-Aufruf mitschreibt, um am Ende zu prüfen,
/// dass die Sammelstelle tatsächlich Telemetrie emittiert.
/// Ein aufgezeichneter Aufruf: Name, Wert und die Felder, mit denen er kam.
type RecordedCall = (&'static str, MetricValue, Vec<(FieldName, FieldValue)>);

#[derive(Debug, Default)]
struct RecordingSink {
    records: Mutex<Vec<RecordedCall>>,
}

impl TelemetrySink for RecordingSink {
    fn record(&self, key: &MetricKey, value: MetricValue, labels: &[(FieldName, FieldValue)]) {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((key.name, value, labels.to_vec()));
    }

    fn flush(&self) {}

    fn name(&self) -> &'static str {
        "recording"
    }
}

impl RecordingSink {
    fn count_by_name(&self, name: &str) -> usize {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter(|(recorded_name, ..)| *recorded_name == name)
            .count()
    }
}

#[test]
fn test_full_lifecycle_healthy_transient_and_permanent_sensors() -> TestResult {
    let now0 = Timestamp::UNIX_EPOCH;

    // Sensor 1: liefert dauerhaft, ein Sample je Abruf.
    let healthy = ScriptedSensor::new(
        "healthy-0",
        Capability::ReadProcStat,
        vec![
            Ok(SensorReading {
                samples: vec![sample("healthy-0", "cpu_util_percent", 12.0, now0)],
                events: vec![],
            }),
            Ok(SensorReading {
                samples: vec![sample("healthy-0", "cpu_util_percent", 14.0, now0)],
                events: vec![],
            }),
        ],
    );

    // Sensor 2: ein vorübergehender Fehler, dann Erholung.
    let flaky = ScriptedSensor::new(
        "flaky-0",
        Capability::ReadSysfsThermal,
        vec![
            Err(SensorError::MalformedSource),
            Ok(SensorReading::default()),
        ],
    );

    // Sensor 3: sofort dauerhaft aufgegeben.
    let broken = ScriptedSensor::new(
        "broken-0",
        Capability::ReadProcMeminfo,
        vec![Err(SensorError::OutsideScope)],
    );

    let sink = Arc::new(RecordingSink::default());
    let config = SentinelConfig::new(RetryPolicy::new(5, SignedDuration::from_secs(0)), 64, 64);
    let mut sentinel = Sentinel::new(
        vec![as_sensor(&healthy), as_sensor(&flaky), as_sensor(&broken)],
        Arc::clone(&sink) as Arc<dyn TelemetrySink>,
        config,
    );

    assert_eq!(sentinel.sensor_count(), 3);

    // Runde 1: healthy liefert, flaky scheitert transient, broken scheitert
    // permanent und wird sofort abgemeldet — mit Ereignis.
    let round1 = sentinel.poll_all(now0);
    assert_eq!(round1.samples.len(), 1);
    assert_eq!(round1.events.len(), 1);
    let EventKind::SensorDegraded { sensor } = &round1.events[0].kind else {
        return Err(TestError::Unexpected(format!(
            "expected SensorDegraded in round 1, got {:?}",
            round1.events[0].kind
        )));
    };
    assert_eq!(sensor.as_str(), "broken-0");

    // Runde 2 (backoff = 0, also sofort fällig): healthy liefert erneut,
    // flaky erholt sich, broken wird nicht mehr abgerufen.
    let round2 = sentinel.poll_all(now0);
    assert_eq!(round2.samples.len(), 1);
    assert!(round2.events.is_empty());
    assert_eq!(
        broken.calls(),
        1,
        "a degraded sensor must never be polled again"
    );

    let snapshot = sentinel.health_snapshot();
    let health_of = |id: &str| -> TestResult<SensorHealth> {
        snapshot
            .iter()
            .find(|(sensor_id, _)| sensor_id.as_str() == id)
            .map(|(_, health)| health.clone())
            .ok_or(TestError::Missing("sensor present in snapshot"))
    };
    assert_eq!(health_of("healthy-0")?, SensorHealth::Bound);
    assert_eq!(health_of("flaky-0")?, SensorHealth::Bound);
    assert_eq!(
        health_of("broken-0")?,
        SensorHealth::Degraded {
            reason: DegradeReason::Permanent
        }
    );
    assert_eq!(sentinel.degraded_count(), 1);

    // Der Puffer hat beide Samples (aus Runde 1 und 2) und das eine
    // `SensorDegraded`-Event aus Runde 1 aufgenommen.
    assert_eq!(sentinel.buffer().sample_len(), 2);
    assert_eq!(sentinel.buffer().event_len(), 1);

    // Einfrieren ist deterministisch: zweimal ohne neue Einträge ergibt
    // denselben Beleg.
    let evidence_a = sentinel
        .freeze(now0)
        .map_err(ctx("well-formed buffer content always encodes"))?;
    let evidence_b = sentinel
        .freeze(now0)
        .map_err(ctx("well-formed buffer content always encodes"))?;
    assert_eq!(evidence_a, evidence_b);
    assert_eq!(evidence_a.samples.len(), 2);
    assert_eq!(evidence_a.events.len(), 1);

    // Telemetrie ist tatsächlich geflossen: mindestens ein Abruf je Runde
    // und Sensor, mindestens ein Fehler, genau eine Degradations-Kennzahl
    // je Runde, und ein Füllstand je Ring und Runde.
    assert!(sink.count_by_name("harw_sentinel_sensor_polls_total") >= 4);
    assert!(sink.count_by_name("harw_sentinel_sensor_errors_total") >= 2);
    assert_eq!(sink.count_by_name("harw_sentinel_sensors_degraded"), 2);
    assert_eq!(sink.count_by_name("harw_sentinel_buffer_utilization"), 4);
    Ok(())
}

/// Ein Gerät ohne Temperatursensor (z. B. eine virtuelle Maschine): kein
/// Fehler in der Telemetrie, kein Ereignis, keine Degradation. Später
/// ergänzte Hardware liefert ab der nächsten Nachprüfung.
#[test]
fn test_absent_hardware_stays_neutral_until_it_is_added() -> TestResult {
    let start = Timestamp::UNIX_EPOCH;
    let recheck = start
        .checked_add(NOT_PRESENT_RECHECK)
        .map_err(ctx("timestamp in range"))?;
    let early = start
        .checked_add(SignedDuration::from_secs(3599))
        .map_err(ctx("timestamp in range"))?;
    let thermal = ScriptedSensor::new(
        "thermal-0",
        Capability::ReadSysfsThermal,
        vec![
            Err(SensorError::NotPresent),
            Ok(SensorReading {
                samples: vec![sample("thermal-0", "temperature_celsius_cpu", 45.0, recheck)],
                events: vec![],
            }),
        ],
    );
    let sink = Arc::new(RecordingSink::default());
    let mut sentinel = Sentinel::new(
        vec![as_sensor(&thermal)],
        Arc::clone(&sink) as Arc<dyn TelemetrySink>,
        SentinelConfig::default(),
    );

    for now in [start, early] {
        let round = sentinel.poll_all(now);
        assert!(round.samples.is_empty());
        assert!(round.events.is_empty());
        assert_eq!(thermal.calls(), 1);
        assert_eq!(sentinel.degraded_count(), 0);
        assert_eq!(
            sentinel.health_snapshot()[0].1,
            SensorHealth::NotPresent {
                next_check: recheck
            }
        );
    }
    assert_eq!(sink.count_by_name("harw_sentinel_sensor_errors_total"), 0);
    assert_eq!(sentinel.buffer().event_len(), 0);

    let found = sentinel.poll_all(recheck);
    assert_eq!(found.samples.len(), 1);
    assert_eq!(sentinel.health_snapshot()[0].1, SensorHealth::Bound);
    Ok(())
}

/// Ein sicherheitsrelevanter Sensor darf „nicht vorhanden" nicht melden:
/// seine fehlende Quelle bleibt ein Fehler mit Ereignis.
#[test]
fn test_a_listener_claiming_absent_hardware_degrades_with_an_event() {
    let listener = ScriptedSensor::new(
        "listener-0",
        Capability::ReadProcNet,
        vec![Err(SensorError::NotPresent)],
    );
    let sink = Arc::new(RecordingSink::default());
    let mut sentinel = Sentinel::new(
        vec![as_sensor(&listener)],
        Arc::clone(&sink) as Arc<dyn TelemetrySink>,
        SentinelConfig::default(),
    );

    let round = sentinel.poll_all(Timestamp::UNIX_EPOCH);
    assert_eq!(round.events.len(), 1);
    assert_eq!(sink.count_by_name("harw_sentinel_sensor_errors_total"), 1);
    assert_eq!(
        sentinel.health_snapshot()[0].1,
        SensorHealth::Degraded {
            reason: DegradeReason::Permanent
        }
    );
}

#[test]
fn test_ring_buffer_capacity_bounds_survive_a_full_lifecycle() {
    // Kapazität 1 je Ring: jede neue Runde verdrängt die vorherige.
    let sensor = ScriptedSensor::new(
        "loud-0",
        Capability::ReadProcNetDev,
        vec![
            Ok(SensorReading {
                samples: vec![sample(
                    "loud-0",
                    "bytes_sent_total",
                    1.0,
                    Timestamp::UNIX_EPOCH,
                )],
                events: vec![],
            }),
            Ok(SensorReading {
                samples: vec![sample(
                    "loud-0",
                    "bytes_sent_total",
                    2.0,
                    Timestamp::UNIX_EPOCH,
                )],
                events: vec![],
            }),
        ],
    );
    let mut sentinel = Sentinel::new(
        vec![as_sensor(&sensor)],
        Arc::new(harw_observe::NullSink),
        SentinelConfig::new(RetryPolicy::default(), 1, 1),
    );

    sentinel.poll_all(Timestamp::UNIX_EPOCH);
    sentinel.poll_all(Timestamp::UNIX_EPOCH);

    assert_eq!(sentinel.buffer().sample_len(), 1);
    let remaining: Vec<f64> = sentinel.buffer().samples().map(|s| s.value).collect();
    assert_eq!(remaining, vec![2.0]);
}
