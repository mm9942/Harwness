use harw_dod_client::FindingsCursor;
use harw_types::dod_audit::{DefenseAction, DefenseOutcome};
use harw_types::{FindingId, HostId, ImpactSeverity, NodeId};
use time::Duration;

use super::*;
use crate::test_support::{TestResult, ctx};

struct Fixture {
    incident: DodIncidentObservation,
    path: CgroupId,
    now: OffsetDateTime,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let now = OffsetDateTime::UNIX_EPOCH + Duration::seconds(60);
        Ok(Self {
            incident: DodIncidentObservation {
                source: DodAssignmentSource {
                    node: NodeId::try_from_str("node-a").map_err(ctx("node"))?,
                    key_fingerprint: [1; 32],
                    epoch: NonZeroU64::MIN,
                    export_host: HostId::try_from_str("sentinel-a").map_err(ctx("host"))?,
                },
                incident: DodIncidentRef {
                    finding: FindingId::try_from_str("919e0f2a-e61c-4330-b937-2ff06d707dce")
                        .map_err(ctx("finding"))?,
                    cursor: FindingsCursor {
                        instance: "0b4dac99-8300-42da-bb65-c44740a638d4".to_owned(),
                        seq: 7,
                    },
                    record_digest: ContentDigest::of(b"synthetic record"),
                },
                severity: ImpactSeverity::High,
                observed_at: now - Duration::seconds(20),
                rule: "synthetic-finding".to_owned(),
                summary: "synthetic finding".to_owned(),
                sensor: None,
                basis: None,
                target_digest: None,
                process_digest: None,
            },
            path: CgroupId::try_from_str("harw.slice/job-1").map_err(ctx("cgroup"))?,
            now,
        })
    }

    fn binding(&self) -> ContainmentBinding<'_> {
        ContainmentBinding {
            source: &self.incident.source,
            incident: &self.incident.incident,
            boot_id: "919e0f2a-e61c-4330-b937-2ff06d707dce",
            target: CgroupIdentity {
                path: &self.path,
                kernel_id: NonZeroU64::MIN,
                first_seen: self.now - Duration::seconds(30),
            },
        }
    }

    fn sample<T>(&self, observation: T) -> ContainmentSample<'_, T> {
        ContainmentSample {
            binding: self.binding(),
            observed_at: self.now,
            observation,
        }
    }

    fn project<'a>(
        &'a self,
        evidence: ContainmentEvidence<'a>,
    ) -> Result<ContainmentCoverage<'a>, CoverageError> {
        project_containment(
            &self.incident,
            self.binding(),
            self.now - Duration::seconds(10),
            self.now,
            evidence,
        )
    }
}

