use super::*;
use crate::cli::{AdminAction, Cli, Command};
use clap::Parser as _;
use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const CLIENT: RolloverPlane = RolloverPlane::Client;
const INTERNAL: RolloverPlane = RolloverPlane::Internal;
const AGENT: &str = "agent-internal";

fn root() -> TestResult<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

fn call(directory: &Path, operation: &str) -> Result<Report> {
    let parsed = Cli::try_parse_from([
        "harw",
        "admin",
        "onion-locator-authorities",
        "--directory",
        directory.to_str().ok_or("test path is not UTF-8")?,
        operation,
    ])
    .map_err(|_| "authority CLI parse failed")?;
    let Some(Command::Admin {
        action: AdminAction::OnionLocatorAuthorities { options },
    }) = parsed.command
    else {
        return Err("wrong authority CLI command");
    };
    options.execute()
}

fn scope(pin: &Pin, plane: RolloverPlane) -> RouteScope {
    RouteScope {
        plane,
        deployment: "test-deployment".into(),
        service: match plane {
            CLIENT => CLIENT_ONION_SERVICE,
            INTERNAL => AGENT,
        }
        .into(),
        node: "host".into(),
        transport_fingerprint: [1; 32],
        tenant: "tenant".into(),
        recipient_node: "recipient".into(),
        recipient_fingerprint: [2; 32],
        enrollment_revision: 10,
        policy_revision: 11,
        authority_id: pin.authority_id.clone(),
        authority_version: pin.authority_version,
    }
}

fn public(pin: &Pin) -> TestResult<Vec<u8>> {
    Ok(HEXLOWER.decode(pin.authority_public_key_hex.as_bytes())?)
}

#[test]
fn fresh_offline_pair_reopens_under_both_controllers_and_never_replaces_keys() -> TestResult {
    let root = root()?;
    let path = root.path().join("deployment");
    assert!(call(&path, "inspect").is_err());
    assert!(!path.exists());
    let report = call(&path, "provision")?;
    assert_ne!(
        report.client.authority_public_key_hex,
        report.internal.authority_public_key_hex
    );
    assert_ne!(report.client.authority_id, report.internal.authority_id);
    let json = serde_json::to_value(&report)?;
    assert_eq!(json.as_object().ok_or("expected report")?.len(), 2);
    for (plane, pin, field) in [
        (CLIENT, &report.client, "client"),
        (INTERNAL, &report.internal, "internal"),
    ] {
        let directory = path.join(role_name(plane));
        let bytes = public(pin)?;
        assert_eq!(bytes.len(), AUTHORITY_KEY_BYTES);
        assert_eq!(
            pin.authority_fingerprint_hex,
            HEXLOWER.encode(&digest(&bytes))
        );
        assert_eq!(pin.authority_version, 1);
        assert_eq!(
            json[field].as_object().ok_or("expected public pin")?.len(),
            4
        );
        assert_eq!(fs::metadata(&directory)?.mode() & 0o777, 0o700);
        for name in [KEY_FILE, ROLE_FILE] {
            let file = fs::metadata(directory.join(name))?;
            assert_eq!(file.mode() & 0o777, 0o600);
            assert_eq!(file.nlink(), 1);
        }
        let enrolled = scope(pin, plane);
        let signer = match plane {
            CLIENT => LocatorSigner::open(&directory, enrolled, bytes.clone())?,
            INTERNAL => {
                LocatorSigner::open_scoped(&directory, enrolled, bytes.clone(), INTERNAL, AGENT)?
            }
        };
        assert_eq!(signer.public_key(), bytes.as_slice());
        signer.require_custody()?;
    }
    assert!(call(&path, "provision").is_err());
    assert!(call(&path, "inspect")? == report);
    assert_eq!(fs::read_dir(root.path())?.count(), 1);
    Ok(())
}

