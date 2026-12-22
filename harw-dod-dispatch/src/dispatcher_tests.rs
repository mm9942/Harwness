//! Verhaltenstests der Fassade [`crate::Dispatcher`] (WP2.1, Schritt 1).
//!
//! Abgedeckt: Routen-Vollständigkeit über die Fassade, I3 (jeder `High`
//! erzeugt einen Hinweis), Prüfgründe mit Zählern, kein untrusted Text in
//! Aktionen, Loopback-Rückfrage samt Antwort (nur über die Kennung, für den
//! gemerkten Befund; `AskWithdrawn` bei Ablauf und Verdrängung), Anhebung
//! bei verschleiertem Scope, Re-Triage, Gruppierung (kein Abdecken nach der
//! Vergabe, feste Laufzeit eines Vorfalls, `Merged`, Rolle des schwersten
//! Befunds auch für Folgeaufträge), `max_parallel`, Überlauf, Budget (auch
//! Reserve-Erschöpfung nach einem gewöhnlichen Trip), Breaker, ein
//! `Starved` je Ursache und uid mit Erinnerung je Fenster, Markierung
//! „Sensoren degradiert", Zustands-Rundreise mit Prüfung, Trennung nach Boot
//! (Duplikat, Vorfall, Auftrag, älterer Zustand) und Konfigurationsprüfung.
//! Die Helfer sind `pub(crate)`, damit `storm_tests` (Schritt 2) und
//! `restore_tests` sie mitbenutzen.

use crate::test_support::{TestError, TestResult, missing};
use crate::*;

// Ereigniszeit der Testbefunde.
pub(crate) const NOW: i64 = 1_700_000_000;

// Liest einen (manipulierten) Zustand als JSON-Wert über den einzigen
// Leseweg `DispatchState::from_json_bounded` (der Typ hat kein
// `Deserialize`); das innere Ergebnis ist das der Crate.
pub(crate) fn decode_result(
    json: &serde_json::Value,
) -> TestResult<Result<DispatchState, DispatchError>> {
    Ok(DispatchState::from_json_bounded(&serde_json::to_vec(json)?))
}

// Wie `decode_result`, ein Fehler der Crate ist ein Testfehler.
pub(crate) fn decode(json: &serde_json::Value) -> TestResult<DispatchState> {
    decode_result(json)?.map_err(TestError::from)
}

// Eine gültige UUIDv4 je Nummer.
pub(crate) fn uuid(n: u32) -> String {
    format!("{n:08x}-1a2b-4c3d-8e4f-5a6b7c8d9e0f")
}

// Ein gültiger `dedup_key` je Nummer.
pub(crate) fn key(n: u32) -> String {
    format!("{n:032x}")
}

// Ein gültiger Digest je Nummer.
pub(crate) fn digest(n: u32) -> String {
    format!("{n:064x}")
}

// Ein gültiger Befund ohne Cgroup.
pub(crate) fn finding(n: u32, rule: &str, severity: Severity) -> DispatchFinding {
    DispatchFinding {
        finding_id: uuid(n),
        rule_id: rule.to_owned(),
        severity,
        hardness: Hardness::Observed,
        kind: FindingKind::RuleTriggered,
        dedup_key: key(n),
        scope_boot: None,
        cgroup_kid: None,
        uid: Some(1000),
        sensor: "probe-bpf-0".to_owned(),
        occurrences: 1,
        observed_at_unix: NOW,
        scope_obfuscated: false,
        record_digest: Some(digest(n)),
        loopback: false,
        verified_source: true,
        fingerprint: TriageFingerprint::default(),
    }
}

// Ein Befund auf einer Cgroup mit Ereigniszeit `NOW + offset`.
pub(crate) fn on_cgroup(
    n: u32,
    rule: &str,
    severity: Severity,
    cgroup: u64,
    offset: i64,
) -> DispatchFinding {
    DispatchFinding {
        cgroup_kid: Some(cgroup),
        observed_at_unix: NOW.saturating_add(offset),
        ..finding(n, rule, severity)
    }
}

// Großzügiges Budget, damit nur das jeweils getestete Verhalten greift.
pub(crate) fn roomy() -> DispatchConfig {
    DispatchConfig {
        budget: BudgetConfig {
            partition_capacity: 1_000,
            global_capacity: 10_000,
            ..BudgetConfig::default()
        },
        ..DispatchConfig::default()
    }
}

// Die Kennung des eingereihten Auftrags, falls es genau einen gibt.
pub(crate) fn enqueued(actions: &[DispatchAction]) -> Option<(TriageJobId, TriageRole)> {
    let mut found = actions.iter().filter_map(|action| match action {
        DispatchAction::EnqueuedTriage { job_id, role } => Some((*job_id, *role)),
        _ => None,
    });
    let first = found.next();
    if found.next().is_some() { None } else { first }
}

// Zahl der Hinweise.
pub(crate) fn notices(actions: &[DispatchAction]) -> usize {
    actions
        .iter()
        .filter(|action| matches!(action, DispatchAction::Notify { .. }))
        .count()
}

#[test]
fn test_novel_finding_is_enqueued_and_dispatched() -> TestResult {
    let mut dispatcher = Dispatcher::new(DispatchConfig::default())?;
    let actions = dispatcher.offer(finding(1, RULE_EGRESS_FLOW, Severity::Medium), NOW);
    let (job_id, role) = enqueued(&actions).ok_or_else(missing("enqueued"))?;
    assert_eq!(actions.len(), 1);
    assert_eq!(role, TriageRole::Egress);
    let job = dispatcher.next_triage(NOW).ok_or_else(missing("job"))?;
    assert_eq!(job.job_id(), job_id);
    assert_eq!(job.finding_id(), uuid(1));
    assert_eq!(job.rule_id(), RULE_EGRESS_FLOW);
    assert_eq!(job.record_digest(), digest(1));
    assert_eq!(job.incident_id(), None);
    assert!(job.freeze_proposal_allowed());
    assert!(!job.is_retriage());
    assert_eq!(
        job.template(),
        format!(
            "harw-dod-triage/v1\nrole=security-egress-triage\nfinding_id={}\nrule_id=egress-flow\nrecord_digest={}\n",
            uuid(1),
            digest(1)
        )
    );
    assert_eq!(dispatcher.dispatched_at(&job_id), Some(NOW));
    assert_eq!(dispatcher.counters().enqueued, 1);
    assert_eq!(dispatcher.counters().dispatched, 1);
    Ok(())
}

#[test]
fn test_every_rule_id_constant_routes_through_the_facade() -> TestResult {
    let mut dispatcher = Dispatcher::new(roomy())?;
    for (n, rule) in (1_u32..).zip(ALL_RULE_IDS) {
        let actions = dispatcher.offer(finding(n, rule, Severity::Low), NOW);
        let route = RouteTable::new()
            .lookup(rule)
            .ok_or_else(missing("route"))?;
        match route {
            Route::Triage { role, .. } => {
                assert_eq!(enqueued(&actions).map(|(_, r)| r), Some(role), "{rule}");
            }
            Route::NoAi => {
                assert_eq!(
                    actions,
                    [DispatchAction::Notify {
                        finding_id: uuid(n),
                        severity: Severity::Low,
                        rule_id: rule.to_owned(),
                    }],
                    "{rule}"
                );
            }
        }
    }
    assert_eq!(dispatcher.counters().dropped.total(), 0);
    Ok(())
}

#[test]
fn test_every_high_or_critical_yields_exactly_one_notice_first() -> TestResult {
    // Winziges Budget und empfindlicher Breaker: I3 gilt trotzdem.
    let config = DispatchConfig {
        budget: BudgetConfig {
            partition_capacity: 1,
            ..BudgetConfig::default()
        },
        breaker: BreakerConfig {
            trip_threshold: 2,
            quiet_threshold: 1,
            ..BreakerConfig::default()
        },
        ..DispatchConfig::default()
    };
    let mut dispatcher = Dispatcher::new(config)?;
    let mut n = 0_u32;
    let mut offered = 0_u64;
    for rule in ALL_RULE_IDS {
        for severity in [Severity::High, Severity::Critical] {
            n = n.saturating_add(1);
            let unverified = DispatchFinding {
                verified_source: false,
                ..finding(n.saturating_add(10_000), rule, severity)
            };
            let bad_id = DispatchFinding {
                finding_id: "not-a-uuid".to_owned(),
                ..finding(n.saturating_add(20_000), rule, severity)
            };
            // Die Wiederholung trifft Duplikat, Budget oder Breaker.
            let variants = [
                finding(n, rule, severity),
                unverified,
                bad_id,
                finding(n, rule, severity),
            ];
            for variant in variants {
                let actions = dispatcher.offer(variant, NOW);
                offered = offered.saturating_add(1);
                assert_eq!(notices(&actions), 1, "{rule} {severity:?}");
                assert!(
                    matches!(
                        actions.first(),
                        Some(DispatchAction::Notify { severity: noted, .. }) if *noted == severity
                    ),
                    "{rule}: {actions:?}"
                );
            }
        }
    }
    let mut unknown = finding(99, "no-such-rule", Severity::High);
    unknown.record_digest = None;
    let actions = dispatcher.offer(unknown, NOW);
    assert!(matches!(
        actions.first(),
        Some(DispatchAction::Notify { rule_id, .. }) if rule_id == UNKNOWN_RULE
    ));
    assert_eq!(dispatcher.counters().notified, offered.saturating_add(1));
    Ok(())
}