#[test]
fn current_dimensions_and_launch_reports_keep_independent_meanings() -> TestResult {
    let fixture = Fixture::new()?;
    let ingress = ScopedNetworkRules {
        generation: 1,
        ingress: RuleReadback::Exact,
        egress: RuleReadback::Unavailable,
    };
    let job = WorkId::try_from_str("synthetic-job").map_err(ctx("job"))?;
    let execution_at = fixture.now - Duration::seconds(1);
    let network_at = fixture.now - Duration::seconds(2);
    let filesystem_at = fixture.now - Duration::seconds(3);
    let report_at = fixture.now - Duration::seconds(29);
    let audit_at = fixture.now - Duration::seconds(4);
    let pending = DefenseAuditRow {
        record_digest: fixture.incident.incident.record_digest,
        issued_unix: 45,
        action: DefenseAction::Freeze,
        outcome: DefenseOutcome::Unresolved,
    };
    let projection = fixture
        .project(ContainmentEvidence {
            live_target: Some(fixture.sample(())),
            execution: Some(ContainmentSample {
                observed_at: execution_at,
                ..fixture.sample(ExecutionCoverage {
                    freeze_requested: Some(true),
                    kernel_frozen: Some(false),
                })
            }),
            network: Some(ContainmentSample {
                observed_at: network_at,
                ..fixture.sample(NetworkObservation::RuleReadback(ingress))
            }),
            launch_filesystem: Some(ContainmentSample {
                observed_at: filesystem_at,
                ..fixture.sample(FilesystemLaunchReport {
                    job: &job,
                    attempt: NonZeroU64::MIN,
                    report_digest: ContentDigest::of(b"synthetic launcher report"),
                    reported_at: report_at,
                    filesystem: FilesystemEnforcement::Partial,
                })
            }),
            audit: Some(ContainmentSample {
                observed_at: audit_at,
                ..fixture.sample(pending)
            }),
        })
        .map_err(ctx("project verified evidence"))?;
    assert_eq!(projection.as_of, fixture.now);
    assert_eq!(projection.target_verified_at, Some(fixture.now));
    assert_eq!(projection.execution_observed_at, Some(execution_at));
    assert_eq!(projection.execution.freeze_requested, Some(true));
    assert_eq!(projection.execution.kernel_frozen, Some(false));
    assert_eq!(projection.audit_observed_at, Some(audit_at));
    assert_eq!(projection.historical_audit, Some(pending));
    assert_eq!(projection.network_observed_at, Some(network_at));
    assert_eq!(projection.network, NetworkCoverage::PartialRules(ingress));
    assert_eq!(projection.filesystem_observed_at, Some(filesystem_at));
    assert!(matches!(
        projection.filesystem,
        FilesystemCoverage::LaunchReported(FilesystemLaunchReport {
            filesystem: FilesystemEnforcement::Partial,
            reported_at,
            ..
        }) if reported_at == report_at
    ));
    assert_eq!(projection.ipc, UnobservedCoverage::Unknown);
    assert_eq!(projection.devices, UnobservedCoverage::Unknown);
    assert_eq!(projection.inherited_handles, UnobservedCoverage::Unknown);
    assert!(matches!(
        fixture.project(ContainmentEvidence {
            live_target: Some(fixture.sample(())),
            launch_filesystem: Some(fixture.sample(FilesystemLaunchReport {
                job: &job,
                attempt: NonZeroU64::MIN,
                report_digest: ContentDigest::of(b"synthetic launcher report"),
                reported_at: fixture.now + Duration::seconds(1),
                filesystem: FilesystemEnforcement::Enforced,
            })),
            ..ContainmentEvidence::default()
        }),
        Err(CoverageError::ContradictoryEvidence)
    ));
    Ok(())
}

#[test]
fn network_readback_preserves_directional_gaps_alongside_verified_execution() -> TestResult {
    use NetworkCoverage::{NoVerifiedRules, PartialRules, VerifiedRules};
    use RuleReadback::{Absent, Exact, Unavailable};

    let fixture = Fixture::new()?;
    let network_at = fixture.now - Duration::seconds(2);
    let sample = |observation| ContainmentSample {
        observed_at: network_at,
        ..fixture.sample(observation)
    };
    let project = |network| {
        fixture.project(ContainmentEvidence {
            live_target: Some(fixture.sample(())),
            execution: Some(fixture.sample(ExecutionCoverage {
                freeze_requested: Some(true),
                kernel_frozen: Some(true),
            })),
            network,
            ..ContainmentEvidence::default()
        })
    };

    let missing = project(None).map_err(ctx("no network sample"))?;
    assert_eq!(missing.network, NetworkCoverage::Unknown);
    assert_eq!(missing.network_observed_at, None);
    let skipped = project(Some(sample(NetworkObservation::NotRequested)))
        .map_err(ctx("filtering not requested"))?;
    assert_eq!(skipped.network, NetworkCoverage::NotRequested);
    assert_eq!(skipped.network_observed_at, Some(network_at));

    let check = |ingress, egress, want: fn(ScopedNetworkRules) -> NetworkCoverage| -> TestResult {
        let rules = ScopedNetworkRules {
            generation: 7,
            ingress,
            egress,
        };
        let observed = project(Some(sample(NetworkObservation::RuleReadback(rules))))
            .map_err(ctx("project directional readback"))?;
        assert_eq!(observed.execution.kernel_frozen, Some(true));
        assert_eq!(observed.network_observed_at, Some(network_at));
        assert_eq!(observed.network, want(rules));
        Ok(())
    };
    check(Absent, Absent, NoVerifiedRules)?;
    check(Absent, Unavailable, NoVerifiedRules)?;
    check(Unavailable, Absent, NoVerifiedRules)?;
    check(Unavailable, Unavailable, NoVerifiedRules)?;
    check(Exact, Absent, PartialRules)?;
    check(Exact, Unavailable, PartialRules)?;
    check(Absent, Exact, PartialRules)?;
    check(Unavailable, Exact, PartialRules)?;
    check(Exact, Exact, VerifiedRules)?;

    let stale = ContainmentSample {
        observed_at: fixture.now - Duration::seconds(11),
        ..fixture.sample(NetworkObservation::RuleReadback(ScopedNetworkRules {
            generation: 7,
            ingress: Exact,
            egress: Exact,
        }))
    };
    assert!(matches!(
        project(Some(stale)),
        Err(CoverageError::StaleEvidence)
    ));
    Ok(())
}