#[test]
fn wrong_plane_changed_role_and_missing_record_never_select_legacy_custody() -> TestResult {
    let root = root()?;
    let path = root.path().join("pair");
    let report = call(&path, "provision")?;
    let client = path.join(role_name(CLIENT));
    let pin = &report.client;
    let bytes = public(pin)?;
    let signer = LocatorSigner::open(&client, scope(pin, CLIENT), bytes.clone())?;
    assert!(
        LocatorSigner::open_scoped(
            &client,
            scope(pin, INTERNAL),
            bytes.clone(),
            INTERNAL,
            AGENT
        )
        .is_err()
    );
    let mut changed = scope(pin, CLIENT);
    changed.authority_version += 1;
    assert!(LocatorSigner::open(&client, changed, bytes.clone()).is_err());
    assert!(LocatorSigner::open(&client, scope(pin, CLIENT), public(&report.internal)?).is_err());
    let file = client.join(ROLE_FILE);
    let mut pair: Binding = serde_json::from_slice(&fs::read(&file)?)?;
    pair.internal = [4; 32];
    fs::write(&file, serde_json::to_vec(&pair)?)?;
    assert!(signer.require_custody().is_err());
    assert!(call(&path, "inspect").is_err());
    fs::rename(&file, client.join("saved-role"))?;
    assert!(signer.require_custody().is_err());
    let mut relabeled = scope(pin, CLIENT);
    relabeled.authority_id = "legacy".into();
    assert!(LocatorSigner::open(&client, relabeled, bytes.clone()).is_err());
    let moved = path.join("legacy");
    fs::rename(&client, &moved)?;
    assert!(LocatorSigner::open(&moved, scope(pin, CLIENT), bytes).is_err());
    Ok(())
}

#[test]
fn inspect_refuses_crossed_pairs_changed_permissions_and_key_aliases() -> TestResult {
    let root = root()?;
    let first = root.path().join("first");
    let second = root.path().join("second");
    call(&first, "provision")?;
    call(&second, "provision")?;
    let client = first.join(role_name(CLIENT));
    let key = client.join(KEY_FILE);
    fs::set_permissions(&key, fs::Permissions::from_mode(0o640))?;
    assert!(call(&first, "inspect").is_err());
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
    let alias = root.path().join("alias");
    fs::hard_link(&key, &alias)?;
    assert!(call(&first, "inspect").is_err());
    fs::remove_file(alias)?;
    let other = second.join(role_name(CLIENT));
    let original = root.path().join("original");
    fs::rename(&client, &original)?;
    symlink(&original, &client)?;
    assert!(call(&first, "inspect").is_err());
    fs::remove_file(&client)?;
    fs::rename(&other, &client)?;
    assert!(call(&first, "inspect").is_err());
    Ok(())
}

#[test]
fn refuses_unsafe_or_interrupted_destinations_before_installing_either_role() -> TestResult {
    let root = root()?;
    let path = root.path().join("keys");
    let alias = root.path().join("alias");
    symlink(&path, &alias)?;
    assert!(call(&alias, "provision").is_err());
    assert!(!path.exists());
    assert!(call(Path::new("relative"), "provision").is_err());
    assert!(call(&root.path().join("child/../keys"), "provision").is_err());
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o750))?;
    assert!(call(&path, "provision").is_err());
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
    let lock = File::open(root.path())?;
    lock.try_lock()?;
    assert!(call(&path, "provision").is_err());
    drop(lock);
    let pending = root
        .path()
        .join(format!("{PENDING}{}", HEXLOWER.encode(&digest(b"keys"))));
    fs::create_dir(&pending)?;
    assert!(call(&path, "provision").is_err());
    assert!(!path.exists());
    assert_eq!(fs::read_dir(&pending)?.count(), 0);
    Ok(())
}

#[test]
fn staged_material_cannot_be_enrolled_before_the_final_directory_rename() -> TestResult {
    let root = root()?;
    let path = root.path().join("pair");
    let report = call(&path, "provision")?;
    let pending = root
        .path()
        .join(format!("{PENDING}{}", HEXLOWER.encode(&digest(b"pair"))));
    fs::rename(&path, &pending)?;
    assert!(call(&pending, "inspect").is_err());
    assert!(call(&path, "provision").is_err());
    assert!(
        LocatorSigner::open(
            &pending.join(role_name(CLIENT)),
            scope(&report.client, CLIENT),
            public(&report.client)?
        )
        .is_err()
    );
    Ok(())
}