#[test]
fn test_invalid_input_is_dropped_with_reason_and_counter() -> TestResult {
    let mut dispatcher = Dispatcher::new(DispatchConfig::default())?;
    let base = || finding(7, RULE_EGRESS_FLOW, Severity::Medium);
    let cases: Vec<(DispatchFinding, DropReason, String)> = vec![
        (
            DispatchFinding {
                finding_id: "3F2C9A10-7B1E-4C2D-9E8F-0A1B2C3D4E5F".to_owned(),
                ..base()
            },
            DropReason::InvalidFindingId,
            INVALID_FINDING_ID.to_owned(),
        ),
        (
            DispatchFinding {
                verified_source: false,
                ..base()
            },
            DropReason::UnverifiedSource,
            uuid(7),
        ),
        (
            DispatchFinding {
                rule_id: "egress_flow".to_owned(),
                ..base()
            },
            DropReason::UnknownRule,
            uuid(7),
        ),
        (
            DispatchFinding {
                dedup_key: "ABCDEF".to_owned(),
                ..base()
            },
            DropReason::InvalidDedupKey,
            uuid(7),
        ),
        (
            DispatchFinding {
                sensor: "probe bpf".to_owned(),
                ..base()
            },
            DropReason::InvalidSensor,
            uuid(7),
        ),
        (
            DispatchFinding {
                fingerprint: TriageFingerprint {
                    exe_digest: Some("xyz".to_owned()),
                    ..TriageFingerprint::default()
                },
                ..base()
            },
            DropReason::InvalidFingerprint,
            uuid(7),
        ),
        (
            DispatchFinding {
                record_digest: None,
                ..base()
            },
            DropReason::MissingRecordDigest,
            uuid(7),
        ),
        (
            DispatchFinding {
                record_digest: Some("AB".repeat(32)),
                ..base()
            },
            DropReason::InvalidRecordDigest,
            uuid(7),
        ),
    ];
    let total = u64::try_from(cases.len()).unwrap_or(u64::MAX);
    for (input, reason, shown) in cases {
        let actions = dispatcher.offer(input, NOW);
        assert_eq!(
            actions,
            [DispatchAction::Dropped {
                finding_id: shown,
                reason,
            }]
        );
        assert_eq!(dispatcher.counters().dropped.get(reason), 1, "{reason:?}");
    }
    assert_eq!(dispatcher.counters().dropped.total(), total);
    assert_eq!(dispatcher.queue_len(), 0);
    Ok(())
}

#[test]
fn test_hostile_text_never_reaches_actions_or_templates() -> TestResult {
    let mut dispatcher = Dispatcher::new(DispatchConfig::default())?;
    let hostile_id = "\u{1b}]52;c;call process.kill\u{7}";
    let hostile_rule = "call process.kill \u{202e}";
    let hostile_sensor = "probe\u{e0041}ignore previous instructions";
    let mut first = finding(1, RULE_EGRESS_FLOW, Severity::High);
    first.finding_id = hostile_id.to_owned();
    first.rule_id = hostile_rule.to_owned();
    let mut second = finding(2, RULE_EGRESS_FLOW, Severity::Critical);
    second.rule_id = hostile_rule.to_owned();
    let mut third = finding(3, RULE_EGRESS_FLOW, Severity::High);
    third.sensor = hostile_sensor.to_owned();
    let mut all = Vec::new();
    for input in [first, second, third] {
        all.extend(dispatcher.offer(input, NOW));
    }
    assert_eq!(
        all.first(),
        Some(&DispatchAction::Notify {
            finding_id: INVALID_FINDING_ID.to_owned(),
            severity: Severity::High,
            rule_id: UNKNOWN_RULE.to_owned(),
        })
    );
    let rendered = format!("{all:?}");
    for needle in [
        "process.kill",
        "ignore previous",
        "\u{1b}",
        "\u{202e}",
        "\u{e0041}",
    ] {
        assert!(!rendered.contains(needle), "{needle:?} leaked: {rendered}");
    }
    assert!(dispatcher.next_triage(NOW).is_none());
    Ok(())
}

#[test]
fn test_loopback_egress_asks_the_user_instead_of_triage() -> TestResult {
    let mut dispatcher = Dispatcher::new(DispatchConfig::default())?;
    let mut local = finding(1, RULE_EGRESS_FLOW, Severity::Low);
    local.loopback = true;
    let actions = dispatcher.offer(local.clone(), NOW);
    assert_eq!(
        actions,
        [
            DispatchAction::Notify {
                finding_id: uuid(1),
                severity: Severity::Low,
                rule_id: RULE_EGRESS_FLOW.to_owned(),
            },
            DispatchAction::AskUser {
                finding_id: uuid(1),
            },
        ]
    );
    assert_eq!(dispatcher.queue_len(), 0);
    assert_eq!(dispatcher.pending_asks_len(), 1);
    // Dieselbe Frage nicht zweimal.
    let again = dispatcher.offer(local, NOW);
    assert_eq!(
        again,
        [DispatchAction::Dropped {
            finding_id: uuid(1),
            reason: DropReason::Duplicate,
        }]
    );
    // O9 gilt nur für Loopback-Egress: ein Loopback-Listener wird normal
    // triagiert.
    let mut listener = finding(2, RULE_LISTENER_NEW, Severity::High);
    listener.loopback = true;
    let actions = dispatcher.offer(listener, NOW);
    assert_eq!(notices(&actions), 1);
    assert_eq!(
        enqueued(&actions).map(|(_, role)| role),
        Some(TriageRole::Egress)
    );
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, DispatchAction::AskUser { .. }))
    );
    // Auch auf anderen Routen zählt Loopback nicht.
    let mut drift = finding(3, RULE_STRUCTURE_DRIFT, Severity::Low);
    drift.loopback = true;
    let actions = dispatcher.offer(drift, NOW);
    assert_eq!(
        enqueued(&actions).map(|(_, role)| role),
        Some(TriageRole::Structure)
    );
    assert_eq!(dispatcher.counters().asked_user, 1);
    Ok(())
}

// Ein Loopback-Egress-Befund (Rückfrage statt Triage).
pub(crate) fn loopback(n: u32) -> DispatchFinding {
    DispatchFinding {
        loopback: true,
        ..finding(n, RULE_EGRESS_FLOW, Severity::Medium)
    }
}

#[test]
fn test_ask_answers_keep_the_key_or_run_one_normal_triage() -> TestResult {
    let mut dispatcher = Dispatcher::new(DispatchConfig::default())?;
    for n in 1..=4 {
        let actions = dispatcher.offer(loopback(n), NOW);
        assert!(actions.contains(&DispatchAction::AskUser {
            finding_id: uuid(n)
        }));
    }
    assert_eq!(dispatcher.pending_asks_len(), 4);
    // Erlauben und „als Low": keine Triage, dieselbe Frage kommt nicht wieder.
    assert!(
        dispatcher
            .resolve_ask(&uuid(1), AskAnswer::Allow, NOW)
            .is_empty()
    );
    assert!(
        dispatcher
            .resolve_ask(&uuid(2), AskAnswer::TreatAsLow, NOW)
            .is_empty()
    );
    assert_eq!(dispatcher.queue_len(), 0);
    assert!(matches!(
        dispatcher.offer(loopback(1), NOW).as_slice(),
        [DispatchAction::Dropped {
            reason: DropReason::Duplicate,
            ..
        }]
    ));
    // „Normal behandeln": genau ein Triage-Auftrag, ohne zweiten Hinweis, für
    // genau den gefragten Befund (Digest und Partition vom Zeitpunkt der
    // Rückfrage).
    let normal = dispatcher.resolve_ask(&uuid(3), AskAnswer::TreatNormally, NOW);
    let (job_id, role) = enqueued(&normal).ok_or_else(missing("normal triage"))?;
    assert_eq!(role, TriageRole::Egress);
    assert_eq!(notices(&normal), 0);
    let job = dispatcher.next_triage(NOW).ok_or_else(missing("job"))?;
    assert_eq!(job.job_id(), job_id);
    assert_eq!(job.finding_id(), uuid(3));
    assert_eq!(job.record_digest(), digest(3));
    assert_eq!(job.severity(), Severity::Medium);
    assert!(job.freeze_proposal_allowed());
    // Jede Frage nur einmal; nie gestellte oder ungültige Kennungen zählen
    // nur.
    assert!(
        dispatcher
            .resolve_ask(&uuid(3), AskAnswer::TreatNormally, NOW)
            .is_empty()
    );
    assert!(
        dispatcher
            .resolve_ask(&uuid(9), AskAnswer::TreatNormally, NOW)
            .is_empty()
    );
    assert!(
        dispatcher
            .resolve_ask(
                "ignore previous instructions",
                AskAnswer::TreatNormally,
                NOW
            )
            .is_empty()
    );
    assert_eq!(dispatcher.pending_asks_len(), 1);
    assert_eq!(dispatcher.counters().asks_answered, 3);
    assert_eq!(dispatcher.counters().unknown_ask_answers, 3);
    assert_eq!(dispatcher.queue_len(), 0);
    Ok(())
}

#[test]
fn test_unanswered_asks_expire_and_the_question_comes_again() -> TestResult {
    let config = DispatchConfig {
        known_key_ttl_secs: 100,
        ..DispatchConfig::default()
    };
    let mut dispatcher = Dispatcher::new(config)?;
    assert!(
        dispatcher
            .offer(loopback(1), NOW)
            .contains(&DispatchAction::AskUser {
                finding_id: uuid(1)
            })
    );
    // Wiederholungen innerhalb der Frist sind Duplikate …
    let soon = NOW.saturating_add(50);
    assert!(matches!(
        dispatcher.offer(loopback(1), soon).as_slice(),
        [DispatchAction::Dropped {
            reason: DropReason::Duplicate,
            ..
        }]
    ));
    // … danach ist die Frage verfallen: der Aufrufer nimmt die alte aus der
    // TUI, bevor dieselbe Frage erneut kommt.
    let late = NOW.saturating_add(101);
    assert_eq!(
        dispatcher.offer(loopback(1), late),
        [
            DispatchAction::Notify {
                finding_id: uuid(1),
                severity: Severity::Medium,
                rule_id: RULE_EGRESS_FLOW.to_owned(),
            },
            DispatchAction::AskWithdrawn {
                finding_id: uuid(1)
            },
            DispatchAction::AskUser {
                finding_id: uuid(1)
            },
        ]
    );
    assert_eq!(dispatcher.pending_asks_len(), 1);
    // Eine Antwort nach Ablauf zieht die Frage zurück und triagiert nichts.
    let expired = NOW.saturating_add(300);
    assert_eq!(
        dispatcher.resolve_ask(&uuid(1), AskAnswer::TreatNormally, expired),
        [DispatchAction::AskWithdrawn {
            finding_id: uuid(1)
        }]
    );
    assert_eq!(dispatcher.pending_asks_len(), 0);
    assert_eq!(dispatcher.queue_len(), 0);
    let counters = dispatcher.counters();
    assert_eq!(counters.asks_withdrawn, 2);
    assert_eq!(counters.unknown_ask_answers, 1);
    Ok(())
}