#[test]
fn archived_freeze_outcome_does_not_assert_current_kernel_state() -> TestResult {
    let fixture = Fixture::new()?;
    let row = DefenseAuditRow {
        record_digest: fixture.incident.incident.record_digest,
        issued_unix: 45,
        action: DefenseAction::Freeze,
        outcome: DefenseOutcome::ObservedFrozen,
    };
    let projection = fixture
        .project(ContainmentEvidence {
            audit: Some(fixture.sample(row)),
            ..ContainmentEvidence::default()
        })
        .map_err(ctx("project historical outcome"))?;
    assert_eq!(projection.historical_audit, Some(row));
    assert_eq!(projection.target_verified_at, None);
    assert_eq!(projection.execution.freeze_requested, None);
    assert_eq!(projection.execution.kernel_frozen, None);
    assert_eq!(projection.network, NetworkCoverage::Unknown);
    assert!(matches!(projection.filesystem, FilesystemCoverage::Unknown));

    let contradictory = DefenseAuditRow {
        outcome: DefenseOutcome::ObservedThawed,
        ..row
    };
    assert!(matches!(
        fixture.project(ContainmentEvidence {
            audit: Some(fixture.sample(contradictory)),
            ..ContainmentEvidence::default()
        }),
        Err(CoverageError::ContradictoryEvidence)
    ));
    Ok(())
}

/// Reading an old thaw receipt again cannot establish that the current
/// freeze request cleared, even when the target was just confirmed.
#[test]
fn archived_thaw_cannot_override_a_new_request_or_refresh_old_readback() -> TestResult {
    let fixture = Fixture::new()?;
    let thaw = DefenseAuditRow {
        record_digest: fixture.incident.incident.record_digest,
        issued_unix: (fixture.now - Duration::seconds(15)).unix_timestamp(),
        action: DefenseAction::Thaw,
        outcome: DefenseOutcome::ObservedThawed,
    };
    let project = |execution| {
        fixture.project(ContainmentEvidence {
            live_target: Some(fixture.sample(())),
            execution: Some(execution),
            audit: Some(fixture.sample(thaw)),
            ..ContainmentEvidence::default()
        })
    };

    let requested_at = fixture.now - Duration::seconds(1);
    let current = project(ContainmentSample {
        observed_at: requested_at,
        ..fixture.sample(ExecutionCoverage {
            freeze_requested: Some(true),
            kernel_frozen: None,
        })
    })
    .map_err(ctx("project pending freeze with historical thaw"))?;
    assert_eq!(current.historical_audit, Some(thaw));
    assert_eq!(current.audit_observed_at, Some(fixture.now));
    assert_eq!(current.execution_observed_at, Some(requested_at));
    assert_eq!(current.execution.freeze_requested, Some(true));
    assert_eq!(current.execution.kernel_frozen, None);

    let stale = ContainmentSample {
        observed_at: fixture.now - Duration::seconds(11),
        ..fixture.sample(ExecutionCoverage {
            freeze_requested: Some(false),
            kernel_frozen: Some(false),
        })
    };
    assert!(matches!(project(stale), Err(CoverageError::StaleEvidence)));
    Ok(())
}

