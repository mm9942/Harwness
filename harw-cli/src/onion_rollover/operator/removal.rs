//! Explicit removal of one lost additional recipient while the controller is
//! stopped. Nothing here runs on its own and no other recipient, authority or
//! signed record changes. The removed device needs a new enrollment.
use super::*;
use crate::{admin::membership::Registry, session_listener::decode_hex};
use data_encoding::HEXLOWER;
use serde_json::{Value, json};

const ROSTER: &str = "required-recipients-v1.json";
const MAX: u64 = 128 * 1024;
const INVALID: &str = "recipient removal does not match the stopped Client controller";
/// Only the start of the controller settles a pending offer or decision, and it
/// checks every required recipient first.
const UNFINISHED: &str = "an unfinished rotation prevents the removal; only a controller start with all required recipients still current settles it, and there is no offline abort";
const CHANGED: &str = "recipient removal review changed; repeat the preview";
const NOTICE: &str = "Journal und Schlüssel des entfernten Empfängers bleiben auf diesem Gerät. Das Gerät braucht eine neue Registrierung.";

/// The approved roster as `policy::Roster` stores it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Approved {
    version: u16,
    primary: Digest,
    revision: u64,
    remote: PathBuf,
    principals: Vec<Digest>,
    required: Vec<Digest>,
}

fn contents(file: &File) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| INVALID)?;
    if bytes.len() as u64 > MAX {
        return Err(INVALID);
    }
    Ok(bytes)
}

/// The current principals of exactly these recipients, encoded like the
/// approved roster. `policy::Roster::refresh` repeats this check with its own
/// locks. Here it only prevents a half finished removal.
fn principals(remote: &PrivateDirectory, scopes: &[&RouteScope]) -> Result<Vec<Digest>> {
    let refused = "a remaining recipient changed or its membership is unavailable";
    let registry = Registry::open(remote.path.clone()).map_err(|_| refused)?;
    let names = scopes
        .iter()
        .map(|scope| scope.recipient_node.as_str())
        .collect::<Vec<_>>();
    let (_reader, _, rows) = registry.rollover_memberships(&names).map_err(|_| refused)?;
    scopes
        .iter()
        .zip(rows)
        .map(|(scope, (member, record))| {
            if scope.tenant != member.tenant.as_str()
                || scope.recipient_fingerprint != member.key_fingerprint
                || scope.enrollment_revision != member.issued_revision
            {
                return Err(refused);
            }
            let bytes = serde_json::to_vec(&(
                "harw:required-recipient:v1",
                member.tenant,
                member.user_id,
                member.node,
                member.device,
                member.key_fingerprint,
                member.issued_revision,
                record.tier,
                record.approve_optin,
            ))
            .map_err(|_| refused)?;
            Ok(digest(&bytes))
        })
        .collect()
}

/// A Commit that the removed recipient never confirmed. The key of its prior
/// version must not become disposable through the removal.
struct Unconfirmed {
    generation: u64,
    prior: RouteVersion,
    record: Digest,
}

fn unconfirmed(role: &Participant, main: &View) -> Result<Vec<Unconfirmed>> {
    let mut current = role.clone();
    current.provision = false;
    current.reconcile = false;
    let own = current.open()?.journal.current()?;
    let mut rows = Vec::new();
    for state in main.completed.iter() {
        let offer = &state.offer.offer;
        let decision = &state.decision.as_ref().ok_or(INVALID)?.decision;
        if !matches!(decision.kind, DecisionKind::Commit { .. })
            || offer.candidate.generation <= role.genesis_high_water
        {
            continue;
        }
        let confirmed = own.completed.iter().any(|entry| {
            entry.offer.offer.candidate == offer.candidate
                && same_outcome(entry.decision.as_ref(), state.decision.as_ref())
                && entry.progress.committed == entry.progress.required
        });
        if !confirmed {
            rows.push(Unconfirmed {
                generation: offer.candidate.generation,
                prior: offer.prior.clone(),
                record: decision.commitment().map_err(|_| INVALID)?,
            });
        }
    }
    Ok(rows)
}