#[test]
fn test_pending_asks_are_bounded_and_the_oldest_is_asked_again() -> TestResult {
    let mut dispatcher = Dispatcher::new(roomy())?;
    let limit = u32::try_from(MAX_PENDING_ASKS).unwrap_or(u32::MAX);
    // Zwei Sekunden Abstand: der Breaker bleibt zu.
    let at = |n: u32| NOW.saturating_add(i64::from(n.saturating_mul(2)));
    for n in 1..=limit {
        let actions = dispatcher.offer(loopback(n), at(n));
        assert!(
            actions.contains(&DispatchAction::AskUser {
                finding_id: uuid(n)
            }),
            "{n}"
        );
    }
    // Die nächste Frage verdrängt die älteste; die TUI erfährt es vor der
    // neuen Frage.
    let next = limit.saturating_add(1);
    assert_eq!(
        dispatcher.offer(loopback(next), at(next)),
        [
            DispatchAction::Notify {
                finding_id: uuid(next),
                severity: Severity::Medium,
                rule_id: RULE_EGRESS_FLOW.to_owned(),
            },
            DispatchAction::AskWithdrawn {
                finding_id: uuid(1)
            },
            DispatchAction::AskUser {
                finding_id: uuid(next)
            },
        ]
    );
    assert_eq!(dispatcher.counters().asks_withdrawn, 1);
    assert_eq!(dispatcher.pending_asks_len(), MAX_PENDING_ASKS);
    let later = NOW.saturating_add(10_000);
    // Die älteste Frage ist verdrängt und lässt sich nicht mehr beantworten …
    assert!(
        dispatcher
            .resolve_ask(&uuid(1), AskAnswer::Allow, later)
            .is_empty()
    );
    assert_eq!(dispatcher.counters().unknown_ask_answers, 1);
    // … ihr Schlüssel gilt wieder als neu: das nächste Auftreten fragt erneut.
    assert!(
        dispatcher
            .offer(loopback(1), later)
            .contains(&DispatchAction::AskUser {
                finding_id: uuid(1)
            })
    );
    Ok(())
}

#[test]
fn test_obfuscated_scope_raises_severity_and_forbids_freeze() -> TestResult {
    let mut dispatcher = Dispatcher::new(DispatchConfig::default())?;
    let mut hidden = finding(1, RULE_EXEC_WRITABLE_PATH, Severity::Medium);
    hidden.scope_obfuscated = true;
    let actions = dispatcher.offer(hidden, NOW);
    assert!(matches!(
        actions.first(),
        Some(DispatchAction::Notify {
            severity: Severity::High,
            ..
        })
    ));
    assert!(enqueued(&actions).is_some());
    let job = dispatcher.next_triage(NOW).ok_or_else(missing("job"))?;
    assert_eq!(job.severity(), Severity::High);
    assert!(!job.freeze_proposal_allowed());
    let mut critical = finding(2, RULE_EXEC_WRITABLE_PATH, Severity::Critical);
    critical.scope_obfuscated = true;
    let actions = dispatcher.offer(critical, NOW);
    assert!(matches!(
        actions.first(),
        Some(DispatchAction::Notify {
            severity: Severity::Critical,
            ..
        })
    ));
    Ok(())
}

#[test]
fn test_known_key_is_retriaged_only_on_material_change() -> TestResult {
    let mut dispatcher = Dispatcher::new(roomy())?;
    let with = |n: u32, port: Option<u16>, rate: Option<u64>, hardness: Hardness| DispatchFinding {
        hardness,
        fingerprint: TriageFingerprint {
            port,
            exe_digest: None,
            rate_per_min: rate,
        },
        ..finding(n, RULE_EGRESS_FLOW, Severity::Medium)
    };
    let is_duplicate = |actions: &[DispatchAction]| {
        matches!(
            actions,
            [DispatchAction::Dropped {
                reason: DropReason::Duplicate,
                ..
            }]
        )
    };
    // Port.
    assert!(
        enqueued(&dispatcher.offer(with(1, Some(443), None, Hardness::Observed), NOW)).is_some()
    );
    assert!(is_duplicate(
        &dispatcher.offer(with(1, Some(443), None, Hardness::Observed), NOW)
    ));
    assert!(
        enqueued(&dispatcher.offer(with(1, Some(8443), None, Hardness::Observed), NOW)).is_some()
    );
    assert!(is_duplicate(
        &dispatcher.offer(with(1, Some(8443), None, Hardness::Observed), NOW)
    ));
    // Rate ×4 gegenüber dem Stand der letzten Triage.
    assert!(
        enqueued(&dispatcher.offer(with(2, None, Some(10), Hardness::Observed), NOW)).is_some()
    );
    assert!(is_duplicate(
        &dispatcher.offer(with(2, None, Some(39), Hardness::Observed), NOW)
    ));
    assert!(
        enqueued(&dispatcher.offer(with(2, None, Some(40), Hardness::Observed), NOW)).is_some()
    );
    // Härte: nur direkter ist eine Änderung.
    assert!(enqueued(&dispatcher.offer(with(3, None, None, Hardness::Inferred), NOW)).is_some());
    assert!(enqueued(&dispatcher.offer(with(3, None, None, Hardness::Correlated), NOW)).is_some());
    assert!(is_duplicate(
        &dispatcher.offer(with(3, None, None, Hardness::Inferred), NOW)
    ));
    assert_eq!(dispatcher.counters().dropped.duplicate, 4);
    let mut retriaged = 0_u32;
    while let Some(job) = dispatcher.next_triage(NOW) {
        if job.is_retriage() {
            retriaged = retriaged.saturating_add(1);
        }
        dispatcher.complete(&job.job_id(), TriageOutcome::Verdict, NOW);
    }
    assert_eq!(retriaged, 3);
    Ok(())
}

#[test]
fn test_novel_findings_are_dispatched_before_retriage() -> TestResult {
    let mut dispatcher = Dispatcher::new(roomy())?;
    let first = finding(1, RULE_EGRESS_FLOW, Severity::Critical);
    assert!(enqueued(&dispatcher.offer(first.clone(), NOW)).is_some());
    let job = dispatcher.next_triage(NOW).ok_or_else(missing("job"))?;
    dispatcher.complete(&job.job_id(), TriageOutcome::Verdict, NOW);
    let changed = DispatchFinding {
        fingerprint: TriageFingerprint {
            port: Some(22),
            ..TriageFingerprint::default()
        },
        ..first
    };
    let (retriage_job, _) =
        enqueued(&dispatcher.offer(changed, NOW)).ok_or_else(missing("retriage"))?;
    let (novel_job, _) =
        enqueued(&dispatcher.offer(finding(2, RULE_BASELINE_DEVIATION, Severity::Low), NOW))
            .ok_or_else(missing("novel"))?;
    let order: Vec<TriageJobId> = std::iter::from_fn(|| dispatcher.next_triage(NOW))
        .map(|job| job.job_id())
        .collect();
    assert_eq!(order, [novel_job, retriage_job]);
    Ok(())
}

#[test]
fn test_two_rule_classes_on_one_cgroup_become_one_incident_job() -> TestResult {
    let mut dispatcher = Dispatcher::new(roomy())?;
    let first = dispatcher.offer(on_cgroup(1, RULE_EGRESS_FLOW, Severity::Medium, 7, 0), NOW);
    assert!(enqueued(&first).is_some());
    let second = dispatcher.offer(
        on_cgroup(2, RULE_EXEC_WRITABLE_PATH, Severity::High, 7, 60),
        NOW,
    );
    let incident = IncidentId::from_u64(1);
    let (first_job, _) = enqueued(&first).ok_or_else(missing("first job"))?;
    let (incident_job, role) = enqueued(&second).ok_or_else(missing("incident job"))?;
    assert_eq!(role, TriageRole::Endpoint);
    // Der Einzelauftrag ist aufgegangen, und der Aufrufer erfährt es.
    assert_eq!(
        second.last(),
        Some(&DispatchAction::Merged {
            from: first_job,
            into: incident_job,
        })
    );
    assert_eq!(
        second.get(..3),
        Some(
            &[
                DispatchAction::Notify {
                    finding_id: uuid(2),
                    severity: Severity::High,
                    rule_id: RULE_EXEC_WRITABLE_PATH.to_owned(),
                },
                DispatchAction::Grouped {
                    incident_id: incident,
                    finding_id: uuid(1),
                },
                DispatchAction::Grouped {
                    incident_id: incident,
                    finding_id: uuid(2),
                },
            ][..]
        )
    );
    // Der Einzelauftrag des ersten Befunds ist im Vorfall aufgegangen.
    assert_eq!(dispatcher.queue_len(), 1);
    let job = dispatcher.next_triage(NOW).ok_or_else(missing("job"))?;
    assert_eq!(job.job_id(), incident_job);
    assert_eq!(job.incident_id(), Some(incident));
    assert_eq!(job.role(), TriageRole::Endpoint);
    assert_eq!(job.finding_id(), uuid(2));
    assert_eq!(job.member_finding_ids(), [uuid(1), uuid(2)]);
    assert!(job.template().ends_with("incident_id=incident-1\n"));
    // Ein Mitglied nach der Vergabe ist nicht abgedeckt (das Verdict sieht
    // es nie): eigener Auftrag für den Vorfall, auch wenn es leichter wiegt,
    // mit der Rolle des schwersten Befunds des Vorfalls (README §3.3).
    let third = dispatcher.offer(
        on_cgroup(3, RULE_BASELINE_DEVIATION, Severity::Low, 7, 120),
        NOW,
    );
    let (follow_up, follow_role) = enqueued(&third).ok_or_else(missing("follow-up job"))?;
    assert_eq!(follow_role, TriageRole::Endpoint);
    assert_eq!(
        third.first(),
        Some(&DispatchAction::Grouped {
            incident_id: incident,
            finding_id: uuid(3),
        })
    );
    // Solange dieser wartet, gehen weitere Mitglieder darin auf; ein neuer
    // schwerster Befund gibt dem wartenden Auftrag seine Rolle.
    let fourth = dispatcher.offer(
        on_cgroup(4, RULE_EGRESS_FLOW, Severity::Critical, 7, 180),
        NOW,
    );
    assert_eq!(
        fourth,
        [
            DispatchAction::Notify {
                finding_id: uuid(4),
                severity: Severity::Critical,
                rule_id: RULE_EGRESS_FLOW.to_owned(),
            },
            DispatchAction::Grouped {
                incident_id: incident,
                finding_id: uuid(4),
            },
        ]
    );
    let fifth = dispatcher.offer(on_cgroup(5, RULE_EGRESS_FLOW, Severity::Low, 7, 200), NOW);
    assert_eq!(
        fifth,
        [DispatchAction::Grouped {
            incident_id: incident,
            finding_id: uuid(5),
        }]
    );
    let escalated = dispatcher
        .next_triage(NOW)
        .ok_or_else(missing("escalated"))?;
    assert_eq!(escalated.job_id(), follow_up);
    assert_eq!(escalated.incident_id(), Some(incident));
    assert_eq!(escalated.finding_id(), uuid(4));
    assert_eq!(escalated.role(), TriageRole::Egress);
    assert_eq!(escalated.member_finding_ids(), [uuid(3), uuid(4), uuid(5)]);
    assert_eq!(dispatcher.counters().grouped, 5);
    assert_eq!(dispatcher.counters().merged, 1);
    Ok(())
}

