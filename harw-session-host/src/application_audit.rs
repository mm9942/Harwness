//! Volatile, tenant-bound service observations for the admitted Unix DoD owner.
//! Neither caller-supplied request fields nor raw process identities leave the host.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use harw_protocol::dod::{
    ApplicationActivity as Activity, ApplicationBinding as Binding, ApplicationEvent,
    ApplicationObservation, ApplicationWindow, MAX_APPLICATION_EVENTS, Snapshot,
};
use harw_protocol::terminal::TerminalHandle;
use harw_types::{AuthStrength, ContentDigest, SessionId, TenantId, TrustZone};

type WorkloadLink = (ContentDigest, ContentDigest);
type Evidence<'a> = (&'a Snapshot, &'a [WorkloadLink]);

#[derive(Clone, Copy)]
struct Entry {
    row: ApplicationObservation,
    /// Never serialized. This key comes only from the verified launcher.
    observation: Option<ContentDigest>,
}

#[derive(Default)]
struct State {
    sequence: u64,
    rows: VecDeque<Entry>,
}

struct Sink {
    tenant: Option<TenantId>,
    salt: zeroize::Zeroizing<[u8; 32]>,
    dropped: AtomicU64,
    state: Mutex<State>,
}

impl Sink {
    fn lost(&self) {
        let _ = self
            .dropped
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                Some(value.saturating_add(1))
            });
    }

    /// Random per-mount aliases allow equality within a window. They cannot
    /// be used to address devices, issue actions or track the next host.
    fn label(&self, domain: &str, values: &[&[u8]]) -> ContentDigest {
        let mut h = blake3::Hasher::new_keyed(&self.salt);
        h.update(domain.as_bytes());
        for v in values {
            h.update(&(v.len() as u64).to_le_bytes());
            h.update(v);
        }
        ContentDigest::of(h.finalize().as_bytes())
    }
}

/// Write-only sink for trusted in-process service adapters. The default sink
/// discards everything, as does a host without a protected local DoD mount.
#[derive(Clone, Default)]
pub struct ApplicationAudit(Option<Arc<Sink>>, Option<Binding>);

impl ApplicationAudit {
    pub(crate) fn new(tenant: Option<TenantId>) -> Self {
        Self(
            Some(Arc::new(Sink {
                tenant,
                salt: zeroize::Zeroizing::new(blake3::derive_key(
                    "harw.local.application.v1",
                    SessionId::new().as_str().as_bytes(),
                )),
                dropped: AtomicU64::new(0),
                state: Mutex::new(State::default()),
            })),
            None,
        )
    }

    pub(crate) fn matches(&self, tenant: Option<&TenantId>) -> bool {
        self.0
            .as_ref()
            .is_some_and(|sink| sink.tenant.as_ref() == tenant)
    }

    /// Derive the identity only from the connected host, after authentication.
    /// No label, actor description, profile name or wire parameter is trusted.
    #[must_use]
    pub fn for_identity(&self, id: &crate::ClientIdentity) -> Self {
        let (Some(sink), Some(tenant), Some(device), Some(node), Some(key)) = (
            self.0.as_ref(),
            id.tenant.as_ref(),
            id.device.as_ref(),
            id.authenticated_node.as_ref(),
            id.authenticated_key_fingerprint,
        ) else {
            return Self::default();
        };
        if id.zone != TrustZone::Remote
            || id.strength != AuthStrength::MutualTls
            || !self.matches(Some(tenant))
            || key == [0; 32]
            || id.validate().is_err()
            || [device.as_str(), tenant.as_str(), node.as_str()]
                .iter()
                .any(|v| v.is_empty() || v.len() > 256)
        {
            return Self::default();
        }
        let peer = sink.label(
            "peer",
            &[
                tenant.as_str().as_bytes(),
                node.as_str().as_bytes(),
                device.as_str().as_bytes(),
                &key,
            ],
        );
        Self(
            Some(Arc::clone(sink)),
            Some(Binding {
                peer,
                activity: Activity::Peer,
                record: None,
            }),
        )
    }

