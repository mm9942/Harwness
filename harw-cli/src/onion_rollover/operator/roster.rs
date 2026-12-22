//! Private per-recipient status next to the operator mailbox. It is only an
//! observation of the running controller, never an input to its decisions, so
//! it lives in its own file and never changes the mailbox sequence.
use super::*;
use crate::admin::membership::Registry;
use harw_fsutil::{AtomicWriteOptions, AtomicWriteOutcome, write_atomic_at_with_outcome};
use harw_node_listener::{DeviceRegistry, rollover::RolloverAdmission};
use harw_protocol::onion_rollover::RecipientProgress;
use harw_session_host::membership::{UserMembershipResolver as _, VerifiedUserMembership};
use serde_json::{Value, json};

const FILE: &str = "operator-roster-v1.json";
const SIZE: u64 = 8192;
const INTERVAL: Duration = Duration::from_secs(5);
/// Coarse times avoid one write for every poll of a device.
const SEEN_STEP_MS: u64 = 5_000;
const MAX_POLICY_BYTES: usize = 1024 * 1024;
const UNAVAILABLE: &str = "recipient status could not be written";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RecipientState {
    OnlineObserved,
    Staged,
    Committed,
    Revoked,
    Offline,
    Incompatible,
    /// The Internal plane sees only stages and confirmations, so it cannot
    /// tell whether a peer without either of them is reachable.
    NotObserved,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    label: String,
    state: RecipientState,
    /// `None` means not observed since the controller started.
    last_seen_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observed {
    version: u16,
    scope: Digest,
    boot: Digest,
    generation: u64,
    observed_since_ms: u64,
    digest: String,
    /// `None` while the membership authority cannot be read.
    rows: Option<Vec<Row>>,
}

impl RecipientState {
    fn of(progress: &RecipientProgress, revoked: bool, now: u64) -> Self {
        let seen = &progress.observed;
        if revoked {
            Self::Revoked
        } else if progress.committed {
            Self::Committed
        } else if progress.staged {
            Self::Staged
        } else if seen.rotation_capable(now, STAGE_FRESHNESS_MS) == Some(false) {
            Self::Incompatible
        } else if seen
            .last_seen_ms()
            .is_some_and(|at| now.saturating_sub(at) <= STAGE_FRESHNESS_MS)
        {
            Self::OnlineObserved
        } else {
            Self::Offline
        }
    }

    fn blocks_cutover(self) -> bool {
        matches!(
            self,
            Self::Revoked | Self::Offline | Self::Incompatible | Self::NotObserved
        )
    }
}

impl Row {
    fn new(progress: &RecipientProgress, revoked: bool, now: u64) -> Result<Self> {
        Ok(Self {
            label: recipient_label(&progress.scope)?,
            state: RecipientState::of(progress, revoked, now),
            last_seen_ms: progress
                .observed
                .last_seen_ms()
                .map(|at| at - at % SEEN_STEP_MS),
        })
    }

    /// One required peer of an Internal service.
    #[cfg(any(test, feature = "onion-internal-probe"))]
    fn peer(progress: &RecipientProgress) -> Result<Self> {
        Ok(Self {
            label: recipient_label(&progress.scope)?,
            state: if progress.committed {
                RecipientState::Committed
            } else if progress.staged {
                RecipientState::Staged
            } else {
                RecipientState::NotObserved
            },
            last_seen_ms: None,
        })
    }
}

impl Observed {
    /// The caller holds the mailbox lock. Anything that this exact controller
    /// launch did not write for this generation is unknown.
    pub(super) fn read(directory: &Directory, state: &State, online: bool) -> Option<Self> {
        if !online {
            return None;
        }
        let file = directory.0.file(FILE).ok()??;
        let mut bytes = Vec::new();
        file.take(SIZE + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > SIZE {
            return None;
        }
        serde_json::from_slice(&bytes)
            .ok()
            .filter(|observed: &Self| {
                observed.version == VERSION
                    && observed.scope == state.scope
                    && observed.boot == state.boot
                    && observed.generation == state.generation
            })
    }

    /// The caller holds the mailbox lock of the same launch.
    fn write(&self, directory: &Directory) -> Result<()> {
        let bytes = serde_json::to_vec(self).map_err(|_| UNAVAILABLE)?;
        if bytes.len() as u64 > SIZE {
            return Err(UNAVAILABLE);
        }
        directory.0.still_owned()?;
        match write_atomic_at_with_outcome(
            directory.0.dir.as_fd(),
            OsStr::new(FILE),
            &bytes,
            AtomicWriteOptions::private(),
        ) {
            Ok(AtomicWriteOutcome::Committed) => Ok(()),
            _ => Err(UNAVAILABLE),
        }
    }

    /// A reviewed Commit is only valid for the membership it was shown with.
    pub(super) fn bind(&self, token: &str) -> Result<String> {
        opaque(("harw.rollover.admin.roster/v1", token, &self.digest))
    }
}

/// Unknown values stay null in the report.
pub(super) fn describe(report: &mut Value, state: &State, observed: Option<&Observed>) {
    let rows = observed.and_then(|observed| observed.rows.as_ref());
    let committed = state.active_generation >= state.generation;
    let blocked = rows.map(|rows| {
        rows.iter()
            .filter(|row| !committed && row.state.blocks_cutover())
            .map(|row| row.label.as_str())
            .collect::<Vec<_>>()
    });
    report["recipients"] = json!(rows);
    report["recipient_roster_digest"] = json!(observed.map(|observed| &observed.digest));
    report["recipients_observed_since_ms"] =
        json!(observed.map(|observed| observed.observed_since_ms));
    report["cutover_blocked_by"] = json!(blocked);
}

/// Memberships captured while they were current. Without such a capture a
/// missing entry cannot be told apart from a revoked one.
#[derive(Default)]
struct Authority(Vec<(RouteScope, VerifiedUserMembership)>);

impl Authority {
    /// `None` is unknown. Only a completely readable authority that no longer
    /// contains the captured membership proves a revocation.
    fn revoked(&mut self, registry: &Registry, remote: &Path, scope: &RouteScope) -> Option<bool> {
        let known = self.0.iter().position(|(captured, _)| captured == scope);
        let index = match known {
            Some(index) => index,
            None => {
                self.0.push((scope.clone(), capture(registry, scope)?));
                self.0.len() - 1
            }
        };
        let member = &self.0.get(index)?.1;
        match registry.binding_is_current(member) {
            Ok(true) => Some(false),
            Ok(false) if readable(registry, remote, member) => Some(true),
            _ => None,
        }
    }
}

fn capture(registry: &Registry, scope: &RouteScope) -> Option<VerifiedUserMembership> {
    let (_reader, _, rows) = registry
        .rollover_memberships(&[scope.recipient_node.as_str()])
        .ok()?;
    let (member, _) = rows.into_iter().next()?;
    (member.tenant.as_str() == scope.tenant
        && member.node.as_str() == scope.recipient_node
        && member.key_fingerprint == scope.recipient_fingerprint
        && member.issued_revision == scope.enrollment_revision)
        .then_some(member)
}

/// Whether the authority can prove that `member` was revoked. A role that only
/// ended, also through damaged role ends, is withheld but not revoked.
fn readable(registry: &Registry, remote: &Path, member: &VerifiedUserMembership) -> bool {
    DeviceRegistry::new(remote)
        .scan_bounded(MAX_POLICY_BYTES)
        .is_ok_and(|scan| {
            scan.rejected.is_empty()
                && !scan
                    .expired
                    .iter()
                    .any(|row| row.node_id == member.node || row.device == member.device)
        })
        && crate::session_serve_remote::read_peer_pins(
            &remote.join(crate::session_listener::PEERS_FILE),
        )
        .is_ok()
        && registry.rollover_memberships(&[]).is_ok()
}

fn rows(
    authority: &mut Authority,
    remote: &Path,
    progress: &[RecipientProgress],
    now: u64,
) -> Result<Option<Vec<Row>>> {
    let Ok(registry) = Registry::open(remote.to_path_buf()) else {
        return Ok(None);
    };
    // Capture every membership, even if an earlier one is still unknown.
    let revoked = progress
        .iter()
        .map(|recipient| authority.revoked(&registry, remote, &recipient.scope))
        .collect::<Vec<_>>();
    progress
        .iter()
        .zip(revoked)
        .map(|(recipient, revoked)| {
            revoked
                .map(|revoked| Row::new(recipient, revoked, now))
                .transpose()
        })
        .collect()
}

/// The caller holds the mailbox lock of `state`. The digest covers every
/// required peer, primary first, also while `progress` is unknown.
#[cfg(any(test, feature = "onion-internal-probe"))]
fn write_peers(
    directory: &Directory,
    state: &State,
    scopes: &[&RouteScope],
    progress: Option<&[RecipientProgress]>,
    now: u64,
) -> Result<()> {
    let written = Observed::read(directory, state, true);
    let next = Observed {
        version: VERSION,
        scope: state.scope,
        boot: state.boot,
        generation: state.generation,
        observed_since_ms: written
            .as_ref()
            .map_or(now, |observed| observed.observed_since_ms),
        digest: roster_digest(scopes.iter().copied())?,
        rows: progress
            .map(|peers| peers.iter().map(Row::peer).collect::<Result<Vec<_>>>())
            .transpose()?,
    };
    if written.as_ref() != Some(&next) {
        next.write(directory)?;
    }
    Ok(())
}

struct Reporter {
    since: u64,
    authority: Authority,
    written: Option<Observed>,
}

impl Operator {
    /// Report the required peers of an Internal service. `None` is unknown.
    /// Never call this while a mailbox lease of the same controller is alive.
    #[cfg(feature = "onion-internal-probe")]
    pub(in crate::onion_rollover) fn report_peers(
        &self,
        scopes: &[&RouteScope],
        progress: Option<&[RecipientProgress]>,
    ) -> Result<()> {
        let now = now_ms()?;
        let guard = self.lock()?;
        write_peers(&self.directory, &guard.state, scopes, progress, now)
    }

    /// Endless. A failure is visible as unknown and never ends the caller.
    pub(in crate::onion_rollover) async fn report_recipients(
        &self,
        gate: RolloverAdmission,
        remote_dir: PathBuf,
    ) {
        let mut reporter = None;
        let mut failure: Option<&'static str> = None;
        let mut timer = tokio::time::interval(INTERVAL);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            timer.tick().await;
            let result = self.report_once(&mut reporter, &gate, &remote_dir).err();
            if let Some(error) = result
                && failure != result
            {
                tracing::warn!(error, "could not refresh the Onion recipient status");
            }
            failure = result;
        }
    }

    fn report_once(
        &self,
        reporter: &mut Option<Reporter>,
        gate: &RolloverAdmission,
        remote: &Path,
    ) -> Result<()> {
        let now = now_ms()?;
        let reporter = reporter.get_or_insert_with(|| Reporter {
            since: now,
            authority: Authority::default(),
            written: None,
        });
        let generation = self.generation();
        let progress = gate.required_recipients(generation);
        let rows = rows(&mut reporter.authority, remote, &progress, now)?;
        let digest = roster_digest(&gate.required_scopes())?;
        // Holds the mailbox of this exact launch through the write.
        let guard = self.lock()?;
        let next = Observed {
            version: VERSION,
            scope: guard.state.scope,
            boot: self.boot,
            generation,
            observed_since_ms: reporter.since,
            digest,
            rows,
        };
        if reporter.written.as_ref() != Some(&next) {
            next.write(&self.directory)?;
            reporter.written = Some(next);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::onion_rollover::operator::tests::state;
    use harw_protocol::onion_rollover::RecipientObservation;
    use std::os::unix::fs::PermissionsExt as _;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;
    const NOW: u64 = 1_000_000;

    fn progress(node: &str) -> RecipientProgress {
        RecipientProgress {
            scope: RouteScope {
                deployment: "deployment".into(),
                service: CLIENT_ONION_SERVICE.into(),
                plane: RolloverPlane::Client,
                node: "server".into(),
                transport_fingerprint: [1; 32],
                tenant: "tenant".into(),
                recipient_node: node.into(),
                recipient_fingerprint: [2; 32],
                enrollment_revision: 1,
                policy_revision: 1,
                authority_id: "authority".into(),
                authority_version: 1,
            },
            staged: false,
            committed: false,
            observed: RecipientObservation::default(),
        }
    }

    /// One staged and one never observed row for the given mailbox.
    pub(in crate::onion_rollover::operator::cli) fn observed(
        state: &State,
        digest: &str,
    ) -> Observed {
        Observed {
            version: VERSION,
            scope: state.scope,
            boot: state.boot,
            generation: state.generation,
            observed_since_ms: 7,
            digest: digest.into(),
            rows: Some(vec![
                Row {
                    label: "aa".into(),
                    state: RecipientState::Staged,
                    last_seen_ms: Some(5_000),
                },
                Row {
                    label: "bb".into(),
                    state: RecipientState::Offline,
                    last_seen_ms: None,
                },
            ]),
        }
    }

    pub(in crate::onion_rollover::operator::cli) fn install(
        directory: &Directory,
        observed: &Observed,
    ) -> Result<()> {
        observed.write(directory)
    }

    #[test]
    fn every_recipient_has_exactly_one_state_in_a_fixed_order() {
        let mut seen = progress("device");
        let of = |seen: &RecipientProgress, revoked| RecipientState::of(seen, revoked, NOW);
        assert_eq!(of(&seen, false), RecipientState::Offline);
        seen.observed.session_since_ms = Some(NOW - STAGE_FRESHNESS_MS);
        seen.observed.session_at_ms = seen.observed.session_since_ms;
        assert_eq!(of(&seen, false), RecipientState::OnlineObserved);
        seen.observed.session_since_ms = Some(NOW - STAGE_FRESHNESS_MS - 1);
        assert_eq!(of(&seen, false), RecipientState::Incompatible);
        seen.staged = true;
        assert_eq!(of(&seen, false), RecipientState::Staged);
        seen.committed = true;
        assert_eq!(of(&seen, false), RecipientState::Committed);
        assert_eq!(of(&seen, true), RecipientState::Revoked);
        assert_eq!(serde_json::json!(of(&progress("x"), true)), "revoked");

        // An old exchange still proves the capability, not the presence.
        let mut old = progress("device");
        old.observed.control_at_ms = Some(NOW - STAGE_FRESHNESS_MS - 1);
        assert_eq!(of(&old, false), RecipientState::Offline);
    }

    #[test]
    fn rows_keep_unknown_times_and_reveal_no_scope() -> TestResult {
        let mut seen = progress("private-device");
        let row = Row::new(&seen, false, NOW)?;
        assert_eq!(row.last_seen_ms, None);
        let json = serde_json::to_value(&row)?;
        assert!(json["last_seen_ms"].is_null() && json.get("last_seen_ms").is_some());
        assert_eq!(row.label.len(), 16);
        assert!(row.label.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(!json.to_string().contains("private"));
        seen.observed.control_at_ms = Some(12_345);
        let later = Row::new(&seen, false, NOW)?;
        assert_eq!(later.last_seen_ms, Some(10_000));
        assert_eq!(later.label, row.label);
        Ok(())
    }

    #[test]
    fn the_digest_follows_the_membership_only() -> Result<()> {
        let (first, mut second) = (progress("first"), progress("second"));
        let before = roster_digest([&first.scope, &second.scope])?;
        second.staged = true;
        second.observed.session_at_ms = Some(1);
        assert_eq!(roster_digest([&first.scope, &second.scope])?, before);
        assert_ne!(roster_digest([&second.scope, &first.scope])?, before);
        assert_ne!(roster_digest([&first.scope])?, before);
        second.scope.enrollment_revision += 1;
        assert_ne!(roster_digest([&first.scope, &second.scope])?, before);
        Ok(())
    }

    #[test]
    fn an_unreadable_authority_is_not_a_revocation() -> TestResult {
        let root = tempfile::tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        let mut authority = Authority::default();
        let recipients = [progress("device")];
        assert!(rows(&mut authority, root.path(), &recipients, NOW)?.is_none());
        assert!(rows(&mut authority, &root.path().join("x"), &recipients, NOW)?.is_none());
        assert!(authority.0.is_empty());
        Ok(())
    }

    #[test]
    fn every_required_peer_has_one_opaque_row_of_what_was_observed() -> TestResult {
        let root = tempfile::tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        let directory = Directory(PrivateDirectory::open(root.path())?);
        let state = state();
        let mut peers = ["private-a", "private-b", "private-c"].map(progress);
        for peer in &mut peers {
            peer.scope.plane = RolloverPlane::Internal;
            peer.scope.service = "agent-internal".into();
        }
        peers[0].staged = true;
        peers[0].committed = true;
        peers[1].staged = true;
        let [first, second, third] = &peers;
        let scopes = [&first.scope, &second.scope, &third.scope];
        let read = || Observed::read(&directory, &state, true).ok_or("missing status");
        write_peers(&directory, &state, &scopes, Some(&peers), 7)?;
        let known = read()?;
        let rows = known.rows.as_ref().ok_or("missing rows")?;
        assert_eq!(
            rows.iter().map(|row| row.state).collect::<Vec<_>>(),
            [
                RecipientState::Committed,
                RecipientState::Staged,
                RecipientState::NotObserved,
            ]
        );
        assert!(rows.iter().all(|row| row.last_seen_ms.is_none()));
        let mut report = json!({});
        describe(&mut report, &state, Some(&known));
        assert_eq!(report["recipients"][2]["state"], "not_observed");
        assert!(report["recipients"][2]["last_seen_ms"].is_null());
        assert_eq!(
            report["cutover_blocked_by"],
            json!([recipient_label(&third.scope)?])
        );
        let text = std::fs::read_to_string(root.path().join(FILE))?;
        assert!(!text.contains("private") && !text.contains("fingerprint"));

        // Unknown rows keep the reviewed membership and the start time.
        write_peers(&directory, &state, &scopes, None, 9)?;
        let unknown = read()?;
        assert!(unknown.rows.is_none());
        assert_eq!(unknown.digest, known.digest);
        assert_eq!(unknown.observed_since_ms, 7);
        write_peers(&directory, &state, &scopes[..2], None, 9)?;
        assert_ne!(read()?.digest, known.digest);
        Ok(())
    }

    /// One enrolled, pinned and bound operator device.
    fn enrolled(
        remote: &Path,
    ) -> std::result::Result<RecipientProgress, Box<dyn std::error::Error>> {
        use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};

        let mut recipient = progress("device");
        let key = vec![4; ML_DSA_65_PUBLIC_KEY_LEN];
        recipient.scope.recipient_fingerprint = node_key_fingerprint(&key).ok_or("fingerprint")?;
        DeviceRegistry::new(remote).enroll(
            &harw_node_listener::DeviceRecord::parse("device|device|tenant|operator|active|Test")
                .ok_or("device")?,
        )?;
        let pins = format!("device|{}\n", data_encoding::HEXLOWER.encode(&key));
        let memberships = json!({"version": 1, "revision": 1, "bindings": [{
            "user": "u_11111111111111111111111111111111",
            "device": {
                "node": "device", "device": "device", "tenant": "tenant",
                "fingerprint": recipient.scope.recipient_fingerprint,
            },
            "issued_revision": 1, "revoked_revision": null,
        }]})
        .to_string();
        for (name, text) in [
            (crate::session_listener::PEERS_FILE, pins.as_str()),
            ("user-device-membership-v1.lock", ""),
            ("user-device-membership-v1.json", memberships.as_str()),
        ] {
            harw_fsutil::write_atomic(
                &remote.join(name),
                text.as_bytes(),
                AtomicWriteOptions::private(),
            )?;
        }
        Ok(recipient)
    }

    #[test]
    fn an_ended_or_unreadable_role_is_not_a_revocation() -> TestResult {
        let root = tempfile::tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        let recipients = [enrolled(root.path())?];
        let registry = DeviceRegistry::new(root.path());
        let device = harw_types::DeviceId::try_from_str("device")?;
        let mut authority = Authority::default();
        let mut state = || -> Result<Option<RecipientState>> {
            Ok(rows(&mut authority, root.path(), &recipients, NOW)?
                .and_then(|rows| rows.first().map(|row| row.state)))
        };
        assert_eq!(state()?, Some(RecipientState::Offline));
        registry.set_role_end(&device, Some(1))?;
        assert_eq!(state()?, None);
        registry.set_role_end(&device, None)?;
        assert_eq!(state()?, Some(RecipientState::Offline));

        // Damaged role ends withhold every role except owner.
        let ends = root.path().join("node-device-terms.json");
        harw_fsutil::write_atomic(&ends, b"damaged", AtomicWriteOptions::private())?;
        assert_eq!(state()?, None);
        std::fs::remove_file(&ends)?;

        // The end of another role hides no real revocation.
        registry.enroll(
            &harw_node_listener::DeviceRecord::parse("other|other|tenant|operator|active|Test")
                .ok_or("device")?,
        )?;
        registry.set_role_end(&harw_types::DeviceId::try_from_str("other")?, Some(1))?;
        assert_eq!(state()?, Some(RecipientState::Offline));
        assert_eq!(registry.mark_revoked(&device)?, 1);
        assert_eq!(state()?, Some(RecipientState::Revoked));
        Ok(())
    }

    #[test]
    fn only_the_same_launch_and_generation_reports_recipients() -> TestResult {
        let root = tempfile::tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        let directory = Directory(PrivateDirectory::open(root.path())?);
        let mut state = state();
        assert!(Observed::read(&directory, &state, true).is_none());
        let written = observed(&state, "roster");
        written.write(&directory)?;
        assert_eq!(
            Observed::read(&directory, &state, true).as_ref(),
            Some(&written)
        );
        assert!(Observed::read(&directory, &state, false).is_none());

        let mut report = json!({});
        describe(&mut report, &state, Some(&written));
        assert_eq!(report["recipients"][0]["state"], "staged");
        assert!(report["recipients"][1]["last_seen_ms"].is_null());
        assert_eq!(report["cutover_blocked_by"], json!(["bb"]));
        assert_eq!(report["recipient_roster_digest"], "roster");
        assert_eq!(report["recipients_observed_since_ms"], 7);
        let mut unknown = written.clone();
        unknown.rows = None;
        describe(&mut report, &state, Some(&unknown));
        assert!(report["recipients"].is_null() && report["cutover_blocked_by"].is_null());
        assert_eq!(report["recipient_roster_digest"], "roster");
        describe(&mut report, &state, None);
        assert!(report["recipient_roster_digest"].is_null());
        assert!(report["recipients_observed_since_ms"].is_null());

        state.boot = [90; 32];
        assert!(Observed::read(&directory, &state, true).is_none());
        state.boot = written.boot;
        state.generation += 1;
        assert!(Observed::read(&directory, &state, true).is_none());
        state.generation = written.generation;
        state.scope = [91; 32];
        assert!(Observed::read(&directory, &state, true).is_none());
        state.scope = written.scope;
        state.active_generation = state.generation;
        describe(&mut report, &state, Some(&written));
        assert_eq!(report["cutover_blocked_by"], json!([]));
        Ok(())
    }
}