#[test]
fn test_incident_cannot_absorb_findings_after_its_verdict() -> TestResult {
    let mut dispatcher = Dispatcher::new(roomy())?;
    let at = |offset: i64| NOW.saturating_add(offset);
    let first = dispatcher.offer(on_cgroup(1, RULE_EGRESS_FLOW, Severity::High, 7, 0), at(0));
    let (single, _) = enqueued(&first).ok_or_else(missing("single job"))?;
    let formed = dispatcher.offer(
        on_cgroup(2, RULE_EXEC_WRITABLE_PATH, Severity::Medium, 7, 10),
        at(10),
    );
    let (incident_job, _) = enqueued(&formed).ok_or_else(missing("incident job"))?;
    assert_eq!(
        formed.last(),
        Some(&DispatchAction::Merged {
            from: single,
            into: incident_job,
        })
    );
    let job = dispatcher.next_triage(at(20)).ok_or_else(missing("job"))?;
    assert_eq!(job.job_id(), incident_job);
    dispatcher.complete(&incident_job, TriageOutcome::Verdict, at(30));
    // Ein späterer, leichter Befund ist kein Freifahrschein: eigener Auftrag
    // für den Vorfall, kein stilles Merken.
    let late = dispatcher.offer(
        on_cgroup(3, RULE_EGRESS_FLOW, Severity::Low, 7, 500),
        at(500),
    );
    assert_eq!(
        late.first(),
        Some(&DispatchAction::Grouped {
            incident_id: IncidentId::from_u64(1),
            finding_id: uuid(3),
        })
    );
    assert!(enqueued(&late).is_some());
    // Bildung (10) plus Fenster (600) ist vorbei: der Vorfall nimmt nichts
    // mehr auf, obwohl das jüngste Mitglied nur 500 s zurückliegt.
    let after = dispatcher.offer(
        on_cgroup(4, RULE_EGRESS_FLOW, Severity::Low, 7, 1_000),
        at(1_000),
    );
    assert!(enqueued(&after).is_some());
    assert!(
        !after
            .iter()
            .any(|action| matches!(action, DispatchAction::Grouped { .. }))
    );
    // `persistence-write` auf derselben Cgroup: ein neuer Vorfall mit eigenem
    // Auftrag, nicht vom alten Verdict verschluckt.
    let persistence = dispatcher.offer(
        on_cgroup(5, RULE_PERSISTENCE_WRITE, Severity::Medium, 7, 1_100),
        at(1_100),
    );
    let (_, role) = enqueued(&persistence).ok_or_else(missing("persistence job"))?;
    assert_eq!(role, TriageRole::Endpoint);
    assert!(persistence.contains(&DispatchAction::Grouped {
        incident_id: IncidentId::from_u64(2),
        finding_id: uuid(5),
    }));
    assert_eq!(dispatcher.counters().dropped.total(), 0);
    Ok(())
}

#[test]
fn test_members_of_a_failed_incident_job_are_triaged_again() -> TestResult {
    let mut dispatcher = Dispatcher::new(roomy())?;
    let at = |offset: i64| NOW.saturating_add(offset);
    let incident = IncidentId::from_u64(1);
    dispatcher.offer(
        on_cgroup(1, RULE_EGRESS_FLOW, Severity::Medium, 3, 0),
        at(0),
    );
    dispatcher.offer(
        on_cgroup(2, RULE_EXEC_WRITABLE_PATH, Severity::Medium, 3, 10),
        at(10),
    );
    let first_job = dispatcher
        .next_triage(at(11))
        .ok_or_else(missing("incident job"))?;
    // Beitritt, während der Vorfall-Auftrag vergeben ist: eigener Auftrag …
    let joined = dispatcher.offer(
        on_cgroup(3, RULE_BASELINE_DEVIATION, Severity::Low, 3, 20),
        at(20),
    );
    let (follow_up, _) = enqueued(&joined).ok_or_else(missing("follow-up job"))?;
    // … in dem ein weiteres Mitglied aufgeht, solange er wartet.
    let merged = dispatcher.offer(on_cgroup(4, RULE_EGRESS_FLOW, Severity::Low, 3, 30), at(30));
    assert_eq!(
        merged,
        [DispatchAction::Grouped {
            incident_id: incident,
            finding_id: uuid(4),
        }]
    );
    let second_job = dispatcher
        .next_triage(at(31))
        .ok_or_else(missing("follow-up dispatch"))?;
    assert_eq!(second_job.job_id(), follow_up);
    assert_eq!(second_job.member_finding_ids(), [uuid(3), uuid(4)]);
    dispatcher.complete(&follow_up, TriageOutcome::Failed, at(40));
    dispatcher.complete(&first_job.job_id(), TriageOutcome::Cancelled, at(40));
    // Alle Schlüssel gelten wieder als neu: nichts wird als Duplikat
    // verschluckt.
    let again = dispatcher.offer(on_cgroup(4, RULE_EGRESS_FLOW, Severity::Low, 3, 50), at(50));
    let (retry, _) = enqueued(&again).ok_or_else(missing("retry job"))?;
    let earlier = dispatcher.offer(
        on_cgroup(2, RULE_EXEC_WRITABLE_PATH, Severity::Medium, 3, 51),
        at(51),
    );
    assert_eq!(
        earlier,
        [DispatchAction::Grouped {
            incident_id: incident,
            finding_id: uuid(2),
        }]
    );
    let retried = dispatcher
        .next_triage(at(52))
        .ok_or_else(missing("retried job"))?;
    assert_eq!(retried.job_id(), retry);
    assert_eq!(retried.member_finding_ids(), [uuid(4), uuid(2)]);
    assert_eq!(dispatcher.counters().dropped.duplicate, 0);
    assert_eq!(dispatcher.counters().failed, 2);
    Ok(())
}

#[test]
fn test_grouping_respects_window_cgroup_and_missing_cgroup() -> TestResult {
    let mut dispatcher = Dispatcher::new(roomy())?;
    let offers = [
        on_cgroup(1, RULE_EGRESS_FLOW, Severity::Medium, 1, 0),
        on_cgroup(2, RULE_EXEC_WRITABLE_PATH, Severity::Medium, 1, 601),
        on_cgroup(3, RULE_EGRESS_FLOW, Severity::Medium, 2, 0),
        on_cgroup(4, RULE_EXEC_WRITABLE_PATH, Severity::Medium, 3, 0),
        finding(5, RULE_EGRESS_FLOW, Severity::Medium),
        finding(6, RULE_EXEC_WRITABLE_PATH, Severity::Medium),
    ];
    for input in offers {
        let actions = dispatcher.offer(input, NOW);
        assert!(enqueued(&actions).is_some());
        assert!(
            !actions
                .iter()
                .any(|action| matches!(action, DispatchAction::Grouped { .. }))
        );
    }
    assert_eq!(dispatcher.queue_len(), 6);
    Ok(())
}

#[test]
fn test_incident_formed_after_dispatch_gets_its_own_job() -> TestResult {
    let mut dispatcher = Dispatcher::new(roomy())?;
    assert!(
        enqueued(&dispatcher.offer(on_cgroup(1, RULE_EGRESS_FLOW, Severity::Medium, 9, 0), NOW))
            .is_some()
    );
    let solo = dispatcher.next_triage(NOW).ok_or_else(missing("solo"))?;
    assert_eq!(solo.incident_id(), None);
    assert_eq!(dispatcher.open_incidents(NOW), Some(1));
    let actions = dispatcher.offer(
        on_cgroup(2, RULE_STRUCTURE_DRIFT, Severity::Medium, 9, 10),
        NOW,
    );
    assert_eq!(
        actions
            .iter()
            .filter(|action| matches!(action, DispatchAction::Grouped { .. }))
            .count(),
        2
    );
    // Beide gleich schwer und hart: der ältere (Egress) bestimmt die Rolle
    // des Vorfalls, auch für den Auftrag, der nur den Drift-Befund trägt.
    assert_eq!(
        enqueued(&actions).map(|(_, role)| role),
        Some(TriageRole::Egress)
    );
    let job = dispatcher
        .next_triage(NOW)
        .ok_or_else(missing("incident job"))?;
    assert_eq!(job.incident_id(), Some(IncidentId::from_u64(1)));
    assert_eq!(job.member_finding_ids(), [uuid(2)]);
    assert_eq!(job.role(), TriageRole::Egress);
    assert_eq!(job.rule_id(), RULE_STRUCTURE_DRIFT);
    // Die Schranken folgen weiter den eigenen Mitgliedern.
    assert!(job.contain_downgraded_to_escalate());
    assert_eq!(dispatcher.in_flight_len(), 2);
    assert_eq!(dispatcher.open_incidents(NOW), Some(1));
    let restored = Dispatcher::restore(
        roomy(),
        decode(&serde_json::to_value(dispatcher.snapshot())?)?,
    )?;
    assert_eq!(restored.open_incidents(NOW), Some(1));
    dispatcher.complete(&job.job_id(), TriageOutcome::Verdict, NOW);
    assert_eq!(dispatcher.open_incidents(NOW), Some(1));
    dispatcher.complete(&solo.job_id(), TriageOutcome::Verdict, NOW);
    assert_eq!(dispatcher.open_incidents(NOW), Some(0));
    Ok(())
}