/// The caller owns the operator lease of the stopped controller. Without
/// `confirm` this only returns the review. The roster is written first and the
/// configuration last. In between the controller refuses to start, and the
/// same command finishes the removal after a new preview.
pub(in crate::onion_rollover) fn remove(
    directory: &Path,
    path: &Path,
    label: &str,
    confirm: Option<&str>,
) -> Result<Value> {
    let settings = PrivateDirectory::open(path.parent().ok_or(INVALID)?)?;
    let name = path.file_name().and_then(OsStr::to_str).ok_or(INVALID)?;
    let file = settings.file(name)?.ok_or(INVALID)?;
    let bytes = contents(&file)?;
    let config = Controller::decode(&bytes)?;
    let mut updated: Value = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    if updated["operator"]["directory"].as_str().map(Path::new) != Some(directory) {
        return Err("the configuration belongs to another operator directory");
    }
    let key = decode_hex(&config.authority_public_key_hex).ok_or(INVALID)?;
    let anchor = config
        .genesis
        .anchor(&config.scope, digest(&key))
        .map_err(|_| INVALID)?;
    let floor = config
        .retained_checkpoint
        .unwrap_or_else(|| store::checkpoint(anchor, anchor, anchor, 1, None));
    let primary = Journal::open(
        &config.journal_directory,
        LocatorSigner::open(&config.authority_directory, config.scope.clone(), key)?,
        config.genesis.clone(),
        floor,
        false,
    )?;
    let controller = primary.directory();
    let idle = || -> Result<()> {
        if controller.file("controller-v1.withdrawn")?.is_some() {
            return Err("withdrawn service requires independent re-enrollment");
        }
        if controller.file(wal::NAME)?.is_some() {
            return Err(UNFINISHED);
        }
        Ok(())
    };
    idle()?;
    let main = primary.current()?;
    if main.pending.is_some() {
        return Err(UNFINISHED);
    }

    if recipient_label(&config.scope)? == label {
        return Err("the primary recipient cannot be removed; it needs a new enrollment");
    }
    let labels = config
        .recipients
        .iter()
        .map(|role| recipient_label(&role.scope))
        .collect::<Result<Vec<_>>>()?;
    let Some(index) = labels.iter().position(|known| known == label) else {
        if confirm.is_some() {
            return Err("this recipient is not part of the controller configuration");
        }
        // A blocked controller cannot start and report the labels itself.
        let known = config
            .recipients
            .iter()
            .zip(&labels)
            .map(|(role, label)| json!({"label": label, "device": role.scope.recipient_node}));
        return Ok(json!({
            "operation": "retire_recipient", "request_saved": false,
            "recipient_known": false, "removable_recipients": known.collect::<Vec<_>>(),
        }));
    };
    let role = config.recipients.get(index).ok_or(INVALID)?;
    let mut remaining = config.recipients.clone();
    remaining.remove(index);
    if remaining.is_empty() {
        // Without a roster the primary is checked against its original policy
        // revision, which later enrollments have already passed.
        return Err(
            "the last additional recipient cannot be removed; enroll its replacement first with node rollover-recipient",
        );
    }

    let read_roster =
        || -> Result<Approved> { wal::read::<Approved>(controller, ROSTER, 8192)?.ok_or(INVALID) };
    let approved = read_roster()?;
    let mut required = config
        .recipients
        .iter()
        .map(Participant::identity)
        .collect::<Result<Vec<_>>>()?;
    let complete = approved.required == required;
    required.remove(index);
    // Only the roster was written before a crash.
    let resumed = approved.required == required;
    if approved.version != VERSION
        || approved.primary != anchor
        || approved.principals.len() != approved.required.len() + 1
        || !(complete || resumed)
    {
        return Err(INVALID);
    }
    let mut reduced = approved.clone();
    if complete {
        reduced.required = required;
        reduced.principals.remove(index + 1);
    }
    let remote = PrivateDirectory::open(&approved.remote)?;
    let scopes = std::iter::once(&config.scope)
        .chain(remaining.iter().map(|role| &role.scope))
        .collect::<Vec<_>>();
    let unchanged = || -> Result<()> {
        if principals(&remote, &scopes)? != reduced.principals {
            return Err("a remaining recipient changed or its membership is unavailable");
        }
        Ok(())
    };
    unchanged()?;
    let open = unconfirmed(role, &main)?;

    let next = remaining
        .iter()
        .cloned()
        .map(|mut role| {
            role.provision = false;
            role.reconcile = false;
            role
        })
        .collect::<Vec<_>>();
    updated["recipients"] = serde_json::to_value(&next).map_err(|_| INVALID)?;
    updated["provision"] = false.into();
    updated["reconcile"] = false.into();
    updated["retained_checkpoint"] = json!(main.checkpoint);
    let image = serde_json::to_vec(&updated).map_err(|_| INVALID)?;
    Controller::decode(&image)?;

    let before = roster_digest(
        std::iter::once(&config.scope).chain(config.recipients.iter().map(|role| &role.scope)),
    )?;
    let mut report = json!({
        "operation": "retire_recipient", "recipient": label,
        "device": role.scope.recipient_node,
        "recipient_roster_digest": before,
        "next_recipient_roster_digest": roster_digest(scopes.iter().copied())?,
        "required": scopes.len(), "generation": main.active.generation,
        "checkpoint_hex": HEXLOWER.encode(&main.checkpoint),
        "unconfirmed_generations": open.iter().map(|row| row.generation).collect::<Vec<_>>(),
        "held_key_generations": open.iter().map(|row| row.prior.generation).collect::<Vec<_>>(),
        "resumed": resumed, "notice": NOTICE,
    });
    let token = opaque((
        "harw.rollover.recipient-removal/v1",
        &report,
        digest(&bytes),
        digest(&image),
        &approved,
    ))?;
    let Some(provided) = confirm else {
        report["review"] = token.into();
        report["request_saved"] = false.into();
        return Ok(report);
    };
    if provided != token {
        return Err(CHANGED);
    }

    settings.still_owned()?;
    let current = settings.file(name)?.ok_or(CHANGED)?;
    if contents(&current)? != bytes
        || !settings.same_file(name, &file)?
        || primary.current()?.revision != main.revision
        || read_roster()? != approved
    {
        return Err(CHANGED);
    }
    idle()?;
    unchanged()?;
    for row in &open {
        retention::hold(controller, anchor, &row.prior, row.record)?;
    }
    if complete {
        wal::write(controller, ROSTER, &reduced)?;
    }
    let (_, roster, _locks) =
        policy::Roster::refresh(controller, &remote, &config.scope, anchor, &remaining)?;
    roster.install(controller)?;
    wal::write(&settings, name, &updated)?;
    if wal::read::<Value>(&settings, name, MAX)?.as_ref() != Some(&updated) {
        return Err(CHANGED);
    }
    report["request_saved"] = true.into();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_node_listener::{DeviceRecord, DeviceRegistry};
    use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, node_key_fingerprint};
    use harw_protocol::onion_rollover::CommittedAck;
    use std::os::unix::fs::PermissionsExt as _;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
    const FIRST: &str = "aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaea37ead.onion:443";
    const THIRD: &str = "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:443";

    fn private(root: &Path, name: &str) -> TestResult<PathBuf> {
        let path = root.join(name);
        std::fs::create_dir(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }

    /// One enrolled device with a signed Commit from generation 1 to 3.
    fn participant(root: &Path, id: u8, joined: Option<Digest>) -> TestResult<Participant> {
        let authority_directory = private(root, &format!("authority-{id}"))?;
        let journal_directory = private(root, &format!("journal-{id}"))?;
        let recovery_directory = private(root, &format!("export-{id}"))?;
        let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
        let public = key.public_key().as_ref().to_vec();
        harw_fsutil::write_atomic(
            &authority_directory.join(KEY_FILE),
            key.to_pkcs8v1()?.as_ref(),
            harw_fsutil::AtomicWriteOptions::private(),
        )?;
        let peer = vec![id; ML_DSA_65_PUBLIC_KEY_LEN];
        let scope = RouteScope {
            deployment: "deployment".into(),
            service: CLIENT_ONION_SERVICE.into(),
            plane: RolloverPlane::Client,
            node: "server".into(),
            tenant: "tenant".into(),
            recipient_node: format!("device-{id}"),
            recipient_fingerprint: node_key_fingerprint(&peer).ok_or("fingerprint")?,
            transport_fingerprint: [93; 32],
            enrollment_revision: u64::from(id),
            policy_revision: u64::from(id),
            authority_id: format!("authority-{id}"),
            authority_version: 1,
        };
        let genesis = RouteVersion {
            generation: 1,
            locator: FIRST.into(),
        };
        let anchor = genesis.anchor(&scope, digest(&public))?;
        let mut journal = Journal::open(
            &journal_directory,
            LocatorSigner::open(&authority_directory, scope.clone(), public.clone())?,
            genesis.clone(),
            store::checkpoint(anchor, anchor, anchor, 1, None),
            true,
        )?;
        let view = journal.backup_fixture_cutover(&THIRD.parse()?)?;
        let joined = joined.unwrap_or(anchor);
        Ok(Participant {
            scope,
            recipient_public_key_hex: HEXLOWER.encode(&peer),
            authority_public_key_hex: HEXLOWER.encode(&public),
            authority_directory,
            journal_directory,
            recovery_directory,
            genesis,
            joined_record: joined,
            genesis_high_water: 1,
            joined_lineage: joined,
            retained_checkpoint: view.checkpoint,
            provision: false,
            reconcile: false,
        })
    }

    struct Fixture {
        _root: tempfile::TempDir,
        operator: PathBuf,
        config: PathBuf,
        remote: PathBuf,
        anchor: Digest,
        main: Participant,
        others: Vec<Participant>,
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let root = tempfile::tempdir()?;
            let remote = private(root.path(), "remote")?;
            let main = participant(root.path(), 1, None)?;
            let anchor = main.joined_record;
            let others = vec![
                participant(root.path(), 2, Some(anchor))?,
                participant(root.path(), 3, Some(anchor))?,
            ];
            let roles = std::iter::once(&main).chain(&others).collect::<Vec<_>>();
            let mut rows = Vec::new();
            let mut pins = String::new();
            for role in &roles {
                let node = &role.scope.recipient_node;
                let record =
                    DeviceRecord::parse(&format!("{node}|{node}|tenant|operator|active|Test"))
                        .ok_or("device")?;
                DeviceRegistry::new(&remote).enroll(&record)?;
                rows.push(json!({
                    "user": "u_11111111111111111111111111111111",
                    "device": {
                        "node": node, "device": node, "tenant": "tenant",
                        "fingerprint": role.scope.recipient_fingerprint,
                    },
                    "issued_revision": role.scope.enrollment_revision, "revoked_revision": null,
                }));
                pins.push_str(&format!("{node}|{}\n", role.recipient_public_key_hex));
            }
            harw_fsutil::write_atomic(
                &remote.join(crate::session_listener::PEERS_FILE),
                pins.as_bytes(),
                harw_fsutil::AtomicWriteOptions::private(),
            )?;
            let owner = PrivateDirectory::open(&remote)?;
            wal::write(&owner, "user-device-membership-v1.lock", &1)?;
            wal::write(
                &owner,
                "user-device-membership-v1.json",
                &json!({"version": 1, "revision": 3, "bindings": rows}),
            )?;
            let scopes = roles.iter().map(|role| &role.scope).collect::<Vec<_>>();
            wal::write(
                &PrivateDirectory::open(&main.journal_directory)?,
                ROSTER,
                &Approved {
                    version: VERSION,
                    primary: anchor,
                    revision: 3,
                    remote: remote.clone(),
                    principals: principals(&owner, &scopes)?,
                    required: others
                        .iter()
                        .map(Participant::identity)
                        .collect::<Result<_>>()?,
                },
            )?;
            let operator = root.path().join("operator");
            let settings = private(root.path(), "settings")?;
            wal::write(
                &PrivateDirectory::open(&settings)?,
                "controller.json",
                &json!({
                    "version": VERSION, "scope": main.scope,
                    "recipient_public_key_hex": main.recipient_public_key_hex,
                    "authority_public_key_hex": main.authority_public_key_hex,
                    "authority_directory": main.authority_directory,
                    "journal_directory": main.journal_directory,
                    "genesis": main.genesis, "retained_checkpoint": main.retained_checkpoint,
                    "recipients": others,
                    "operator": {
                        "directory": operator, "generation": 4, "nickname": "fourth",
                        "state": root.path().join("state-4"),
                        "cache": root.path().join("cache-4"),
                        "offer_lifetime_ms": 60_000, "drain_ms": 30_000,
                    },
                    "publications": [{
                        "locator": THIRD, "nickname": "third",
                        "state": root.path().join("state-3"),
                        "cache": root.path().join("cache-3"),
                    }],
                }),
            )?;
            Ok(Self {
                _root: root,
                operator,
                config: settings.join("controller.json"),
                remote,
                anchor,
                main,
                others,
            })
        }

        fn remove(&self, label: &str, confirm: Option<&str>) -> Result<Value> {
            remove(&self.operator, &self.config, label, confirm)
        }

        fn label(&self, index: usize) -> Result<String> {
            recipient_label(&self.others[index].scope)
        }

        fn journal(&self) -> Result<PrivateDirectory> {
            PrivateDirectory::open(&self.main.journal_directory)
        }

        fn roster(&self) -> Result<Approved> {
            wal::read(&self.journal()?, ROSTER, 8192)?.ok_or("roster")
        }

        fn revoke(&self, index: usize) -> TestResult {
            let registry = DeviceRegistry::new(&self.remote);
            let text = std::fs::read_to_string(registry.path())?;
            let node = &self.others[index].scope.recipient_node;
            let from = format!("{node}|tenant|operator|active");
            assert!(text.contains(&from));
            let to = format!("{node}|tenant|operator|revoked");
            std::fs::write(registry.path(), text.replace(&from, &to))?;
            Ok(())
        }

        /// The next controller start accepts exactly this configuration.
        fn starts(&self) -> TestResult<bool> {
            let config = Controller::decode(&std::fs::read(&self.config)?)?;
            let primary = self.main.clone().open()?.journal;
            let peers =
                std::fs::read_to_string(self.remote.join(crate::session_listener::PEERS_FILE))?;
            let (verifier, _) = crate::session_listener::parse_peers(&peers);
            Ok(policy::Authorization::restore(&primary, &config.recipients, &verifier).is_ok())
        }
    }

    #[test]
    fn only_the_exact_review_removes_one_additional_recipient() -> TestResult {
        let fixture = Fixture::new()?;
        assert!(fixture.starts()?);
        let label = fixture.label(0)?;
        let before = std::fs::read(&fixture.config)?;
        let preview = fixture.remove(&label, None)?;
        assert_eq!(preview["request_saved"], false);
        assert_eq!(preview["required"], 2);
        assert_eq!(preview["unconfirmed_generations"], json!([3]));
        assert_eq!(preview["held_key_generations"], json!([1]));
        assert_ne!(
            preview["recipient_roster_digest"],
            preview["next_recipient_roster_digest"]
        );
        let token = preview["review"].as_str().ok_or("review")?;
        assert!(fixture.remove(&label, Some("wrong")).is_err());
        assert!(fixture.remove(&fixture.label(1)?, Some(token)).is_err());
        assert_eq!(std::fs::read(&fixture.config)?, before);
        assert_eq!(fixture.roster()?.required.len(), 2);
        assert!(!retention::load(&fixture.journal()?, fixture.anchor)?.is_held(1));

        let report = fixture.remove(&label, Some(token))?;
        assert_eq!(report["request_saved"], true);
        assert!(retention::load(&fixture.journal()?, fixture.anchor)?.is_held(1));
        let roster = fixture.roster()?;
        assert!(roster.required == [fixture.others[1].identity()?]);
        assert_eq!(roster.principals.len(), 2);
        let config = Controller::decode(&std::fs::read(&fixture.config)?)?;
        assert_eq!(config.recipients.len(), 1);
        assert!(config.recipients[0].identity()? == fixture.others[1].identity()?);
        assert!(fixture.starts()?);
        // Its own journal and key stay untouched.
        fixture.others[0].clone().open()?;
        assert!(fixture.remove(&label, Some(token)).is_err());
        // The remaining one is the last additional recipient.
        assert!(fixture.remove(&fixture.label(1)?, None).is_err());
        Ok(())
    }

    #[test]
    fn the_primary_and_foreign_or_pending_controllers_are_refused() -> TestResult {
        let fixture = Fixture::new()?;
        let primary = recipient_label(&fixture.main.scope)?;
        assert!(fixture.remove(&primary, None).is_err());
        let unknown = fixture.remove("unknown", None)?;
        assert_eq!(unknown["recipient_known"], false);
        assert_eq!(
            unknown["removable_recipients"][1]["label"],
            fixture.label(1)?
        );
        assert!(unknown.get("review").is_none());
        assert!(fixture.remove("unknown", Some("x")).is_err());
        let label = fixture.label(0)?;
        assert!(
            remove(
                &fixture.main.journal_directory,
                &fixture.config,
                &label,
                None
            )
            .is_err()
        );
        wal::write(&fixture.journal()?, wal::NAME, &1)?;
        assert_eq!(fixture.remove(&label, None).err(), Some(UNFINISHED));
        assert_eq!(fixture.roster()?.required.len(), 2);
        Ok(())
    }

    #[test]
    fn a_revoked_and_confirmed_recipient_can_still_be_removed() -> TestResult {
        let fixture = Fixture::new()?;
        {
            let mut own = fixture.others[0].clone().open()?.journal;
            let view = own.current()?;
            let state = view.active_handover().ok_or("missing commit")?;
            let decision = state.decision.as_ref().ok_or("missing decision")?;
            let ack = CommittedAck::from_transition(
                &state.offer.offer,
                &decision.decision,
                own.anchor()?,
            )?;
            let _recorded = own.confirm_committed(&ack)?;
        }
        fixture.revoke(0)?;
        assert!(!fixture.starts()?);
        let label = fixture.label(0)?;
        let preview = fixture.remove(&label, None)?;
        assert_eq!(preview["unconfirmed_generations"], json!([]));
        fixture.remove(&label, preview["review"].as_str())?;
        assert!(!retention::load(&fixture.journal()?, fixture.anchor)?.is_held(1));
        assert!(fixture.starts()?);
        Ok(())
    }

    #[test]
    fn a_crash_after_the_roster_write_is_finished_by_a_new_review() -> TestResult {
        let fixture = Fixture::new()?;
        let label = fixture.label(0)?;
        let first = fixture.remove(&label, None)?;
        let mut roster = fixture.roster()?;
        roster.required.remove(0);
        roster.principals.remove(1);
        wal::write(&fixture.journal()?, ROSTER, &roster)?;
        assert!(!fixture.starts()?);
        assert!(fixture.remove(&label, first["review"].as_str()).is_err());
        // No other removal can start from this position.
        assert!(fixture.remove(&fixture.label(1)?, None).is_err());
        let resumed = fixture.remove(&label, None)?;
        assert_eq!(resumed["resumed"], true);
        fixture.remove(&label, resumed["review"].as_str())?;
        assert!(retention::load(&fixture.journal()?, fixture.anchor)?.is_held(1));
        assert!(fixture.starts()?);
        Ok(())
    }

    #[test]
    fn a_changed_remaining_recipient_leaves_everything_in_place() -> TestResult {
        let fixture = Fixture::new()?;
        let label = fixture.label(0)?;
        let preview = fixture.remove(&label, None)?;
        let before = std::fs::read(&fixture.config)?;
        fixture.revoke(1)?;
        assert!(fixture.remove(&label, preview["review"].as_str()).is_err());
        assert!(fixture.remove(&label, None).is_err());
        assert_eq!(std::fs::read(&fixture.config)?, before);
        assert_eq!(fixture.roster()?.required.len(), 2);
        assert!(!retention::load(&fixture.journal()?, fixture.anchor)?.is_held(1));
        Ok(())
    }
}
