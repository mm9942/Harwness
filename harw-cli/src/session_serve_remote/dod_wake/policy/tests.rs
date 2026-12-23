use super::*;
use crate::{
    session_serve::private_dir,
    session_serve_remote::tests::{NoopDriver, fixture_key},
};
use harw_node_listener::DeviceRegistry;
use harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN;
use harw_session_host::{
    HostConfig, approvals::MemoryApprovals, record::RecordStore, replay::MemoryTranscripts,
};
use std::{
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt as _, fs::symlink},
};

type Test<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const MEMBERS: &str = "user-device-membership-v1.json";
const LOCK: &str = "user-device-membership-v1.lock";
const PHONE: [u8; ML_DSA_65_PUBLIC_KEY_LEN] = [7; ML_DSA_65_PUBLIC_KEY_LEN];
const GATEWAY: [u8; ML_DSA_65_PUBLIC_KEY_LEN] = [9; ML_DSA_65_PUBLIC_KEY_LEN];

fn grant() -> String {
    format!("tenant phone endpoint {}", ContentDigest::of(&PHONE))
}

fn read_grant() -> Test<DodReadGrant> {
    DodReadGrant::parse(&grant()).ok_or_else(|| "grant".into())
}

fn settings(directory: &Path) -> Test<Settings> {
    Ok(Settings {
        grant: read_grant()?,
        directory: directory.to_owned(),
        revision: ContentDigest::of(b"operator revision"),
    })
}

#[test]
fn opt_in_requires_the_complete_tuple_and_exact_read_grant() -> Test {
    let vars: [(&str, OsString); 4] = [
        (GRANT, grant().into()),
        (DIRECTORY, "/var/lib/wake".into()),
        (REVISION, "ab".repeat(32).into()),
        (READ, grant().into()),
    ];
    for mask in 0..16 {
        let parsed = Settings::parse(|name| {
            let i = vars.iter().position(|(key, _)| *key == name)?;
            (mask & (1 << i) != 0).then(|| vars[i].1.clone())
        });
        match mask {
            0 | 8 => assert!(parsed?.is_none()),
            15 => {
                let enabled = parsed?.ok_or("opt-in")?;
                assert!(enabled.grant.same_scope(&read_grant()?));
                assert_eq!(enabled.directory, Path::new("/var/lib/wake"));
                assert_eq!(enabled.revision.to_string(), "ab".repeat(32));
            }
            _ => assert!(matches!(parsed, Err(PortError::Revoked))),
        }
    }
    let bad: [(&str, OsString); 10] = [
        (GRANT, format!("{} extra", grant()).into()),
        (GRANT, OsString::from_vec(vec![0xff])),
        (READ, grant().replace("tenant", "foreign").into()),
        (READ, grant().replace("phone", "other").into()),
        (READ, grant().replace("endpoint", "peer").into()),
        (
            READ,
            format!("tenant phone endpoint {}", "bb".repeat(32)).into(),
        ),
        (REVISION, "00".repeat(32).into()),
        (REVISION, "AB".repeat(32).into()),
        (REVISION, "ab".repeat(31).into()),
        (DIRECTORY, "relative".into()),
    ];
    for (field, invalid) in bad {
        assert!(
            Settings::parse(|name| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, original)| {
                        if field == name {
                            invalid.clone()
                        } else {
                            original.clone()
                        }
                    })
            })
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn custody_must_be_disjoint_from_profiles_state_and_workspace() -> Test {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let config =
        RemoteServeConfig::new(&root.join("state"), &root.join("home"), &root.join("work"));
    let separate = root.join("custody");
    private_dir(&separate)?;
    let excluded = [&config.home, &config.state_dir, &config.cwd];
    for base in excluded {
        private_dir(&base.join("custody"))?;
    }
    settings(&separate)?.check_location(&config)?;
    for base in excluded {
        assert!(settings(base)?.check_location(&config).is_err());
        assert!(
            settings(&base.join("custody"))?
                .check_location(&config)
                .is_err()
        );
    }
    symlink(&separate, root.join("alias"))?;
    for path in [
        PathBuf::from("/"),
        root.clone(),
        root.join("missing"),
        root.join("alias"),
        root.join("home/../custody"),
    ] {
        assert!(settings(&path)?.check_location(&config).is_err());
    }
    Ok(())
}

struct Fixture {
    config: RemoteServeConfig,
    settings: Settings,
    host: SessionHost,
}