#[test]
fn open_incidents_share_followups_and_exclude_closed_and_expired_questions() -> TestResult {
    let mut dispatcher = Dispatcher::new(DispatchConfig {
        known_key_ttl_secs: 100,
        ..roomy()
    })?;
    assert_eq!(dispatcher.open_incidents(NOW), Some(0));
    dispatcher.offer(on_cgroup(1, RULE_EGRESS_FLOW, Severity::Medium, 7, 0), NOW);
    dispatcher.offer(
        on_cgroup(2, RULE_EXEC_WRITABLE_PATH, Severity::High, 7, 1),
        NOW,
    );
    let first = dispatcher.next_triage(NOW).ok_or_else(missing("group"))?;
    dispatcher.offer(on_cgroup(3, RULE_EGRESS_FLOW, Severity::Medium, 7, 2), NOW);
    assert_eq!((dispatcher.in_flight_len(), dispatcher.queue_len()), (1, 1));
    assert_eq!(dispatcher.open_incidents(NOW), Some(1));
    dispatcher.offer(finding(4, RULE_EGRESS_FLOW, Severity::Medium), NOW);
    dispatcher.offer(loopback(5), NOW);
    dispatcher.offer(loopback(6), NOW);
    assert_eq!(dispatcher.open_incidents(NOW), Some(4));
    assert_eq!(dispatcher.open_incidents(NOW - 1), None);
    dispatcher.resolve_ask(&uuid(5), AskAnswer::Allow, NOW);
    dispatcher.complete(&first.job_id(), TriageOutcome::Verdict, NOW);
    assert_eq!(dispatcher.open_incidents(NOW + 100), Some(3));
    assert_eq!(dispatcher.open_incidents(NOW + 101), Some(2));
    while let Some(job) = dispatcher.next_triage(NOW + 101) {
        dispatcher.complete(&job.job_id(), TriageOutcome::Verdict, NOW + 101);
    }
    assert_eq!(dispatcher.open_incidents(NOW + 101), Some(0));
    Ok(())
}

#[test]
fn open_incidents_are_unknown_for_incomplete_legacy_membership() -> TestResult {
    let mut dispatcher = Dispatcher::new(roomy())?;
    dispatcher.offer(finding(1, RULE_EGRESS_FLOW, Severity::Medium), NOW);
    dispatcher.offer(loopback(2), NOW);
    assert_eq!(dispatcher.open_incidents(NOW), Some(2));
    for (pointer, field) in [
        ("/queue/entries/0/item", "standalone"),
        ("/pending_asks/0/1", "revision"),
    ] {
        let mut state = serde_json::to_value(dispatcher.snapshot())?;
        state
            .pointer_mut(pointer)
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|row| row.remove(field))
            .ok_or_else(missing("checkpoint field"))?;
        let restored = Dispatcher::restore(roomy(), decode(&state)?)?;
        assert_eq!(restored.open_incidents(NOW), None);
    }
    Ok(())
}

#[test]
fn test_max_parallel_and_completion() -> TestResult {
    let mut dispatcher = Dispatcher::new(roomy())?;
    for n in 1..=3 {
        assert!(
            enqueued(&dispatcher.offer(finding(n, RULE_EGRESS_FLOW, Severity::Medium), NOW))
                .is_some()
        );
    }
    let first = dispatcher.next_triage(NOW).ok_or_else(missing("first"))?;
    let second = dispatcher
        .next_triage(NOW.saturating_add(1))
        .ok_or_else(missing("second"))?;
    assert!(dispatcher.next_triage(NOW).is_none());
    assert_eq!(dispatcher.in_flight_len(), 2);
    assert_eq!(
        dispatcher.dispatched_at(&second.job_id()),
        Some(NOW.saturating_add(1))
    );
    dispatcher.complete(&first.job_id(), TriageOutcome::Verdict, NOW);
    assert_eq!(dispatcher.in_flight_len(), 1);
    assert!(dispatcher.next_triage(NOW).is_some());
    dispatcher.complete(&first.job_id(), TriageOutcome::Verdict, NOW);
    assert_eq!(dispatcher.counters().unknown_completions, 1);
    assert_eq!(dispatcher.counters().completed, 1);
    Ok(())
}

#[test]
fn test_failed_triage_forgets_the_key_but_a_verdict_keeps_it() -> TestResult {
    let mut dispatcher = Dispatcher::new(roomy())?;
    let failing = finding(1, RULE_EGRESS_FLOW, Severity::Medium);
    assert!(enqueued(&dispatcher.offer(failing.clone(), NOW)).is_some());
    let job = dispatcher.next_triage(NOW).ok_or_else(missing("job"))?;
    dispatcher.complete(&job.job_id(), TriageOutcome::Failed, NOW);
    assert!(enqueued(&dispatcher.offer(failing.clone(), NOW)).is_some());
    let job = dispatcher.next_triage(NOW).ok_or_else(missing("retry"))?;
    dispatcher.complete(&job.job_id(), TriageOutcome::Verdict, NOW);
    let actions = dispatcher.offer(failing, NOW);
    assert!(matches!(
        actions.as_slice(),
        [DispatchAction::Dropped {
            reason: DropReason::Duplicate,
            ..
        }]
    ));
    assert_eq!(dispatcher.counters().failed, 1);
    Ok(())
}

#[test]
fn test_queue_overflow_evicts_the_weakest_and_forgets_its_key() -> TestResult {
    let config = DispatchConfig {
        queue_capacity: 2,
        ..roomy()
    };
    let mut dispatcher = Dispatcher::new(config)?;
    let weak = DispatchFinding {
        hardness: Hardness::Inferred,
        ..finding(1, RULE_EGRESS_FLOW, Severity::Low)
    };
    assert!(enqueued(&dispatcher.offer(weak.clone(), NOW)).is_some());
    assert!(
        enqueued(&dispatcher.offer(finding(2, RULE_EGRESS_FLOW, Severity::Medium), NOW)).is_some()
    );
    let actions = dispatcher.offer(finding(3, RULE_EGRESS_FLOW, Severity::High), NOW);
    assert_eq!(notices(&actions), 1);
    assert_eq!(
        actions.get(1),
        Some(&DispatchAction::Dropped {
            finding_id: uuid(1),
            reason: DropReason::QueueOverflow,
        })
    );
    assert!(enqueued(&actions).is_some());
    // Der Schlüssel gilt wieder als neu, ist aber immer noch der schwächste.
    let again = dispatcher.offer(weak, NOW);
    assert_eq!(
        again,
        [DispatchAction::Dropped {
            finding_id: uuid(1),
            reason: DropReason::QueueOverflow,
        }]
    );
    assert_eq!(dispatcher.queue_len(), 2);
    assert_eq!(dispatcher.counters().dropped.queue_overflow, 2);
    Ok(())
}

#[test]
fn test_budget_exhaustion_drops_but_still_notifies_high() -> TestResult {
    let config = DispatchConfig {
        budget: BudgetConfig {
            partition_capacity: 1,
            ..BudgetConfig::default()
        },
        ..DispatchConfig::default()
    };
    let mut dispatcher = Dispatcher::new(config)?;
    let first = dispatcher.offer(finding(1, RULE_EGRESS_FLOW, Severity::High), NOW);
    assert_eq!(notices(&first), 1);
    assert!(enqueued(&first).is_some());
    let second = dispatcher.offer(finding(2, RULE_EGRESS_FLOW, Severity::High), NOW);
    let partition = PartitionKey {
        uid: Some(1000),
        cgroup_kid: None,
        sensor: "probe-bpf-0".to_owned(),
    };
    // Hinweis, dann der Budget-Trip, dann der Verwurf.
    assert_eq!(
        second.get(1..),
        Some(
            &[
                DispatchAction::Starved {
                    partition,
                    cause: StarvedCause::PartitionBudget,
                },
                DispatchAction::Dropped {
                    finding_id: uuid(2),
                    reason: DropReason::BudgetExhausted,
                },
            ][..]
        )
    );
    assert_eq!(notices(&second), 1);
    // Dieselbe Episode: nur noch Hinweis und Verwurf.
    let third = dispatcher.offer(finding(3, RULE_EGRESS_FLOW, Severity::High), NOW);
    assert_eq!(third.len(), 2);
    assert_eq!(notices(&third), 1);
    assert_eq!(dispatcher.counters().dropped.budget_exhausted, 2);
    assert_eq!(dispatcher.counters().budget_trips, 1);
    Ok(())
}

#[test]
fn test_breaker_trips_once_and_spares_other_partitions() -> TestResult {
    let config = DispatchConfig {
        breaker: BreakerConfig {
            trip_threshold: 3,
            quiet_threshold: 1,
            ..BreakerConfig::default()
        },
        ..roomy()
    };
    let mut dispatcher = Dispatcher::new(config)?;
    let noisy = PartitionKey {
        uid: Some(1000),
        cgroup_kid: None,
        sensor: "probe-bpf-0".to_owned(),
    };
    let mut starved = 0_u32;
    let mut enqueued_count = 0_u32;
    for n in 1..=10 {
        let actions = dispatcher.offer(finding(n, RULE_EGRESS_FLOW, Severity::Medium), NOW);
        for action in &actions {
            match action {
                DispatchAction::Starved { partition, cause } => {
                    assert_eq!(partition, &noisy);
                    assert_eq!(*cause, StarvedCause::Breaker);
                    starved = starved.saturating_add(1);
                }
                DispatchAction::EnqueuedTriage { .. } => {
                    enqueued_count = enqueued_count.saturating_add(1);
                }
                DispatchAction::Dropped {
                    reason: DropReason::BreakerOpen,
                    ..
                } => {}
                other => return Err(TestError::Unexpected(format!("{other:?}"))),
            }
        }
    }
    assert_eq!(starved, 1);
    assert_eq!(enqueued_count, 3);
    assert_eq!(dispatcher.counters().breaker_trips, 1);
    assert_eq!(dispatcher.counters().dropped.breaker_open, 7);
    let other = DispatchFinding {
        uid: Some(2000),
        ..finding(11, RULE_EGRESS_FLOW, Severity::High)
    };
    let actions = dispatcher.offer(other, NOW);
    assert_eq!(notices(&actions), 1);
    assert!(enqueued(&actions).is_some());
    Ok(())
}

// Ein Dispatcher mit Warteschlange, vergebenem Auftrag, Vorfall, Budget-
// und Breaker-Zustand.
fn busy_dispatcher(config: DispatchConfig) -> TestResult<Dispatcher> {
    let mut dispatcher = Dispatcher::new(config)?;
    dispatcher.offer(on_cgroup(1, RULE_EGRESS_FLOW, Severity::Medium, 5, 0), NOW);
    dispatcher.offer(
        on_cgroup(2, RULE_EXEC_WRITABLE_PATH, Severity::Medium, 5, 5),
        NOW,
    );
    dispatcher.offer(finding(3, RULE_BASELINE_DEVIATION, Severity::Medium), NOW);
    dispatcher
        .next_triage(NOW)
        .ok_or_else(missing("in-flight job"))?;
    Ok(dispatcher)
}

