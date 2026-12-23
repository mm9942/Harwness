//! What is really applied to the target of a finding, and a plan for review.
//! Applied needs a current readback, or for files the report of the launch
//! that still runs in exactly this cgroup. No configuration, name or receipt
//! proves anything. Nothing here approves, starts or changes something.

use std::{
    num::NonZeroU64,
    path::{Path, PathBuf},
};

use harw_job_runtime::{
    EnforcementState, Executor, LinuxExecutor, StoredJob,
    coordinator::{
        ATTEMPTS_SIDECAR, AttemptRecord,
        attempt::{RunningLaunch, attempt_of_cgroup},
    },
};
use harw_job_store::RecordStore;
use harw_ops::dod_assignment::{
    DodIncidentObservation,
    containment::{
        CgroupIdentity, ContainmentBinding, ContainmentEvidence, ContainmentSample,
        ExecutionCoverage, FilesystemCoverage, FilesystemEnforcement, FilesystemLaunchReport,
        NetworkCoverage, NetworkObservation, ObservedTarget, RuleReadback, ScopedNetworkRules,
        classify, project_containment,
    },
};
use harw_protocol::dod::{
    LiveContainment, MAX_CONTAINMENT_AGE_SECS,
    containment_plan::{
        ContainmentPlan, PlanDimension, PlanFacts, ProtectedTarget, TargetClass, TargetImpact,
    },
    incident::{
        ContainmentDimension, DimensionState, FactRevisions, IncidentReceipt, IncidentRecord,
    },
};
use harw_types::{ContentDigest, ImpactSeverity, dod_audit::DefenseAction};
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::{
    Frame,
    assessment::{Evidence, current_sample},
    digest,
};

type Identity = <LinuxExecutor as Executor>::Identity;

const DIMENSIONS: [ContainmentDimension; 10] = [
    ContainmentDimension::FreezeRequested,
    ContainmentDimension::KernelFrozen,
    ContainmentDimension::WardenMarker,
    ContainmentDimension::NetworkIngress,
    ContainmentDimension::NetworkEgress,
    ContainmentDimension::Filesystem,
    ContainmentDimension::Ipc,
    ContainmentDimension::Devices,
    ContainmentDimension::InheritedHandles,
    ContainmentDimension::PriorSideEffects,
];

/// One look at the target. It names the target only by its digest.
pub(super) struct Reading {
    target: ContentDigest,
    class: TargetClass,
    protected: Vec<ProtectedTarget>,
    impact: TargetImpact,
    dimensions: Vec<PlanDimension>,
    observed_unix: i64,
}

impl Reading {
    pub fn current(&self, at: i64) -> bool {
        self.observed_unix <= at && self.observed_unix.abs_diff(at) <= MAX_CONTAINMENT_AGE_SECS
    }
}

/// Reads the target of `incident`, None while it is unknown. The target is
/// pinned before and after the job record, which names no boot or kernel id.
pub(super) fn read(
    home: &Path,
    frame: &Frame,
    incident: &DodIncidentObservation,
) -> Option<Reading> {
    let first = frame
        .source
        .observed_target(&incident.incident, OffsetDateTime::now_utc())?;
    if incident.target_digest != Some(first.digest) {
        return None;
    }
    let launch = running_launch(home, &first).map(|launch| (launch, OffsetDateTime::now_utc()));
    let at = OffsetDateTime::now_utc();
    let second = frame.source.observed_target(&incident.incident, at)?;
    if !first.same(&second) {
        return None;
    }
    let live = live(frame, incident, second.digest, at.unix_timestamp());
    project(incident, &second, launch.as_ref(), live.as_ref(), at)
}

/// Every store below `home` whose jobs get their own cgroup: the command port,
/// and the verify runner of the workers (`verify_sandbox`).
fn job_stores(home: &Path) -> [PathBuf; 2] {
    [
        harw_runtime::job_wiring::command_jobs_dir(home),
        home.join("jobs").join("verify").join("records"),
    ]
}

/// The record of `attempt` below `root`. Opens an existing store only.
fn attempt_record(root: &Path, attempt: &str) -> Option<AttemptRecord<Identity>> {
    let bytes = RecordStore::<StoredJob>::open_existing_ambient(root)
        .ok()??
        .read_sidecar(ATTEMPTS_SIDECAR, attempt)
        .ok()??;
    AttemptRecord::from_bytes(attempt, &bytes).ok()
}