    #[must_use]
    pub fn enabled(&self) -> bool {
        self.0.is_some() && self.1.is_some()
    }

    /// Called only with the host's admitted slot, after the session check.
    pub(crate) fn for_session(&self, id: &SessionId) -> Self {
        let (Some(sink), Some(mut binding)) = (&self.0, self.1) else {
            return self.clone();
        };
        let raw = id.as_str();
        if raw.is_empty() || raw.len() > 256 {
            return Self::default();
        }
        binding.activity = Activity::Session {
            session: sink.label("session", &[raw.as_bytes()]),
        };
        Self(Some(Arc::clone(sink)), Some(binding))
    }

    /// A confirmed launcher handle is separate from a replay, input or
    /// request ID. Only a successful start or attach can carry a kernel key.
    pub fn record_terminal(
        &self,
        event: ApplicationEvent,
        handle: &TerminalHandle,
        observation: Option<ContentDigest>,
    ) {
        use ApplicationEvent::*;
        let (Some(sink), Some(mut binding)) = (&self.0, self.1) else {
            return;
        };
        if !handle.is_valid()
            || !matches!(
                event,
                TerminalOpened
                    | TerminalAttached
                    | TerminalCloseAccepted
                    | TerminalDetached
                    | TerminalExited
                    | TerminalLost
                    | TerminalRevoked
            )
        {
            self.record(event);
            return;
        }
        binding.activity = Activity::Terminal {
            terminal: sink.label("terminal", &[binding.peer.as_bytes(), handle.id.as_bytes()]),
            generation: handle.epoch,
        };
        let key = observation.filter(|_| matches!(event, TerminalOpened | TerminalAttached));
        self.append(
            event,
            jiff::Timestamp::now().as_second(),
            Some(binding),
            key,
        );
    }

    /// A trusted work port emits this once it observes the started attempt.
    pub(crate) fn record_work(&self, work: &str, observation: Option<ContentDigest>) {
        let (Some(sink), Some(mut binding)) = (&self.0, self.1) else {
            return;
        };
        let Activity::Session { session } = binding.activity else {
            return;
        };
        if work.is_empty() || work.len() > 256 {
            return;
        }
        binding.activity = Activity::Work {
            session,
            work: sink.label("work", &[session.as_bytes(), work.as_bytes()]),
        };
        self.append(
            ApplicationEvent::ToolAdmitted,
            jiff::Timestamp::now().as_second(),
            Some(binding),
            observation,
        );
    }

    /// The audit path cannot block admission, acquire any service authority
    /// or affect the caller's result.
    pub fn record(&self, event: ApplicationEvent) {
        if self.0.is_some() {
            self.record_at(event, jiff::Timestamp::now().as_second());
        }
    }

    fn record_at(&self, event: ApplicationEvent, observed_unix: i64) {
        let binding = self.1.filter(|_| event != ApplicationEvent::DeviceRefused);
        self.append(event, observed_unix, binding, None)
    }

    fn append(
        &self,
        event: ApplicationEvent,
        observed_unix: i64,
        binding: Option<Binding>,
        observation: Option<ContentDigest>,
    ) {
        let Some(sink) = &self.0 else { return };
        let Ok(mut state) = sink.state.try_lock() else {
            sink.lost();
            return;
        };
        let Some(sequence) = state.sequence.checked_add(1).filter(|_| observed_unix > 0) else {
            sink.lost();
            return;
        };
        if state.rows.len() == MAX_APPLICATION_EVENTS {
            state.rows.pop_front();
            sink.lost();
        }
        state.sequence = sequence;
        state.rows.push_back(Entry {
            row: ApplicationObservation {
                sequence,
                observed_unix,
                event,
                binding,
            },
            observation,
        });
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self, host_epoch: u64, as_of_unix: i64) -> Option<ApplicationWindow> {
        self.window(host_epoch, as_of_unix, None)
    }