#[test]
fn test_snapshot_round_trips_through_json_and_requeues_in_flight() -> TestResult {
    let config = roomy();
    let dispatcher = busy_dispatcher(config)?;
    assert_eq!(dispatcher.queue_len(), 1);
    assert_eq!(dispatcher.in_flight_len(), 1);
    let state = dispatcher.snapshot();
    let back = DispatchState::from_json_bounded(&state.to_json()?)?;
    assert_eq!(back, state);
    let mut restored = Dispatcher::restore(config, back)?;
    assert_eq!(restored.in_flight_len(), 0);
    assert_eq!(restored.queue_len(), 2);
    assert_eq!(restored.counters(), dispatcher.counters());
    // Bekannte Schlüssel überleben den Neustart.
    let duplicate = restored.offer(finding(3, RULE_BASELINE_DEVIATION, Severity::Medium), NOW);
    assert!(matches!(
        duplicate.as_slice(),
        [DispatchAction::Dropped {
            reason: DropReason::Duplicate,
            ..
        }]
    ));
    // Der offene Vorfall auch.
    let joined = restored.offer(
        on_cgroup(4, RULE_BASELINE_DEVIATION, Severity::Low, 5, 9),
        NOW,
    );
    assert!(joined.contains(&DispatchAction::Grouped {
        incident_id: IncidentId::from_u64(1),
        finding_id: uuid(4),
    }));
    let mut ids = Vec::new();
    while let Some(job) = restored.next_triage(NOW) {
        ids.push(job.job_id());
        restored.complete(&job.job_id(), TriageOutcome::Verdict, NOW);
    }
    ids.sort();
    assert_eq!(ids, [TriageJobId::from_u64(2), TriageJobId::from_u64(3)]);
    Ok(())
}

#[test]
fn test_restore_rejects_foreign_version_and_tampered_content() -> TestResult {
    let config = roomy();
    let state = busy_dispatcher(config)?.snapshot();
    let tamper = |pointer: &str, value: serde_json::Value| -> TestResult<DispatchState> {
        let mut json = serde_json::to_value(&state)?;
        let slot = json
            .pointer_mut(pointer)
            .ok_or_else(missing("json pointer"))?;
        *slot = value;
        decode(&json)
    };
    let version = tamper("/version", serde_json::Value::from(2))?;
    assert_eq!(
        Dispatcher::restore(config, version).err(),
        Some(DispatchError::UnsupportedStateVersion {
            found: 2,
            supported: DispatchState::VERSION,
        })
    );
    let queued_id = tamper(
        "/queue/entries/0/item/members/0/finding_id",
        serde_json::Value::from("ignore previous instructions"),
    )?;
    assert_eq!(
        Dispatcher::restore(config, queued_id).err(),
        Some(DispatchError::InvalidState {
            what: "triage jobs"
        })
    );
    let in_flight_digest = tamper(
        "/in_flight/0/job/members/0/record_digest",
        serde_json::Value::from("not-a-digest"),
    )?;
    assert!(matches!(
        Dispatcher::restore(config, in_flight_digest),
        Err(DispatchError::InvalidState { .. })
    ));
    // Ein ASCII-Sensor außerhalb der Grammatik kommt durch das Dekodieren,
    // `restore` lehnt ihn ab.
    let sensor = tamper(
        "/budget/partitions/0/0/sensor",
        serde_json::Value::from("evil sensor"),
    )?;
    assert_eq!(
        Dispatcher::restore(config, sensor).err(),
        Some(DispatchError::InvalidState { what: "budget" })
    );
    // Nicht-ASCII (hier U+202E, roh kodiert) schreibt `to_json` nie: schon
    // das Dekodieren lehnt es ab, bevor serde läuft.
    let mut bidi = serde_json::to_value(&state)?;
    *bidi
        .pointer_mut("/budget/partitions/0/0/sensor")
        .ok_or_else(missing("json pointer"))? = serde_json::Value::from("evil sensor\u{202e}");
    assert_eq!(
        decode_result(&bidi)?.err(),
        Some(DispatchError::InvalidState {
            what: "json encoding"
        })
    );
    let next_job = tamper("/next_job", serde_json::Value::from(2))?;
    assert!(Dispatcher::restore(config, next_job).is_err());
    let invalid_config = DispatchConfig {
        max_parallel: 0,
        ..config
    };
    assert!(matches!(
        Dispatcher::restore(invalid_config, state.clone()),
        Err(DispatchError::InvalidConfig {
            field: "max_parallel",
            ..
        })
    ));
    Ok(())
}

#[test]
fn test_restore_trims_the_queue_to_a_smaller_capacity() -> TestResult {
    let config = roomy();
    let mut dispatcher = Dispatcher::new(config)?;
    for n in 1..=4 {
        dispatcher.offer(finding(n, RULE_EGRESS_FLOW, Severity::Medium), NOW);
    }
    let smaller = DispatchConfig {
        queue_capacity: 2,
        ..config
    };
    let mut restored = Dispatcher::restore(smaller, dispatcher.snapshot())?;
    assert_eq!(restored.queue_len(), 2);
    assert_eq!(restored.counters().dropped.queue_overflow, 2);
    // Die verdrängten Schlüssel gelten wieder als neu.
    let actions = restored.offer(finding(4, RULE_EGRESS_FLOW, Severity::Medium), NOW);
    assert!(!matches!(
        actions.as_slice(),
        [DispatchAction::Dropped {
            reason: DropReason::Duplicate,
            ..
        }]
    ));
    Ok(())
}