/// The report of the attempt which runs in this cgroup now. An absent or
/// damaged store hides no launch proven by the other one; two proven launches
/// are ambiguous. Any failure leaves the limits on files unknown.
fn running_launch(home: &Path, target: &ObservedTarget) -> Option<RunningLaunch> {
    let cgroup = format!("/{}", target.path.as_str());
    let attempt = attempt_of_cgroup(&cgroup)?;
    let mut running = job_stores(home)
        .into_iter()
        .filter_map(|root| attempt_record(&root, attempt)?.running_launch(&cgroup));
    let launch = running.next()?;
    running.next().is_none().then_some(launch)
}

fn live(
    frame: &Frame,
    incident: &DodIncidentObservation,
    target: ContentDigest,
    at: i64,
) -> Option<LiveContainment> {
    let cursor = &incident.incident.cursor;
    let record = incident.incident.record_digest.to_string();
    let mut rows = frame.snapshot.findings.iter().filter(|row| {
        row.instance.as_deref() == Some(cursor.instance.as_str())
            && row.sequence == Some(cursor.seq)
            && row.record_digest.as_deref() == Some(record.as_str())
    });
    let row = rows.next()?;
    if rows.next().is_some() {
        return None;
    }
    current_sample(row.containment.as_ref()?, at)
        .filter(|sample| sample.target_digest == target.to_string())
}

fn project(
    incident: &DodIncidentObservation,
    target: &ObservedTarget,
    launch: Option<&(RunningLaunch, OffsetDateTime)>,
    live: Option<&LiveContainment>,
    at: OffsetDateTime,
) -> Option<Reading> {
    let started = launch.and_then(|(launch, _)| {
        OffsetDateTime::from_unix_timestamp_nanos(launch.started_at.as_nanosecond()).ok()
    });
    let binding = ContainmentBinding {
        source: &incident.source,
        incident: &incident.incident,
        boot_id: &target.boot_id,
        target: CgroupIdentity {
            path: &target.path,
            kernel_id: target.kernel_id,
            // A job starts before its finding. The launch is then the first
            // trusted sighting of this cgroup.
            first_seen: started.map_or(target.first_seen, |time| time.min(target.first_seen)),
        },
    };
    // Whole seconds can lie before the finding. That costs only this sample.
    let time = |unix: i64| {
        OffsetDateTime::from_unix_timestamp(unix)
            .ok()
            .filter(|time| *time >= incident.observed_at)
    };
    let evidence = ContainmentEvidence {
        live_target: Some(ContainmentSample {
            binding,
            observed_at: at,
            observation: (),
        }),
        execution: live.and_then(|live| {
            Some(ContainmentSample {
                binding,
                observed_at: time(live.observed_unix)?,
                observation: ExecutionCoverage {
                    freeze_requested: live.freeze_requested,
                    kernel_frozen: live.kernel_frozen,
                },
            })
        }),
        network: live.and_then(|live| {
            Some(ContainmentSample {
                binding,
                observed_at: time(live.network_observed_unix?)?,
                observation: NetworkObservation::RuleReadback(ScopedNetworkRules {
                    generation: live.network_generation?,
                    ingress: readback(live.network_ingress),
                    egress: readback(live.network_egress),
                }),
            })
        }),
        launch_filesystem: launch.and_then(|(launch, seen)| {
            Some(ContainmentSample {
                binding,
                observed_at: *seen,
                observation: FilesystemLaunchReport {
                    job: &launch.job,
                    attempt: NonZeroU64::new(launch.epoch)?,
                    report_digest: digest(&launch.sandbox).ok()?,
                    reported_at: started?,
                    filesystem: match launch.sandbox.filesystem {
                        EnforcementState::Enforced => FilesystemEnforcement::Enforced,
                        EnforcementState::Partial => FilesystemEnforcement::Partial,
                        EnforcementState::NotEnforced | EnforcementState::Unsupported => {
                            FilesystemEnforcement::NotEnforced
                        }
                    },
                },
            })
        }),
        // Receipts come from the incident record.
        audit: None,
    };
    let observed_unix = at.unix_timestamp();
    let window = i64::try_from(MAX_CONTAINMENT_AGE_SECS).ok()?;
    let since = OffsetDateTime::from_unix_timestamp(observed_unix.checked_sub(window)?).ok()?;
    let coverage = project_containment(incident, binding, since, at, evidence).ok()?;

    let execution = coverage.execution_observed_at;
    let marker = live
        .filter(|_| execution.is_some())
        .and_then(|live| live.warden_marker_present);
    let (ingress, egress) = match coverage.network {
        NetworkCoverage::Unknown | NetworkCoverage::NotRequested => {
            (DimensionState::Unknown, DimensionState::Unknown)
        }
        NetworkCoverage::NoVerifiedRules(rules)
        | NetworkCoverage::PartialRules(rules)
        | NetworkCoverage::VerifiedRules(rules) => {
            (direction(rules.ingress), direction(rules.egress))
        }
    };
    let (filesystem, partial) = match &coverage.filesystem {
        FilesystemCoverage::Unknown => (DimensionState::Unknown, false),
        FilesystemCoverage::LaunchReported(report) => match report.filesystem {
            FilesystemEnforcement::Enforced => (DimensionState::Applied, false),
            FilesystemEnforcement::Partial => (DimensionState::NotApplied, true),
            FilesystemEnforcement::NotEnforced => (DimensionState::NotApplied, false),
        },
    };
    let dimensions = DIMENSIONS
        .into_iter()
        .map(|dimension| {
            use ContainmentDimension as Dimension;
            let (state, seen) = match dimension {
                Dimension::FreezeRequested => {
                    (coverage.execution.freeze_requested.into(), execution)
                }
                Dimension::KernelFrozen => (coverage.execution.kernel_frozen.into(), execution),
                Dimension::WardenMarker => (marker.into(), execution),
                Dimension::NetworkIngress => (ingress, coverage.network_observed_at),
                Dimension::NetworkEgress => (egress, coverage.network_observed_at),
                Dimension::Filesystem => (filesystem, coverage.filesystem_observed_at),
                // No source reports these.
                Dimension::Ipc
                | Dimension::Devices
                | Dimension::InheritedHandles
                | Dimension::PriorSideEffects => (DimensionState::Unknown, None),
            };
            PlanDimension {
                dimension,
                state,
                partial: partial && dimension == Dimension::Filesystem,
                desired: false,
                observed_unix: seen
                    .filter(|_| state != DimensionState::Unknown)
                    .map(OffsetDateTime::unix_timestamp),
            }
        })
        .collect();
    let (class, protected) = classify(&target.path);
    Some(Reading {
        target: target.digest,
        class,
        protected,
        impact: target.impact,
        dimensions,
        observed_unix,
    })
}