impl Fixture {
    fn new(root: &Path) -> Test<Self> {
        let root = root.canonicalize()?;
        let home = root.join("home");
        let remote = remote_state_dir(&home)?;
        private_dir(&remote)?;
        let cwd = root.join("work");
        private_dir(&cwd)?;
        let mut config = RemoteServeConfig::new(remote.parent().ok_or("state")?, &home, &cwd);
        let pins = format!("endpoint|{}\n", data_encoding::HEXLOWER.encode(&PHONE));
        fixture_key(&remote.join(PEERS_FILE), pins.as_bytes())?;
        config.peer_pins_digest = Some(*blake3::hash(pins.as_bytes()).as_bytes());
        fixture_key(
            &remote.join(REGISTRY_FILE),
            b"endpoint|phone|tenant|owner|active|Test\n",
        )?;
        fixture_key(&remote.join(LOCK), b"")?;
        let members = serde_json::json!({
            "version": 1, "revision": 1, "bindings": [{
                "user": "u_10000000000000000000000000000000",
                "device": {"node": "endpoint", "device": "phone", "tenant": "tenant",
                           "fingerprint": harw_node_transport::node_key_fingerprint(&PHONE)},
                "issued_revision": 1, "revoked_revision": null
            }]
        });
        fixture_key(&remote.join(MEMBERS), &serde_json::to_vec(&members)?)?;
        // Keep the host epoch independent when replacing just the enrollment directory.
        let host = SessionHost::open(
            HostConfig::new(root.join("host")),
            Arc::new(NoopDriver),
            Arc::new(MemoryTranscripts::new()),
            Arc::new(MemoryApprovals::new()),
        )?;
        host.install_user_memberships(Arc::new(Registry::open(remote)?))?;
        let settings = settings(&root.join("custody"))?;
        private_dir(&settings.directory)?;
        settings.check_location(&config)?;
        host.install_dod_read(read_grant()?, Arc::new(|_, _| Err(PortError::Revoked)))?;
        host.install_dod_wake(read_grant()?, Arc::new(|_, _, _| Err(PortError::Revoked)))?;
        Ok(Self {
            config,
            settings,
            host,
        })
    }

    fn open(&self) -> Test<Policy> {
        let pins = Arc::new(PeerPolicyGate::open(&self.config)?);
        Ok(Policy::open(&self.config, &self.settings, pins)?)
    }

    fn assert_effect(&self, policy: &Policy, allowed: bool) {
        let mut calls = 0usize;
        let result = policy.with_owner(&self.host, &mut || {
            calls += 1;
            Ok(())
        });
        assert_eq!(result.is_ok(), allowed);
        assert_eq!(calls, usize::from(allowed));
    }
}

#[test]
fn binding_tracks_service_identity_epoch_and_operator_revision() -> Test {
    let temp = tempfile::tempdir()?;
    let fx = Fixture::new(temp.path())?;
    let policy = fx.open()?;
    fx.assert_effect(&policy, true);
    let revision = fx.settings.revision;
    let node = NodeId::try_from_str("gateway")?;
    let epoch = fx.host.epoch();
    let original = policy.binding(revision, &node, &GATEWAY, epoch)?;
    for changed in [
        policy.binding(ContentDigest::of(b"next"), &node, &GATEWAY, epoch)?,
        policy.binding(revision, &NodeId::try_from_str("other")?, &GATEWAY, epoch)?,
        policy.binding(revision, &node, &PHONE, epoch)?,
        policy.binding(revision, &node, &GATEWAY, epoch + 1)?,
    ] {
        assert_ne!(original, changed);
    }
    assert!(policy.binding(revision, &node, &[], epoch).is_err());
    let mut reissued = policy.member.clone();
    reissued.issued_revision += 1;
    assert!(policy.check(&reissued).is_err());
    RecordStore::new(&temp.path().join("host")).next_epoch()?;
    fx.assert_effect(&policy, false);
    Ok(())
}

#[test]
fn a_standing_enrollment_ignores_restarts_but_no_changed_identity() -> Test {
    let temp = tempfile::tempdir()?;
    let fx = Fixture::new(temp.path())?;
    let mut policy = fx.open()?;
    let revision = fx.settings.revision;
    let node = NodeId::try_from_str("gateway")?;
    let original = policy.consent(revision, &node, &GATEWAY)?;
    assert_ne!(
        original,
        policy.binding(revision, &node, &GATEWAY, fx.host.epoch())?
    );
    let path = fx.config.remote_dir().join(REGISTRY_FILE);
    let replacement = fx.config.remote_dir().join("replacement");
    fixture_key(&replacement, &fs::read(&path)?)?;
    fs::rename(replacement, path)?;
    assert_eq!(original, fx.open()?.consent(revision, &node, &GATEWAY)?);
    for changed in [
        policy.consent(ContentDigest::of(b"next"), &node, &GATEWAY)?,
        policy.consent(revision, &NodeId::try_from_str("other")?, &GATEWAY)?,
        policy.consent(revision, &node, &PHONE)?,
    ] {
        assert_ne!(original, changed);
    }
    assert!(policy.consent(revision, &node, &[]).is_err());
    policy.member.issued_revision += 1;
    assert_ne!(original, policy.consent(revision, &node, &GATEWAY)?);
    Ok(())
}