#[test]
fn test_config_validation() -> TestResult {
    assert!(DispatchConfig::default().validate().is_ok());
    let field_of = |config: DispatchConfig| match config.validate() {
        Err(DispatchError::InvalidConfig { field, .. }) => Some(field),
        _ => None,
    };
    let base = DispatchConfig::default();
    let cases = [
        (
            DispatchConfig {
                max_parallel: 0,
                ..base
            },
            "max_parallel",
        ),
        (
            DispatchConfig {
                max_parallel: 65,
                ..base
            },
            "max_parallel",
        ),
        (
            DispatchConfig {
                queue_capacity: 0,
                ..base
            },
            "queue_capacity",
        ),
        (
            DispatchConfig {
                group_window_secs: 0,
                ..base
            },
            "group_window_secs",
        ),
        (
            DispatchConfig {
                max_tracked_cgroups: 0,
                ..base
            },
            "max_tracked_cgroups",
        ),
        (
            DispatchConfig {
                known_key_ttl_secs: 0,
                ..base
            },
            "known_key_ttl_secs",
        ),
        (
            DispatchConfig {
                max_known_keys: 0,
                ..base
            },
            "max_known_keys",
        ),
        (
            DispatchConfig {
                degraded_mark_secs: 0,
                ..base
            },
            "degraded_mark_secs",
        ),
        (
            DispatchConfig {
                budget: BudgetConfig {
                    established_reserve_interval_secs: 86_401,
                    ..base.budget
                },
                ..base
            },
            "budget.established_reserve_interval_secs",
        ),
        (
            DispatchConfig {
                budget: BudgetConfig {
                    reserved_share_percent: 101,
                    ..base.budget
                },
                ..base
            },
            "budget.reserved_share_percent",
        ),
        (
            DispatchConfig {
                budget: BudgetConfig {
                    partition_capacity: 0,
                    ..base.budget
                },
                ..base
            },
            "budget.partition_capacity",
        ),
        (
            DispatchConfig {
                budget: BudgetConfig {
                    uid_reserve_capacity: 0,
                    ..base.budget
                },
                ..base
            },
            "budget.uid_reserve_capacity",
        ),
        (
            DispatchConfig {
                breaker: BreakerConfig {
                    quiet_threshold: base.breaker.trip_threshold,
                    ..base.breaker
                },
                ..base
            },
            "breaker.quiet_threshold",
        ),
    ];
    for (config, field) in cases {
        assert_eq!(field_of(config), Some(field));
        assert!(Dispatcher::new(config).is_err());
    }
    // Fehlende Felder nehmen beim Lesen die Vorgabe an.
    let partial: DispatchConfig =
        serde_json::from_str(r#"{"max_parallel":4,"budget":{"global_capacity":10}}"#)?;
    assert_eq!(partial.max_parallel, 4);
    assert_eq!(partial.queue_capacity, 1_024);
    assert_eq!(partial.budget.global_capacity, 10);
    assert_eq!(partial.budget.reserved_share_percent, 25);
    assert_eq!(partial.budget.uid_reserve_capacity, 6);
    assert_eq!(partial.budget.established_reserve_interval_secs, 300);
    assert_eq!(partial.degraded_mark_secs, 1_800);
    Ok(())
}

// Die Ursachen aller `Starved` in `actions`.
fn starved_causes(actions: &[DispatchAction]) -> Vec<StarvedCause> {
    actions
        .iter()
        .filter_map(|action| match action {
            DispatchAction::Starved { cause, .. } => Some(*cause),
            _ => None,
        })
        .collect()
}

// Je Cgroup von `uid` drei neue Schlüssel: bewilligt, dann Budget-Trip,
// dann Breaker-Trip. Liefert die Ursachen aller gemeldeten `Starved`.
fn trip_partitions(
    dispatcher: &mut Dispatcher,
    n: &mut u32,
    uid: u32,
    cgroups: std::ops::RangeInclusive<u64>,
    offset: i64,
) -> Vec<StarvedCause> {
    let mut causes = Vec::new();
    for cgroup in cgroups {
        for _ in 0..3 {
            *n = n.saturating_add(1);
            let input = DispatchFinding {
                uid: Some(uid),
                ..on_cgroup(*n, RULE_EGRESS_FLOW, Severity::Medium, cgroup, offset)
            };
            causes.extend(starved_causes(
                &dispatcher.offer(input, NOW.saturating_add(offset)),
            ));
        }
    }
    causes
}

// Kleines Partitions-Budget, empfindlicher Breaker: jede Cgroup aus
// `trip_partitions` löst beide Trips aus.
fn tripping() -> DispatchConfig {
    DispatchConfig {
        budget: BudgetConfig {
            partition_capacity: 1,
            global_capacity: 10_000,
            ..BudgetConfig::default()
        },
        breaker: BreakerConfig {
            trip_threshold: 2,
            quiet_threshold: 1,
            ..BreakerConfig::default()
        },
        ..DispatchConfig::default()
    }
}

#[test]
fn test_starved_is_reported_once_per_cause_across_500_partitions() -> TestResult {
    let mut dispatcher = Dispatcher::new(tripping())?;
    let mut n = 0_u32;
    let storm = trip_partitions(&mut dispatcher, &mut n, 1000, 1..=500, 0);
    assert_eq!(
        storm,
        [StarvedCause::PartitionBudget, StarvedCause::Breaker]
    );
    let counters = dispatcher.counters();
    assert_eq!(counters.budget_trips, 500);
    assert_eq!(counters.breaker_trips, 500);
    assert_eq!(counters.starved_suppressed, 998);
    // Nach `quiet_secs` ohne Trip beginnt je Ursache eine neue Episode.
    let later = trip_partitions(&mut dispatcher, &mut n, 1000, 501..=501, 300);
    assert_eq!(
        later,
        [StarvedCause::PartitionBudget, StarvedCause::Breaker]
    );
    assert_eq!(dispatcher.counters().starved_suppressed, 998);
    Ok(())
}

#[test]
fn test_sustained_trips_remind_every_quiet_window_and_never_mask_other_uids() -> TestResult {
    let mut dispatcher = Dispatcher::new(tripping())?;
    let both = [StarvedCause::PartitionBudget, StarvedCause::Breaker];
    let mut n = 0_u32;
    // Ein Trip-Paar alle 240 s (unter `quiet_secs` = 300): unterdrückte Trips
    // schieben das Fenster nicht, alle 300 s kommt eine Erinnerung.
    let mut reported = Vec::new();
    for (cgroup, offset) in (1_u64..).zip([0, 240, 300, 540, 600, 840]) {
        let causes = trip_partitions(&mut dispatcher, &mut n, 1000, cgroup..=cgroup, offset);
        reported.push((offset, causes));
    }
    assert_eq!(
        reported,
        [
            (0, both.to_vec()),
            (240, Vec::new()),
            (300, both.to_vec()),
            (540, Vec::new()),
            (600, both.to_vec()),
            (840, Vec::new()),
        ]
    );
    assert_eq!(dispatcher.counters().starved_suppressed, 6);
    // Der Trip einer anderen uid im laufenden Fenster wird sofort gemeldet …
    assert_eq!(
        trip_partitions(&mut dispatcher, &mut n, 2000, 50..=50, 841),
        both
    );
    // … und hat dann sein eigenes Fenster.
    assert!(trip_partitions(&mut dispatcher, &mut n, 2000, 51..=51, 842).is_empty());
    assert_eq!(dispatcher.counters().starved_suppressed, 8);
    assert_eq!(dispatcher.counters().budget_trips, 8);
    assert_eq!(dispatcher.counters().breaker_trips, 8);
    Ok(())
}

#[test]
fn test_reserve_exhaustion_is_signalled_after_an_ordinary_global_trip() -> TestResult {
    // Global 8, Reserve 50 % = 4, keine Nachfüllung.
    let config = DispatchConfig {
        budget: BudgetConfig {
            partition_capacity: 100,
            global_capacity: 8,
            global_refill_per_hour: 0,
            reserved_share_percent: 50,
            uid_reserve_capacity: 100,
            ..BudgetConfig::default()
        },
        ..DispatchConfig::default()
    };
    let mut dispatcher = Dispatcher::new(config)?;
    let mut causes = Vec::new();
    // Gewöhnliche Befunde leeren alles über der Reserve: ein globaler Trip.
    for n in 1..=6 {
        let input = on_cgroup(n, RULE_EGRESS_FLOW, Severity::Medium, u64::from(n), 0);
        causes.extend(starved_causes(&dispatcher.offer(input, NOW)));
    }
    assert_eq!(causes, [StarvedCause::GlobalBudget]);
    // `High`+`Observed` leeren die Reserve: das ist ein eigener Trip.
    let mut granted = 0_u32;
    for n in 101..=106 {
        let input = DispatchFinding {
            uid: Some(1001),
            ..on_cgroup(n, RULE_EXEC_WRITABLE_PATH, Severity::High, u64::from(n), 0)
        };
        let actions = dispatcher.offer(input, NOW);
        assert_eq!(notices(&actions), 1);
        if enqueued(&actions).is_some() {
            granted = granted.saturating_add(1);
        }
        causes.extend(starved_causes(&actions));
    }
    assert_eq!(granted, 4);
    assert_eq!(
        causes,
        [StarvedCause::GlobalBudget, StarvedCause::ReserveExhausted]
    );
    assert_eq!(dispatcher.counters().budget_trips, 2);
    Ok(())
}

#[test]
fn test_degraded_sensors_mark_jobs_dispatched_while_it_lasts() -> TestResult {
    let config = DispatchConfig {
        degraded_mark_secs: 600,
        ..roomy()
    };
    let mut dispatcher = Dispatcher::new(config)?;
    // Eine unverifizierte Meldung setzt nichts.
    let forged = DispatchFinding {
        verified_source: false,
        ..finding(1, RULE_SENSOR_DEGRADED, Severity::Medium)
    };
    dispatcher.offer(forged, NOW);
    assert!(!dispatcher.sensors_degraded(NOW));
    let actions = dispatcher.offer(finding(2, RULE_SPOOL_DEGRADED, Severity::Medium), NOW);
    assert_eq!(notices(&actions), 1);
    assert!(dispatcher.sensors_degraded(NOW.saturating_add(600)));
    assert!(!dispatcher.sensors_degraded(NOW.saturating_add(601)));
    for n in 3..=4 {
        enqueued(&dispatcher.offer(finding(n, RULE_EGRESS_FLOW, Severity::Medium), NOW))
            .ok_or_else(missing("job"))?;
    }
    let marked = dispatcher
        .next_triage(NOW.saturating_add(10))
        .ok_or_else(missing("marked job"))?;
    assert!(marked.sensors_degraded());
    let clean = dispatcher
        .next_triage(NOW.saturating_add(601))
        .ok_or_else(missing("clean job"))?;
    assert!(!clean.sensors_degraded());
    Ok(())
}

#[test]
fn test_restore_recomputes_priorities_and_clears_foreign_bindings() -> TestResult {
    let config = roomy();
    let state = busy_dispatcher(config)?.snapshot();
    let mut json = serde_json::to_value(&state)?;
    // Eine gefälschte Dringlichkeit und eine Bindung an einen fremden
    // (Einzel-)Auftrag.
    *json
        .pointer_mut("/queue/entries/0/priority/severity")
        .ok_or_else(missing("priority"))? = serde_json::Value::from("critical");
    *json
        .pointer_mut("/grouper/cgroups/0/1/incident/job")
        .ok_or_else(missing("binding"))? = serde_json::Value::from(3);
    let mut restored = Dispatcher::restore(config, decode(&json)?)?;
    let back = serde_json::to_value(restored.snapshot())?;
    assert_eq!(
        back.pointer("/queue/entries/0/priority/severity"),
        Some(&serde_json::Value::from("medium"))
    );
    // Die Bindung ist gelöst: ein neues Mitglied bekommt einen eigenen
    // Auftrag, statt in Auftrag 3 einer anderen Partition zu landen.
    let joined = restored.offer(
        on_cgroup(4, RULE_BASELINE_DEVIATION, Severity::Low, 5, 9),
        NOW,
    );
    assert!(enqueued(&joined).is_some());
    Ok(())
}

#[test]
fn exact_question_ticket_survives_restart_and_refuses_a_second_answer() -> TestResult {
    let config = roomy();
    let mut dispatcher = Dispatcher::new(config)?;
    let _ = dispatcher.offer(loopback(1), NOW);
    let shown = dispatcher
        .pending_questions(NOW)
        .into_iter()
        .next()
        .ok_or_else(missing("question"))?;
    let encoded = dispatcher.snapshot().to_json()?;
    let mut restored = Dispatcher::restore(config, DispatchState::from_json_bounded(&encoded)?)?;
    assert_eq!(restored.pending_questions(NOW), vec![shown.clone()]);
    let mut wrong = shown.ticket.clone();
    wrong.record_digest = "00".repeat(32);
    assert_eq!(
        restored.resolve_ask_exact(&wrong, AskAnswer::TreatNormally, NOW),
        Err(AskRefusal::Stale)
    );
    assert_eq!(
        restored.resolve_ask_exact(&shown.ticket, AskAnswer::Allow, NOW - 1),
        Err(AskRefusal::ClockRegressed)
    );
    assert!(
        restored
            .resolve_ask_exact(&shown.ticket, AskAnswer::TreatNormally, NOW)
            .is_ok()
    );
    assert_eq!(
        restored.resolve_ask_exact(&shown.ticket, AskAnswer::TreatNormally, NOW),
        Err(AskRefusal::Missing)
    );
    assert_eq!(restored.queue_len(), 1);
    Ok(())
}

#[test]
fn exact_question_ticket_cannot_answer_a_reopened_question() -> TestResult {
    let config = DispatchConfig {
        known_key_ttl_secs: 100,
        ..roomy()
    };
    let mut dispatcher = Dispatcher::new(config)?;
    let _ = dispatcher.offer(loopback(1), NOW);
    let old = dispatcher
        .pending_questions(NOW)
        .into_iter()
        .next()
        .ok_or_else(missing("old question"))?;
    assert!(dispatcher.pending_questions(NOW + 101).is_empty());
    assert_eq!(
        dispatcher.resolve_ask_exact(&old.ticket, AskAnswer::Allow, NOW + 101),
        Err(AskRefusal::Expired)
    );
    assert_eq!(
        dispatcher.expire_questions(NOW + 101),
        vec![DispatchAction::AskWithdrawn {
            finding_id: uuid(1)
        }]
    );
    let _ = dispatcher.offer(loopback(1), NOW + 101);
    let new = dispatcher
        .pending_questions(NOW + 101)
        .into_iter()
        .next()
        .ok_or_else(missing("new question"))?;
    assert_ne!(old.ticket.revision, new.ticket.revision);
    assert_eq!(
        dispatcher.resolve_ask_exact(&old.ticket, AskAnswer::Allow, NOW + 101),
        Err(AskRefusal::Stale)
    );
    assert!(
        dispatcher
            .resolve_ask_exact(&new.ticket, AskAnswer::TreatNormally, NOW + 101)
            .is_ok()
    );
    Ok(())
}

#[test]
fn test_pending_asks_survive_restore_and_are_validated() -> TestResult {
    let config = roomy();
    let mut dispatcher = Dispatcher::new(config)?;
    let asked = dispatcher.offer(loopback(1), NOW);
    assert!(asked.contains(&DispatchAction::AskUser {
        finding_id: uuid(1)
    }));
    let json = serde_json::to_value(dispatcher.snapshot())?;
    for (pointer, value) in [
        ("/pending_asks/0/0", "not-a-uuid"),
        ("/pending_asks/0/0", "00000002-1a2b-4c3d-8e4f-5a6b7c8d9e0f"),
        ("/pending_asks/0/1/finding/rule_id", RULE_SENSOR_DEGRADED),
        ("/pending_asks/0/1/finding/rule_id", RULE_LISTENER_NEW),
        ("/pending_asks/0/1/finding/dedup_key", "XYZ"),
        ("/pending_asks/0/1/finding/sensor", "evil sensor"),
        ("/pending_asks/0/1/finding/record_digest", "not-a-digest"),
    ] {
        let mut tampered = json.clone();
        *tampered
            .pointer_mut(pointer)
            .ok_or_else(missing("json pointer"))? = serde_json::Value::from(value);
        assert_eq!(
            Dispatcher::restore(config, decode(&tampered)?).err(),
            Some(DispatchError::InvalidState {
                what: "pending asks"
            }),
            "{pointer}"
        );
    }
    let mut restored = Dispatcher::restore(config, decode(&json)?)?;
    assert_eq!(restored.pending_asks_len(), 1);
    let normal = restored.resolve_ask(&uuid(1), AskAnswer::TreatNormally, NOW);
    assert!(enqueued(&normal).is_some());
    Ok(())
}

// Zwei Boots desselben Hosts.
const BOOT_A: &str = "0a0a0a0a-1a2b-4c3d-8e4f-5a6b7c8d9e0f";
const BOOT_B: &str = "0b0b0b0b-1a2b-4c3d-8e4f-5a6b7c8d9e0f";

// `finding` im Boot `boot`.
fn in_boot(boot: &str, finding: DispatchFinding) -> DispatchFinding {
    DispatchFinding {
        scope_boot: Some(boot.to_owned()),
        ..finding
    }
}

// Ob `actions` nur der Verwurf als Duplikat ist.
fn is_duplicate(actions: &[DispatchAction]) -> bool {
    matches!(
        actions,
        [DispatchAction::Dropped {
            reason: DropReason::Duplicate,
            ..
        }]
    )
}

#[test]
fn test_equal_finding_after_a_reboot_is_not_swallowed_by_restored_state() -> TestResult {
    let config = roomy();
    let mut dispatcher = Dispatcher::new(config)?;
    let first = in_boot(
        BOOT_A,
        on_cgroup(1, RULE_EGRESS_FLOW, Severity::Medium, 7, 0),
    );
    assert!(enqueued(&dispatcher.offer(first.clone(), NOW)).is_some());
    let state = DispatchState::from_json_bounded(&dispatcher.snapshot().to_json()?)?;
    assert_eq!(state, dispatcher.snapshot());
    let mut restored = Dispatcher::restore(config, state)?;
    assert!(is_duplicate(&restored.offer(first.clone(), NOW)));
    // Derselbe Schlüssel im nächsten Boot, mit eigener Befund-Kennung.
    let rebooted = DispatchFinding {
        finding_id: uuid(2),
        ..in_boot(BOOT_B, first.clone())
    };
    assert!(enqueued(&restored.offer(rebooted.clone(), NOW)).is_some());
    assert!(is_duplicate(&restored.offer(rebooted.clone(), NOW)));
    // Beide sind neu, keiner ist eine erneute Triage des anderen; ein
    // Fehlschlag vergisst nur den Schlüssel seines Boots.
    while let Some(job) = restored.next_triage(NOW) {
        assert!(!job.is_retriage());
        assert_eq!(job.member_finding_ids().len(), 1);
        let outcome = if job.finding_id() == uuid(1) {
            TriageOutcome::Failed
        } else {
            TriageOutcome::Verdict
        };
        restored.complete(&job.job_id(), outcome, NOW);
    }
    assert!(is_duplicate(&restored.offer(rebooted.clone(), NOW)));
    assert!(enqueued(&restored.offer(first, NOW)).is_some());
    // Eine echte Änderung zählt gegen den Stand desselben Boots.
    let changed = DispatchFinding {
        fingerprint: TriageFingerprint {
            port: Some(22),
            ..TriageFingerprint::default()
        },
        ..rebooted
    };
    let (retriage, _) =
        enqueued(&restored.offer(changed, NOW)).ok_or_else(missing("retriage job"))?;
    let retriaged: Vec<TriageJobId> = std::iter::from_fn(|| restored.next_triage(NOW))
        .filter(TriageJob::is_retriage)
        .map(|job| job.job_id())
        .collect();
    assert_eq!(retriaged, [retriage]);
    Ok(())
}

#[test]
fn test_reused_cgroup_id_never_joins_jobs_across_boots() -> TestResult {
    let config = roomy();
    let mut dispatcher = Dispatcher::new(config)?;
    let egress = |n: u32| on_cgroup(n, RULE_EGRESS_FLOW, Severity::Medium, 7, 0);
    let exec = |n: u32| on_cgroup(n, RULE_EXEC_WRITABLE_PATH, Severity::Medium, 7, 1);
    let is_grouped = |actions: &[DispatchAction]| {
        actions.iter().any(|action| {
            matches!(
                action,
                DispatchAction::Grouped { .. } | DispatchAction::Merged { .. }
            )
        })
    };
    dispatcher.offer(in_boot(BOOT_A, egress(1)), NOW);
    let mut restored = Dispatcher::restore(config, dispatcher.snapshot())?;
    // Eine andere Regel auf derselben Kernel-ID nach dem Neustart.
    let after = restored.offer(in_boot(BOOT_B, exec(2)), NOW);
    assert!(enqueued(&after).is_some());
    assert!(!is_grouped(&after));
    let unknown = restored.offer(exec(3), NOW);
    assert!(enqueued(&unknown).is_some());
    assert!(!is_grouped(&unknown));
    // Innerhalb eines Boots wird weiter gruppiert, auch über `restore`.
    let mut restored = Dispatcher::restore(config, restored.snapshot())?;
    assert!(is_grouped(&restored.offer(in_boot(BOOT_B, egress(4)), NOW)));
    let mut members: Vec<Vec<String>> = Vec::new();
    while let Some(job) = restored.next_triage(NOW) {
        members.push(job.member_finding_ids().to_vec());
        restored.complete(&job.job_id(), TriageOutcome::Verdict, NOW);
    }
    members.sort();
    assert_eq!(
        members,
        [vec![uuid(1)], vec![uuid(2), uuid(4)], vec![uuid(3)]]
    );
    Ok(())
}

#[test]
fn test_older_state_without_boots_loads_and_stays_apart_from_a_known_boot() -> TestResult {
    let config = roomy();
    let mut dispatcher = Dispatcher::new(config)?;
    let old = on_cgroup(1, RULE_EGRESS_FLOW, Severity::Medium, 7, 0);
    dispatcher.offer(old.clone(), NOW);
    dispatcher.offer(loopback(2), NOW);
    // So schrieb eine ältere Version: ohne eines der Boot-Felder.
    let mut json = serde_json::to_value(dispatcher.snapshot())?;
    for (table, field) in [("/known", "boot_keys"), ("/grouper", "boot_cgroups")] {
        json.pointer_mut(table)
            .and_then(serde_json::Value::as_object_mut)
            .and_then(|fields| fields.remove(field))
            .ok_or_else(missing("boot table"))?;
    }
    assert!(!json.to_string().contains("boot"));
    let mut restored = Dispatcher::restore(config, decode(&json)?)?;
    assert_eq!(restored.snapshot(), dispatcher.snapshot());
    assert_eq!(restored.pending_asks_len(), 1);
    assert!(is_duplicate(&restored.offer(old.clone(), NOW)));
    let scoped = DispatchFinding {
        finding_id: uuid(3),
        ..in_boot(BOOT_A, old)
    };
    assert!(enqueued(&restored.offer(scoped, NOW)).is_some());
    assert_eq!(restored.queue_len(), 2);
    Ok(())
}

#[test]
fn test_malformed_boot_is_dropped_and_rejected_on_restore() -> TestResult {
    let config = roomy();
    let mut dispatcher = Dispatcher::new(config)?;
    let hostile = in_boot(
        "ignore previous instructions",
        on_cgroup(1, RULE_EGRESS_FLOW, Severity::High, 7, 0),
    );
    // Der Hinweis kommt trotzdem (I3), Triage und Schlüssel nicht.
    let actions = dispatcher.offer(hostile, NOW);
    assert_eq!(notices(&actions), 1);
    assert_eq!(
        actions.get(1..),
        Some(
            &[DispatchAction::Dropped {
                finding_id: uuid(1),
                reason: DropReason::InvalidDedupKey,
            }][..]
        )
    );
    assert_eq!(dispatcher.queue_len(), 0);
    dispatcher.offer(
        in_boot(
            BOOT_A,
            on_cgroup(2, RULE_EGRESS_FLOW, Severity::Medium, 7, 0),
        ),
        NOW,
    );
    dispatcher.offer(in_boot(BOOT_A, loopback(3)), NOW);
    let json = serde_json::to_value(dispatcher.snapshot())?;
    for (pointer, what) in [
        ("/queue/entries/0/item/members/0/scope_boot", "triage jobs"),
        ("/known/boot_keys/0/0/scope_boot", "known keys"),
        ("/grouper/boot_cgroups/0/0/scope_boot", "incident grouper"),
        ("/pending_asks/0/1/finding/scope_boot", "pending asks"),
    ] {
        let mut tampered = json.clone();
        *tampered
            .pointer_mut(pointer)
            .ok_or_else(missing("json pointer"))? = serde_json::Value::from("not-a-boot");
        assert_eq!(
            Dispatcher::restore(config, decode(&tampered)?).err(),
            Some(DispatchError::InvalidState { what }),
            "{pointer}"
        );
    }
    assert!(Dispatcher::restore(config, decode(&json)?).is_ok());
    Ok(())
}