fn readback(blocked: Option<bool>) -> RuleReadback {
    match blocked {
        Some(true) => RuleReadback::Exact,
        Some(false) => RuleReadback::Absent,
        None => RuleReadback::Unavailable,
    }
}

fn direction(rule: RuleReadback) -> DimensionState {
    match rule {
        RuleReadback::Exact => DimensionState::Applied,
        RuleReadback::Absent => DimensionState::NotApplied,
        RuleReadback::Unavailable => DimensionState::Unknown,
    }
}

fn dimensions(reading: Option<&Reading>) -> Vec<PlanDimension> {
    reading.map_or_else(
        || {
            DIMENSIONS
                .into_iter()
                .map(|dimension| PlanDimension {
                    dimension,
                    state: DimensionState::Unknown,
                    partial: false,
                    desired: false,
                    observed_unix: None,
                })
                .collect()
        },
        |reading| reading.dimensions.clone(),
    )
}

/// Limits without any observation, by the names of earlier versions.
pub(super) fn unknown_controls(reading: Option<&Reading>) -> Vec<&'static str> {
    let known = reading.is_some_and(|reading| {
        reading.dimensions.iter().any(|row| {
            row.dimension == ContainmentDimension::Filesystem
                && row.state != DimensionState::Unknown
        })
    });
    [
        "filesystem",
        "ipc",
        "devices",
        "inherited_handles",
        "prior_side_effects",
    ]
    .into_iter()
    .filter(|name| !known || *name != "filesystem")
    .collect()
}