#[test]
fn only_a_definite_loss_ends_a_consent_of_a_failed_start() -> Test {
    let temp = tempfile::tempdir()?;
    let fx = Fixture::new(temp.path())?;
    let ended = || Policy::owner_ended(&fx.config, &fx.settings);
    let policy = fx.open()?;
    assert!(!ended() && !policy.owner_lost());

    let path = fx.config.remote_dir().join(MEMBERS);
    let valid = fs::read(&path)?;
    fs::write(&path, b"{")?;
    assert!(fx.open().is_err());
    assert!(!ended() && !policy.owner_lost());

    let mut members: serde_json::Value = serde_json::from_slice(&valid)?;
    members["revision"] = 2.into();
    members["bindings"][0]["revoked_revision"] = 2.into();
    fs::write(&path, serde_json::to_vec(&members)?)?;
    assert!(ended() && policy.owner_lost() && !policy.adopt());
    fs::write(&path, &valid)?;
    assert!(!ended() && !policy.owner_lost());

    let devices = DeviceRegistry::new(&fx.config.remote_dir());
    devices.set_tier(&policy.member.device, PermissionTier::Operator)?;
    assert!(ended() && policy.owner_lost() && !policy.adopt());
    Ok(())
}

#[test]
fn identical_replacements_and_a_directory_swap_retire_consent() -> Test {
    let temp = tempfile::tempdir()?;
    let fx = Fixture::new(temp.path())?;
    let remote = fx.config.remote_dir();
    let node = NodeId::try_from_str("gateway")?;
    let bind =
        |policy: &Policy| policy.binding(fx.settings.revision, &node, &GATEWAY, fx.host.epoch());
    for file in [REGISTRY_FILE, PEERS_FILE, MEMBERS] {
        let prior = fx.open()?;
        fx.assert_effect(&prior, true);
        let old = bind(&prior)?;
        let replacement = remote.join("replacement");
        fixture_key(&replacement, &fs::read(remote.join(file))?)?;
        fs::rename(replacement, remote.join(file))?;
        assert!(!prior.same_enrollment());
        fx.assert_effect(&prior, false);
        assert_ne!(old, bind(&fx.open()?)?);
    }
    let prior = fx.open()?;
    let old = bind(&prior)?;
    let moved = temp.path().join("moved");
    fs::rename(&remote, &moved)?;
    private_dir(&remote)?;
    for name in [REGISTRY_FILE, PEERS_FILE, MEMBERS, LOCK] {
        fixture_key(&remote.join(name), &fs::read(moved.join(name))?)?;
    }
    assert!(!prior.same_enrollment());
    fx.assert_effect(&prior, false);
    assert_ne!(old, bind(&fx.open()?)?);
    Ok(())
}

#[test]
fn membership_revocation_and_pin_mismatch_block_new_and_existing_authority() -> Test {
    let temp = tempfile::tempdir()?;
    let mut fx = Fixture::new(temp.path())?;
    let original = fx.open()?;
    fx.settings.grant = DodReadGrant::parse(&format!(
        "tenant phone endpoint {}",
        ContentDigest::of(&GATEWAY)
    ))
    .ok_or("different pin")?;
    assert!(fx.open().is_err());
    fx.settings.grant = read_grant()?;
    let path = fx.config.remote_dir().join(MEMBERS);
    let mut members: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    members["revision"] = 2.into();
    members["bindings"][0]["revoked_revision"] = 2.into();
    fs::write(path, serde_json::to_vec(&members)?)?;
    fx.assert_effect(&original, false);
    assert!(fx.open().is_err());
    Ok(())
}

#[test]
fn demotion_restoration_and_live_revocation_fence_the_effect() -> Test {
    let temp = tempfile::tempdir()?;
    let fx = Fixture::new(temp.path())?;
    let policy = fx.open()?;
    let devices = DeviceRegistry::new(&fx.config.remote_dir());
    let device = &policy.member.device;
    devices.set_tier(device, PermissionTier::Operator)?;
    fx.assert_effect(&policy, false);
    assert!(fx.open().is_err());
    devices.set_tier(device, PermissionTier::Owner)?;
    fx.assert_effect(&policy, false);
    let restored = fx.open()?;
    fx.assert_effect(&restored, true);
    fx.host.revoke_device(device);
    fx.assert_effect(&restored, false);
    Ok(())
}