#[test]
fn checks_authoritative_binding_freshness_and_live_target_confirmation() -> TestResult {
    let fixture = Fixture::new()?;
    let changed_epoch = DodAssignmentSource {
        epoch: NonZeroU64::MIN.saturating_add(1),
        ..fixture.incident.source.clone()
    };
    let another_node = DodAssignmentSource {
        node: NodeId::try_from_str("node-b").map_err(ctx("other node"))?,
        ..fixture.incident.source.clone()
    };
    let reused_target = CgroupIdentity {
        kernel_id: NonZeroU64::MIN.saturating_add(1),
        ..fixture.binding().target
    };
    let different_incident = DodIncidentRef {
        record_digest: ContentDigest::of(b"other occurrence"),
        ..fixture.incident.incident.clone()
    };
    for (binding, observed_at, expected) in [
        (
            ContainmentBinding {
                source: &changed_epoch,
                ..fixture.binding()
            },
            fixture.now,
            CoverageError::BindingMismatch,
        ),
        (
            ContainmentBinding {
                source: &another_node,
                ..fixture.binding()
            },
            fixture.now,
            CoverageError::BindingMismatch,
        ),
        (
            ContainmentBinding {
                target: reused_target,
                ..fixture.binding()
            },
            fixture.now,
            CoverageError::BindingMismatch,
        ),
        (
            ContainmentBinding {
                incident: &different_incident,
                ..fixture.binding()
            },
            fixture.now,
            CoverageError::BindingMismatch,
        ),
        (
            ContainmentBinding {
                boot_id: "0b4dac99-8300-42da-bb65-c44740a638d4",
                ..fixture.binding()
            },
            fixture.now,
            CoverageError::BindingMismatch,
        ),
        (
            fixture.binding(),
            fixture.now - Duration::seconds(11),
            CoverageError::StaleEvidence,
        ),
        (
            fixture.binding(),
            fixture.now + Duration::seconds(1),
            CoverageError::FutureEvidence,
        ),
    ] {
        let result = fixture.project(ContainmentEvidence {
            live_target: Some(ContainmentSample {
                binding,
                observed_at,
                observation: (),
            }),
            ..ContainmentEvidence::default()
        });
        assert!(matches!(result, Err(error) if error == expected));
    }

    let verified = NetworkObservation::RuleReadback(ScopedNetworkRules {
        generation: 2,
        ingress: RuleReadback::Exact,
        egress: RuleReadback::Exact,
    });
    assert!(matches!(
        fixture.project(ContainmentEvidence {
            network: Some(fixture.sample(verified)),
            ..ContainmentEvidence::default()
        }),
        Err(CoverageError::UnconfirmedLiveTarget)
    ));
    let projection = fixture
        .project(ContainmentEvidence {
            live_target: Some(fixture.sample(())),
            network: Some(fixture.sample(verified)),
            execution: Some(fixture.sample(ExecutionCoverage {
                freeze_requested: None,
                kernel_frozen: Some(true),
            })),
            ..ContainmentEvidence::default()
        })
        .map_err(ctx("project verified live coverage"))?;
    assert!(matches!(
        projection.network,
        NetworkCoverage::VerifiedRules(_)
    ));
    assert_eq!(projection.execution.kernel_frozen, Some(true));
    assert_eq!(projection.execution.freeze_requested, None);
    Ok(())
}