/// An unknown count is shown as null.
fn size(impact: TargetImpact) -> Value {
    json!({"tasks":impact.tasks, "child_groups":impact.child_groups})
}

/// Applied, partly applied, not applied and unknown limits in separate lists.
pub(super) fn shown(reading: Option<&Reading>) -> Value {
    let rows = dimensions(reading);
    let list = |state: DimensionState, partial: bool| -> Vec<ContainmentDimension> {
        rows.iter()
            .filter(|row| row.state == state && row.partial == partial)
            .map(|row| row.dimension)
            .collect()
    };
    json!({
        "state":if reading.is_some() { "observed" } else { "unknown" },
        "observed_unix":reading.map(|reading| reading.observed_unix),
        "target_class":reading.map(|reading| reading.class),
        "protected_targets":reading.map(|reading| &reading.protected),
        "impact":size(reading.map(|reading| reading.impact).unwrap_or_default()),
        "applied":list(DimensionState::Applied, false),
        "partly_applied":list(DimensionState::NotApplied, true),
        "not_applied":list(DimensionState::NotApplied, false),
        "unknown":list(DimensionState::Unknown, false),
        "dimensions":rows,
    })
}

/// Prepares a plan for a severe finding on the facts of `record`.
pub(super) fn plan(
    reading: Option<&Reading>,
    evidence: &Evidence,
    record: &IncidentRecord,
    created_unix: i64,
    deadline_unix: i64,
) -> Option<ContainmentPlan> {
    if evidence.severity < ImpactSeverity::High {
        return None;
    }
    let reading = reading.filter(|reading| evidence.target == Some(reading.target));
    ContainmentPlan::prepare(PlanFacts {
        target: evidence.target,
        class: reading.map(|reading| reading.class),
        protected: reading
            .map(|reading| reading.protected.clone())
            .unwrap_or_default(),
        impact: reading.map(|reading| reading.impact).unwrap_or_default(),
        dimensions: dimensions(reading),
        bound: record.facts,
        evidence_complete: evidence.uncertainty().is_empty(),
        unresolved_receipt: evidence.unresolved()
            || record.receipts.iter().any(IncidentReceipt::unresolved),
        created_unix,
        deadline_unix,
    })
}

/// Who carries out a step, outside of Harw.
fn human_path(action: DefenseAction) -> &'static str {
    match action {
        DefenseAction::Freeze => {
            "Die eingetragene genehmigende Person prüft Ziel und Auswirkungen und bestätigt allein im eigenen Terminal mit harw-dod-approve. Harw sendet nichts."
        }
        DefenseAction::IsolateNetwork => {
            "Die eingetragene genehmigende Person prüft Ziel und Auswirkungen und bestätigt allein im eigenen Terminal mit harw-dod-approve. Der Systembetreiber muss die Netzwerktrennung außerdem erlaubt haben. Harw sendet nichts."
        }
        DefenseAction::Thaw | DefenseAction::LiftIsolation | DefenseAction::KillProcessTree => {
            "Darüber entscheidet nur der Operator außerhalb von Harw."
        }
    }
}

pub(super) fn view(plan: &ContainmentPlan, facts: FactRevisions, at: i64) -> Value {
    let mut view = json!(plan);
    // Explicit, so that an unknown value is not read as an empty one.
    view["target"] = json!(plan.target);
    view["class"] = json!(plan.class);
    view["protected"] = json!(plan.class.map(|_| &plan.protected));
    view["impact"] = size(plan.impact);
    if let Some(steps) = view["steps"].as_array_mut() {
        for (row, step) in steps.iter_mut().zip(&plan.steps) {
            row["human_path"] = json!(human_path(step.action));
        }
    }
    view["stale"] = json!(plan.stale(facts, at));
    view["executed_by_assistant"] = json!(false);
    view["warden_policy_checked"] = json!(false);
    view
}