    pub(crate) fn window(
        &self,
        host_epoch: u64,
        as_of_unix: i64,
        links: Option<Evidence<'_>>,
    ) -> Option<ApplicationWindow> {
        let sink = self.0.as_ref()?;
        if host_epoch == 0 || as_of_unix <= 0 {
            return None;
        }
        // Copy the bounded window before correlating. Never hold the sink
        // lock while reading evidence, formatting digests or checking matches.
        let (entries, dropped) = {
            let state = sink.state.try_lock().ok()?;
            let entries = state
                .rows
                .iter()
                .take_while(|r| r.row.observed_unix <= as_of_unix)
                .copied()
                .collect::<Vec<_>>();
            (entries, sink.dropped.load(Ordering::Relaxed))
        };
        let rows = entries
            .iter()
            .map(|entry| {
                let mut row = entry.row;
                match links {
                    Some((snapshot, targets)) => {
                        if let (Some(binding), Some(key)) = (&mut row.binding, entry.observation) {
                            binding.record = matching_record(
                                &entries,
                                key,
                                binding,
                                row.observed_unix,
                                snapshot,
                                targets,
                            );
                        }
                    }
                    None => row.binding = None,
                }
                row
            })
            .collect();
        Some(ApplicationWindow {
            host_epoch,
            dropped,
            rows,
        })
    }
}

/// One workload can have several findings. Release only the newest uniquely
/// identified visible record. A conflicting claim cannot award a match.
fn matching_record(
    entries: &[Entry],
    key: ContentDigest,
    binding: &Binding,
    started: i64,
    snapshot: &Snapshot,
    targets: &[WorkloadLink],
) -> Option<ContentDigest> {
    use harw_protocol::dod::{ExportSource, MAX_FINDINGS, ReadState};
    if targets.len() > MAX_FINDINGS
        || snapshot.findings.len() > MAX_FINDINGS
        || snapshot.source != ExportSource::System
        || snapshot.health != ReadState::Readable
        || snapshot.health_stale != Some(false)
        || snapshot.findings_state != ReadState::Readable
        || entries
            .iter()
            .filter(|row| row.observation == Some(key))
            .any(|entry| {
                entry.row.binding.is_none_or(|other| {
                    other.peer != binding.peer || !same_target(other.activity, binding.activity)
                })
            })
    {
        return None;
    }
    snapshot
        .findings
        .iter()
        .filter_map(|row| {
            let record = row
                .record_digest
                .as_deref()?
                .parse::<ContentDigest>()
                .ok()?;
            let mut matches = targets.iter().filter(|(candidate, _)| *candidate == record);
            if matches.next()?.1 != key
                || matches.next().is_some()
                || row.scope_obfuscated
                || !matches!(
                    row.basis,
                    Some(
                        harw_protocol::dod::FindingBasis::Observed
                            | harw_protocol::dod::FindingBasis::Correlated
                    )
                )
                || row
                    .containment
                    .as_ref()
                    .is_none_or(|sample| sample.target_digest != key.to_string())
                || row.sensor.is_none()
                || row.instance.is_none()
                || !(started..=snapshot.as_of_unix).contains(&row.observed_unix)
                || snapshot
                    .findings
                    .iter()
                    .filter(|other| other.record_digest == row.record_digest)
                    .count()
                    != 1
            {
                return None;
            }
            Some((row.observed_unix, row.sequence?, record))
        })
        .max()
        .map(|(_, _, record)| record)
}

