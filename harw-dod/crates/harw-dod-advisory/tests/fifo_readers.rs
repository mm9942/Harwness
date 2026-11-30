#![cfg(any(target_os = "freebsd", target_os = "linux"))]

use std::{fs, sync::mpsc, thread, time::Duration};

use harw_dod_advisory::{
    AdvisoryConfig, AdvisorySensor, DATABASE_FRESHNESS_FILE, DatabaseFreshness,
    LOCKFILE_ERRORS_METRIC,
};
use harw_dod_signals::Sensor as _;
use harw_types::SensorId;
use jiff::Timestamp;
use rustix::fs::{CWD, Mode, mkfifoat};

harw_test_support::define_test_error!(pub(crate));

#[test]
fn test_review_d1_fifo_readers_do_not_wait_for_a_writer() -> TestResult {
    let fixture = tempfile::tempdir().map_err(ctx("temporary database"))?;
    let database = fixture.path();
    let crate_dir = database.join("crates/fixture");
    fs::create_dir_all(&crate_dir).map_err(ctx("create the crate directory"))?;
    fs::write(crate_dir.join("RUSTSEC-2000-0001.md"), "")
        .map_err(ctx("create an advisory database entry"))?;
    let lockfile = database.join("Cargo.lock");
    for fifo in [database.join(DATABASE_FRESHNESS_FILE), lockfile.clone()] {
        mkfifoat(CWD, &fifo, Mode::RUSR | Mode::WUSR).map_err(ctx("create FIFO"))?;
    }
    let config = AdvisoryConfig {
        db_path: database.to_path_buf(),
        lockfiles: vec![lockfile],
        max_advisories: 1,
    };
    let sensor = AdvisorySensor::new(SensorId::from_str("advisory-fifo"), config.clone());
    let (send, receive) = mpsc::channel();
    let worker = thread::Builder::new()
        .spawn(move || {
            let now = Timestamp::UNIX_EPOCH;
            let result = (config.database_freshness(now), sensor.poll(now));
            let sent = send.send(result);
            drop(fixture);
            sent
        })
        .map_err(ctx("start the advisory reader"))?;
    let (freshness, reading) = receive
        .recv_timeout(Duration::from_secs(5))
        .map_err(ctx("advisory readers did not finish"))?;
    worker
        .join()
        .map_err(|_| TestError::Unexpected("advisory reader panicked".to_owned()))?
        .map_err(ctx("send the advisory result"))?;
    assert_eq!(freshness, DatabaseFreshness::Degraded);
    let reading = reading.map_err(ctx("poll advisory sensor"))?;
    let lockfile_errors = reading
        .samples
        .iter()
        .find(|sample| sample.metric == LOCKFILE_ERRORS_METRIC)
        .ok_or_else(missing("lockfile failure sample"))?;
    assert!((lockfile_errors.value - 1.0).abs() < f64::EPSILON);
    Ok(())
}