/// Effect and verification of the one measure which the plan offers.
pub(super) fn review(plan: Option<&ContainmentPlan>) -> (&'static str, &'static str) {
    match plan.and_then(ContainmentPlan::offered) {
        Some(DefenseAction::Freeze) => (
            "Hält alle Prozesse dieses Ziels zeitlich begrenzt an. Die Zahl der betroffenen Prozesse steht im Plan.",
            "Originalbeleg und den angehaltenen Zustand im Kernel am unveränderten Ziel getrennt prüfen.",
        ),
        Some(DefenseAction::IsolateNetwork) => (
            "Trennt dieses Ziel in beide Richtungen vom Netzwerk. Bestehende Verbindungen gehen verloren.",
            "Originalbeleg und beide Netzwerkrichtungen am unveränderten Ziel getrennt prüfen.",
        ),
        Some(
            DefenseAction::Thaw | DefenseAction::LiftIsolation | DefenseAction::KillProcessTree,
        )
        | None => (
            "Für dieses Ziel wird derzeit keine Maßnahme angeboten. Der Plan nennt den Grund und die Auswirkungen auf andere.",
            "Ziel, Schutzstatus und offene Belege mit dem Operator prüfen.",
        ),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use harw_dod_client::FindingsCursor;
    use harw_job_runtime::SandboxReport;
    use harw_ops::dod_assignment::{DodAssignmentSource, DodIncidentRef};
    use harw_protocol::dod::containment_plan::{PlanStepState, StepBlock};
    use harw_types::{CgroupId, FindingId, HostId, NodeId, WorkId};
    use time::Duration;

    use super::super::assessment::tests::evidence;
    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    const BOOT: &str = "0b4dac99-8300-42da-bb65-c44740a638d4";
    const FINDING: &str = "919e0f2a-e61c-4330-b937-2ff06d707dce";

    /// The target of `evidence()` with only these limits known.
    pub(in crate::personal_uia_defense) fn reading(
        class: TargetClass,
        known: &[(ContainmentDimension, Option<bool>)],
    ) -> Reading {
        let mut dimensions = dimensions(None);
        for (dimension, seen) in known {
            for row in &mut dimensions {
                if row.dimension == *dimension {
                    row.state = (*seen).into();
                }
            }
        }
        Reading {
            target: ContentDigest::of(b"target"),
            class,
            protected: Vec::new(),
            impact: TargetImpact::default(),
            dimensions,
            observed_unix: 60,
        }
    }

    pub(in crate::personal_uia_defense) fn record() -> TestResult<IncidentRecord> {
        let key = |name: &str| ContentDigest::of(name.as_bytes());
        Ok(serde_json::from_value(json!({
            "version":1, "id":key("incident"), "owner":key("owner"), "node":"node", "epoch":BOOT,
            "grouping":{"state":"unknown"}, "revision":1,
            "facts":{"finding":1, "record":1, "target":1},
            "opened_unix":50, "updated_unix":50,
            "occurrences":[{
                "finding_id":FINDING, "position":{"instance":BOOT, "sequence":7},
                "record_digest":key("record"), "rule":"exec", "severity":"high",
                "observed_unix":50, "target":key("target"),
            }],
        }))?)
    }

    struct Fixture {
        incident: DodIncidentObservation,
        target: ObservedTarget,
        at: OffsetDateTime,
    }

    /// A finding half a second after a whole second, read five seconds later.
    fn fixture() -> TestResult<Fixture> {
        let observed_at = OffsetDateTime::from_unix_timestamp(1_000)? + Duration::milliseconds(500);
        let digest = ContentDigest::of(b"target");
        Ok(Fixture {
            incident: DodIncidentObservation {
                source: DodAssignmentSource {
                    node: NodeId::try_from_str("node")?,
                    key_fingerprint: [1; 32],
                    epoch: NonZeroU64::MIN,
                    export_host: HostId::try_from_str("host")?,
                },
                incident: DodIncidentRef {
                    finding: FindingId::try_from_str(FINDING)?,
                    cursor: FindingsCursor {
                        instance: BOOT.into(),
                        seq: 7,
                    },
                    record_digest: ContentDigest::of(b"record"),
                },
                observed_at,
                severity: ImpactSeverity::High,
                rule: "exec".into(),
                summary: String::new(),
                sensor: None,
                basis: None,
                target_digest: Some(digest),
                process_digest: None,
            },
            target: ObservedTarget {
                path: CgroupId::try_from_str("harw.slice/harw-job-job-1-e3")?,
                kernel_id: NonZeroU64::MIN,
                boot_id: BOOT.into(),
                first_seen: observed_at,
                digest,
                impact: TargetImpact {
                    tasks: Some(3),
                    child_groups: None,
                },
            },
            at: OffsetDateTime::from_unix_timestamp(1_005)?,
        })
    }

    fn sample(target: ContentDigest, observed_unix: i64, network_unix: i64) -> LiveContainment {
        LiveContainment {
            target_digest: target.to_string(),
            observed_unix,
            freeze_requested: Some(true),
            kernel_frozen: Some(false),
            warden_marker_present: Some(true),
            warden_hold_checked_unix: None,
            warden_thaw_at_unix: None,
            network_observed_unix: Some(network_unix),
            network_generation: Some(1),
            network_ingress: Some(true),
            network_egress: None,
        }
    }

    fn states(reading: &Reading) -> Vec<DimensionState> {
        reading.dimensions.iter().map(|row| row.state).collect()
    }

    #[test]
    fn a_launch_before_the_finding_reports_the_limits_on_files() -> TestResult {
        use DimensionState::{Applied, NotApplied, Unknown};
        let fixture = fixture()?;
        let project = |filesystem| -> TestResult<Reading> {
            let launch = RunningLaunch {
                job: WorkId::from_str("job-1"),
                epoch: 3,
                started_at: jiff::Timestamp::from_second(900)?,
                sandbox: SandboxReport {
                    filesystem,
                    ..SandboxReport::uniform(EnforcementState::Enforced)
                },
            };
            project(
                &fixture.incident,
                &fixture.target,
                Some(&(launch, fixture.at)),
                None,
                fixture.at,
            )
            .ok_or_else(|| "reading".into())
        };
        for (reported, state, partial) in [
            (EnforcementState::Enforced, Applied, false),
            (EnforcementState::Partial, NotApplied, true),
            (EnforcementState::NotEnforced, NotApplied, false),
            (EnforcementState::Unsupported, NotApplied, false),
        ] {
            let reading = project(reported)?;
            assert_eq!(reading.class, TargetClass::JobCgroup);
            assert_eq!(reading.impact.tasks, Some(3));
            for row in &reading.dimensions {
                if row.dimension == ContainmentDimension::Filesystem {
                    assert_eq!((row.state, row.partial), (state, partial));
                    assert_eq!(row.observed_unix, Some(1_005));
                } else {
                    // The report covers files only, not the other limits.
                    assert_eq!(row.state, Unknown);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn records_are_found_in_every_store_and_a_claim_proves_no_launch() -> TestResult {
        const ATTEMPT: &str = "job-1-e3";
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let job = WorkId::from_str("job-1");
        let record = AttemptRecord::<Identity>::claimed(
            job.clone(),
            harw_job_runtime::coordinator::attempt_id_for(&job, 3)?,
            harw_job_runtime::RunnerId::new("runner-a")?,
            3,
            jiff::Timestamp::UNIX_EPOCH,
        )?;
        let roots = job_stores(home);
        assert_eq!(roots[0], harw_runtime::job_wiring::command_jobs_dir(home));
        for root in &roots {
            // Reading creates no store.
            assert_eq!(attempt_record(root, ATTEMPT), None);
            assert!(!root.exists());
            RecordStore::<StoredJob>::create_ambient(root)?.write_sidecar(
                ATTEMPTS_SIDECAR,
                ATTEMPT,
                &record.to_bytes()?,
            )?;
            assert_eq!(attempt_record(root, ATTEMPT).as_ref(), Some(&record));
        }
        assert_eq!(running_launch(home, &fixture()?.target), None);

        RecordStore::<StoredJob>::create_ambient(&roots[0])?.write_sidecar(
            ATTEMPTS_SIDECAR,
            ATTEMPT,
            b"{",
        )?;
        assert_eq!(attempt_record(&roots[0], ATTEMPT), None);
        assert_eq!(attempt_record(&roots[1], ATTEMPT), Some(record));
        Ok(())
    }

    #[test]
    fn a_sample_from_before_the_finding_costs_only_itself() -> TestResult {
        use DimensionState::{Applied, NotApplied, Unknown};
        let Fixture {
            incident,
            target,
            at,
        } = fixture()?;
        let read = |live: &LiveContainment| project(&incident, &target, None, Some(live), at);
        let both = read(&sample(target.digest, 1_002, 1_003)).ok_or("both")?;
        assert_eq!(
            states(&both)[..6],
            [Applied, NotApplied, Applied, Applied, Unknown, Unknown]
        );
        let network = read(&sample(target.digest, 1_000, 1_003)).ok_or("network")?;
        assert_eq!(
            states(&network)[..6],
            [Unknown, Unknown, Unknown, Applied, Unknown, Unknown]
        );
        let execution = read(&sample(target.digest, 1_002, 1_000)).ok_or("execution")?;
        assert_eq!(
            states(&execution)[..6],
            [Applied, NotApplied, Applied, Unknown, Unknown, Unknown]
        );
        Ok(())
    }

    #[test]
    fn limits_are_listed_by_what_was_really_seen() {
        let none = shown(None);
        assert_eq!(none["state"], "unknown");
        assert!(none["target_class"].is_null() && none["protected_targets"].is_null());
        assert_eq!(none["unknown"], json!(DIMENSIONS));
        for list in ["applied", "partly_applied", "not_applied"] {
            assert_eq!(none[list], json!([]), "{list}");
        }
        assert!(unknown_controls(None).contains(&"filesystem"));

        let files = ContainmentDimension::Filesystem;
        let mut known = reading(TargetClass::JobCgroup, &[(files, Some(false))]);
        assert!(!unknown_controls(Some(&known)).contains(&"filesystem"));
        assert_eq!(unknown_controls(Some(&known)).len(), 4);
        assert_eq!(shown(Some(&known))["not_applied"], json!([files]));
        for row in &mut known.dimensions {
            row.partial = row.dimension == files;
        }
        let partial = shown(Some(&known));
        assert_eq!(partial["partly_applied"], json!([files]));
        assert_eq!(partial["applied"], json!([]));
        assert_eq!(partial["not_applied"], json!([]));

        let open = reading(TargetClass::JobCgroup, &[]);
        assert!(unknown_controls(Some(&open)).contains(&"filesystem"));
    }

    #[test]
    fn an_old_reading_is_not_used() {
        let reading = reading(TargetClass::JobCgroup, &[]);
        assert!(reading.current(60) && reading.current(90));
        assert!(!reading.current(91) && !reading.current(59));
    }

    #[test]
    fn a_plan_needs_a_severe_finding_and_a_known_target() -> TestResult {
        let running = reading(
            TargetClass::ServiceGroup,
            &[(ContainmentDimension::KernelFrozen, Some(false))],
        );
        let (mut evidence, record) = (evidence(), record()?);
        let ready = plan(Some(&running), &evidence, &record, 100, 200).ok_or("plan")?;
        assert_eq!(ready.offered(), Some(DefenseAction::Freeze));
        assert_ne!(review(Some(&ready)), review(None));

        let blind = plan(None, &evidence, &record, 100, 200).ok_or("plan")?;
        assert_eq!(blind.offered(), None);
        assert_eq!(
            blind.steps[0].status,
            PlanStepState::Blocked {
                reason: StepBlock::TargetUnknown
            }
        );
        let foreign = Reading {
            target: ContentDigest::of(b"other"),
            ..running
        };
        let other = plan(Some(&foreign), &evidence, &record, 100, 200).ok_or("plan")?;
        assert_eq!(other, blind);

        evidence.severity = ImpactSeverity::Medium;
        assert!(plan(Some(&foreign), &evidence, &record, 100, 200).is_none());
        Ok(())
    }

    #[test]
    fn a_shown_plan_claims_no_execution_and_ends_with_its_time() -> TestResult {
        let running = reading(
            TargetClass::JobCgroup,
            &[(ContainmentDimension::KernelFrozen, Some(false))],
        );
        let record = record()?;
        let plan = plan(Some(&running), &evidence(), &record, 100, 200).ok_or("plan")?;
        let current = view(&plan, record.facts, 150);
        assert_eq!(current["stale"], false);
        assert_eq!(current["executed_by_assistant"], false);
        assert_eq!(current["warden_policy_checked"], false);
        assert!(current["impact"]["tasks"].is_null());
        assert_eq!(current["protected"], json!([]));
        for step in current["steps"].as_array().ok_or("steps")? {
            assert!(
                step["human_path"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
            );
        }
        assert_eq!(view(&plan, record.facts, 200)["stale"], true);
        Ok(())
    }
}