fn same_target(left: Activity, right: Activity) -> bool {
    match (left, right) {
        (Activity::Terminal { terminal: a, .. }, Activity::Terminal { terminal: b, .. }) => a == b,
        _ => left == right,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_wrong_tenant_contention_and_overflow_are_explicit() -> Result<(), &'static str> {
        let disabled = ApplicationAudit::default();
        disabled.record(ApplicationEvent::CommandAdmitted);
        assert!(disabled.snapshot(1, 7).is_none());
        let tenant = TenantId::try_from_str("tenant-a").map_err(|_| "tenant")?;
        let other = TenantId::try_from_str("tenant-b").map_err(|_| "tenant")?;
        let audit = ApplicationAudit::new(Some(tenant.clone()));
        assert!(audit.matches(Some(&tenant)));
        assert!(!audit.matches(Some(&other)) && !audit.matches(None));
        let state = audit
            .0
            .as_ref()
            .ok_or("sink")?
            .state
            .lock()
            .map_err(|_| "state")?;
        audit.record_at(ApplicationEvent::DeviceAdmitted, 4);
        drop(state);
        for _ in 0..=MAX_APPLICATION_EVENTS {
            audit.record_at(ApplicationEvent::DeviceRefused, 5);
        }
        audit.record_at(ApplicationEvent::TerminalOpened, 8);
        let window = audit.snapshot(2, 7).ok_or("window")?;
        assert_eq!(window.rows.len(), MAX_APPLICATION_EVENTS - 1);
        assert_eq!(window.dropped, 3);
        assert_eq!(window.rows.first().map(|row| row.sequence), Some(3));
        assert!(
            window
                .rows
                .iter()
                .all(|row| row.event == ApplicationEvent::DeviceRefused)
        );
        assert_eq!(
            audit.snapshot(2, 8).ok_or("later")?.rows.len(),
            MAX_APPLICATION_EVENTS
        );
        Ok(())
    }
}

#[cfg(test)]
mod correlation {
    use super::*;
    use harw_protocol::dod::{ExportSource, FindingBasis, FindingRow, LiveContainment, ReadState};

    #[test]
    fn exact_workload_needs_one_trusted_record_after_start_and_no_dispute() {
        let target = ContentDigest::of(b"kernel");
        let record = ContentDigest::of(b"record");
        let mut view = Snapshot::no_assignments();
        view.as_of_unix = 90;
        view.source = ExportSource::System;
        view.health = ReadState::Readable;
        view.health_stale = Some(false);
        view.findings_state = ReadState::Readable;
        view.findings.push(FindingRow {
            id: "919e0f2a-e61c-4330-b937-2ff06d707dce".into(),
            rule: "exec".into(),
            severity: "high".into(),
            summary: "observed".into(),
            observed_unix: 85,
            instance: Some("0b4dac99-8300-42da-bb65-c44740a638d4".into()),
            sequence: Some(1),
            sensor: Some("exec".into()),
            scope_obfuscated: false,
            basis: Some(FindingBasis::Observed),
            record_digest: Some(record.to_string()),
            containment: Some(LiveContainment {
                target_digest: target.to_string(),
                observed_unix: 88,
                freeze_requested: None,
                kernel_frozen: Some(false),
                warden_marker_present: None,
                network_observed_unix: None,
                warden_hold_checked_unix: None,
                warden_thaw_at_unix: None,
                network_generation: None,
                network_ingress: None,
                network_egress: None,
            }),
            attribution: None,
            origin: None,
        });
        let binding = Binding {
            peer: ContentDigest::of(b"peer"),
            activity: Activity::Work {
                session: ContentDigest::of(b"session"),
                work: ContentDigest::of(b"work"),
            },
            record: None,
        };
        let row = Entry {
            row: ApplicationObservation {
                sequence: 1,
                observed_unix: 81,
                event: ApplicationEvent::ToolAdmitted,
                binding: Some(binding),
            },
            observation: Some(target),
        };
        let trusted = (record, target);
        let matched = |entries: &[Entry], at, view: &Snapshot, keys: &[WorkloadLink]| {
            matching_record(entries, target, &binding, at, view, keys)
        };
        assert_eq!(matched(&[row], 81, &view, &[trusted]), Some(record));
        assert_eq!(matched(&[row], 86, &view, &[trusted]), None);
        assert_eq!(matched(&[row], 81, &view, &[]), None);
        assert_eq!(matched(&[row], 81, &view, &[trusted, trusted]), None);
        let mut other = row;
        other.row.binding = Some(Binding {
            peer: ContentDigest::of(b"other"),
            ..binding
        });
        for entries in [[row, other], [other, row]] {
            assert_eq!(matched(&entries, 81, &view, &[trusted]), None);
        }
        view.health_stale = Some(true);
        assert_eq!(matched(&[row], 81, &view, &[trusted]), None);
        view.health_stale = Some(false);
        view.findings[0].scope_obfuscated = true;
        assert_eq!(matched(&[row], 81, &view, &[trusted]), None);
    }
}