#[test]
fn a_target_is_classified_by_its_place_in_the_tree() -> TestResult {
    use ProtectedTarget::{DefenseService, Init, SystemService, UserManager, UserSession};
    use TargetClass::{JobCgroup, ServiceGroup, SharedGroup, Unsupported};

    let manager = "user.slice/user-1000.slice/user@1000.service";
    let below = |rest: &str| format!("{manager}/{rest}");
    for (path, class, protected) in [
        ("harw.slice/harw-job-x-e1".to_owned(), JobCgroup, vec![]),
        ("harw.slice/harw-job-".to_owned(), SharedGroup, vec![]),
        (below("app.slice/harw-job-x-e1"), JobCgroup, vec![]),
        (below("app.slice/run-1.scope"), ServiceGroup, vec![]),
        (below("app.slice/run-1.scope/child"), ServiceGroup, vec![]),
        (
            "machine.slice/libpod-ab.scope".to_owned(),
            ServiceGroup,
            vec![],
        ),
        ("machine.slice".to_owned(), SharedGroup, vec![]),
        ("docker/ab12".to_owned(), Unsupported, vec![]),
        (".service".to_owned(), Unsupported, vec![]),
        ("a//b.service".to_owned(), Unsupported, vec![]),
        ("a/../b.service".to_owned(), Unsupported, vec![]),
        ("a\n/b.service".to_owned(), Unsupported, vec![]),
        ("init.scope".to_owned(), SharedGroup, vec![Init]),
        (
            "system.slice/x.service".to_owned(),
            ServiceGroup,
            vec![SystemService],
        ),
        (
            "system.slice/harw-probe-net.service".to_owned(),
            ServiceGroup,
            vec![SystemService, DefenseService],
        ),
        (
            "system.slice".to_owned(),
            SharedGroup,
            vec![SystemService, DefenseService],
        ),
        (
            "user.slice".to_owned(),
            SharedGroup,
            vec![UserSession, UserManager, DefenseService],
        ),
        (
            "user.slice/user-1000.slice/session-2.scope".to_owned(),
            SharedGroup,
            vec![UserSession],
        ),
        (
            manager.to_owned(),
            SharedGroup,
            vec![UserManager, UserSession, DefenseService],
        ),
        (
            below("app.slice"),
            SharedGroup,
            vec![UserManager, DefenseService],
        ),
        (
            below("app.slice/harw-dod-watch.service"),
            ServiceGroup,
            vec![DefenseService],
        ),
        (
            below("session.slice/pipewire.service"),
            ServiceGroup,
            vec![UserSession],
        ),
        (
            below("other.service/child"),
            ServiceGroup,
            vec![UserManager],
        ),
    ] {
        let id = CgroupId::try_from_str(path.as_str()).map_err(ctx("path"))?;
        assert_eq!(classify(&id), (class, protected), "{path}");
    }
    Ok(())
}

#[test]
fn only_the_size_of_a_target_may_change_between_two_reads() -> TestResult {
    let fixture = Fixture::new()?;
    let target = ObservedTarget {
        path: fixture.path.clone(),
        kernel_id: NonZeroU64::MIN,
        boot_id: "919e0f2a-e61c-4330-b937-2ff06d707dce".to_owned(),
        first_seen: fixture.now,
        digest: ContentDigest::of(b"target"),
        impact: TargetImpact::default(),
    };
    let mut grown = target.clone();
    grown.impact.tasks = Some(4);
    assert!(target.same(&grown));
    let mut reused = target.clone();
    reused.kernel_id = NonZeroU64::MAX;
    assert!(!target.same(&reused));
    let mut rebooted = target.clone();
    rebooted.boot_id = "0b4dac99-8300-42da-bb65-c44740a638d4".to_owned();
    assert!(!target.same(&rebooted));
    Ok(())
}
