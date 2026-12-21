//! Disposable, local Arti stores only. No bootstrap, authority daemon or network.

use std::{fs, os::unix::fs::symlink};

use harw_onion::{OnionServer, OnionServerConfig};
use harw_secrets::SecretRecord;

use super::{
    KEY_FILE, backup_dir,
    client::{self, Operation, SEALED, Service},
    key_path, private_dirs,
    sealed::Authority,
    write_private,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn owner() -> Result<tempfile::TempDir, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    private_dirs(dir.path())?;
    Ok(dir)
}

#[test]
fn offline_client_provision_is_fresh_only_and_pins_the_next_startup() -> TestResult {
    let home = owner()?;
    let path = home.path().join("client");
    let authority = Authority::fixture(8);
    let load = |action| client::prepare(home.path(), &path, &authority, Service::Client, action);
    let pin = load(Operation::Provision)?.config.expected_locator;
    assert!(pin.is_some());
    let sealed = backup_dir(&path).join(SEALED);
    let encrypted = fs::read(&sealed)?;
    let live = key_path(&path);
    let key = fs::read(&live)?;
    assert!(load(Operation::Provision).is_err());
    assert_eq!(load(Operation::Startup)?.config.expected_locator, pin);
    fs::remove_file(&live)?;
    assert!(load(Operation::Provision).is_err());
    assert!(!live.exists());
    assert_eq!(fs::read(&sealed)?, encrypted);
    assert_eq!(load(Operation::Restore)?.config.expected_locator, pin);
    assert_eq!(fs::read(&live)?, key);
    Ok(())
}

#[test]
fn encrypted_client_round_trip_checks_the_live_signer_lock_nonce_and_floor() -> TestResult {
    let home = owner()?;
    let path = home.path().join("client");
    let authority = Authority::fixture(8);
    let load = |action| client::prepare(home.path(), &path, &authority, Service::Client, action);
    let first = load(Operation::Startup)?;
    let expected = first
        .config
        .expected_locator
        .clone()
        .ok_or("missing first pin")?;
    let live = key_path(&path);
    let key = fs::read(&live)?;
    let backup = backup_dir(&path);
    let sealed = backup.join(SEALED);
    assert!(!backup.join(KEY_FILE).exists());
    let encoded = fs::read(&sealed)?;
    assert!(
        !encoded
            .windows(key.len())
            .any(|part| part == key.as_slice())
    );
    assert!(load(Operation::Backup).is_err());
    assert!(client::retire(home.path(), &path, &authority).is_err());
    drop(first);

    let one: SecretRecord = serde_json::from_slice(&encoded)?;
    load(Operation::Backup)?;
    let two: SecretRecord = serde_json::from_slice(&fs::read(&sealed)?)?;
    assert_ne!(one.nonce, two.nonce);
    assert_ne!(one.ciphertext, two.ciphertext);
    fs::remove_dir_all(path.join("state"))?;
    fs::remove_file(backup.join("locator"))?;
    assert!(
        client::prepare(
            home.path(),
            &path,
            &Authority::fixture(9),
            Service::Client,
            Operation::Restore
        )
        .is_err()
    );
    assert!(!live.exists());
    let restored = load(Operation::Restore)?;
    assert!(restored.config.expected_locator.as_ref() == Some(&expected));
    assert!(fs::read(&live)? == key);
    assert_eq!(
        fs::read(backup.join("locator"))?,
        fs::read(path.join("locator"))?
    );
    drop(restored);

    let slot = blake3::hash(path.as_os_str().as_encoded_bytes())
        .to_hex()
        .to_string();
    let custody = home.path().join(".onion-identity-custody").join(slot);
    fs::remove_file(&live)?;
    let floor = custody.join("floor.v3");
    let current = fs::read(&floor)?;
    fs::remove_file(&floor)?;
    assert!(load(Operation::Restore).is_err());
    assert!(load(Operation::Startup).is_err());
    assert!(!floor.exists());
    write_private(&floor, &current)?;
    fs::remove_file(custody.join("kek"))?;
    assert!(load(Operation::Restore).is_err());
    assert!(!live.exists());
    assert!(!custody.join("kek").exists());
    Ok(())
}

#[test]
fn restore_refuses_plaintext_corruption_aliases_foreign_stores_and_locator_changes() -> TestResult {
    let home = owner()?;
    let first = home.path().join("first");
    let second = home.path().join("second");
    let authority = Authority::fixture(2);
    let load = |path: &std::path::Path, action| {
        client::prepare(home.path(), path, &authority, Service::Client, action)
    };
    load(&first, Operation::Startup)?;
    load(&second, Operation::Startup)?;
    let path = backup_dir(&first).join(SEALED);
    let key = fs::read(key_path(&first))?;
    let original = fs::read(&path)?;
    fs::remove_file(key_path(&first))?;
    let mut damaged: SecretRecord = serde_json::from_slice(&original)?;
    damaged.ciphertext[0] ^= 0x80;
    for invalid in [
        key,
        fs::read(backup_dir(&second).join(SEALED))?,
        serde_json::to_vec(&damaged)?,
    ] {
        write_private(&path, &invalid)?;
        assert!(load(&first, Operation::Restore).is_err());
        assert!(!key_path(&first).exists());
    }
    write_private(&path, &original)?;
    let alias = home.path().join("hard-link");
    fs::hard_link(&path, &alias)?;
    assert!(load(&first, Operation::Restore).is_err());
    fs::remove_file(&alias)?;
    fs::rename(&path, &alias)?;
    symlink(&alias, &path)?;
    assert!(load(&first, Operation::Restore).is_err());
    fs::remove_file(&path)?;
    fs::rename(&alias, &path)?;
    write_private(&first.join("locator"), &fs::read(second.join("locator"))?)?;
    assert!(load(&first, Operation::Restore).is_err());
    assert!(!key_path(&first).exists());
    Ok(())
}

#[test]
fn retirement_fences_old_material_and_replayed_floor_before_restoring() -> TestResult {
    let home = owner()?;
    let path = home.path().join("client");
    let authority = Authority::fixture(3);
    let load = |action| client::prepare(home.path(), &path, &authority, Service::Client, action);
    let before = load(Operation::Startup)?.config.expected_locator;
    let slot = blake3::hash(path.as_os_str().as_encoded_bytes())
        .to_hex()
        .to_string();
    let floor = home
        .path()
        .join(".onion-identity-custody")
        .join(slot)
        .join("floor.v3");
    let old = fs::read(&floor)?;
    let old_key = fs::read(key_path(&path))?;
    let retired = client::retire(home.path(), &path, &authority)?;
    assert!(!key_path(&path).exists());
    assert!(
        !fs::read(&retired)?
            .windows(old_key.len())
            .any(|window| window == old_key.as_slice())
    );
    assert!(load(Operation::Restore).is_err());
    let active = load(Operation::Startup)?;
    assert_eq!(active.generation.get(), 2);
    assert!(active.config.expected_locator != before);
    drop(active);
    let live = key_path(&path);
    let backup = backup_dir(&path).join(SEALED);
    let new_backup = fs::read(&backup)?;
    write_private(&live, &old_key)?;
    assert!(load(Operation::Startup).is_err());
    fs::remove_file(&live)?;
    write_private(&backup, &fs::read(&retired)?)?;
    assert!(load(Operation::Restore).is_err());
    write_private(&backup, &new_backup)?;
    write_private(&floor, &old)?;
    assert!(load(Operation::Restore).is_err());
    assert!(!live.exists());
    Ok(())
}

#[test]
fn migration_requires_exact_live_arti_key_pin_and_generation_one() -> TestResult {
    let home = owner()?;
    let path = home.path().join("client");
    private_dirs(&path)?;
    let config = OnionServerConfig::new(path.join("state"), path.join("cache"));
    private_dirs(&config.state_dir)?;
    private_dirs(&config.cache_dir)?;
    let locator = OnionServer::provision_identity(&config)?;
    let live = key_path(&path);
    let key = fs::read(&live)?;
    let backup = backup_dir(&path);
    private_dirs(&backup)?;
    let raw = backup.join(KEY_FILE);
    write_private(&path.join("locator"), locator.to_string().as_bytes())?;
    write_private(&raw, b"wrong key")?;
    let load = |action| {
        client::prepare(
            home.path(),
            &path,
            &Authority::fixture(3),
            Service::Client,
            action,
        )
    };
    assert!(load(Operation::Startup).is_err());
    assert!(load(Operation::Migrate).is_err());
    assert!(raw.exists());
    write_private(&raw, &key)?;
    fs::remove_file(&live)?;
    assert!(load(Operation::Restore).is_err());
    assert!(load(Operation::Migrate).is_err());
    assert!(!live.exists());
    write_private(&live, &key)?;
    let migrated = load(Operation::Migrate)?;
    assert_eq!(migrated.generation.get(), 1);
    assert!(migrated.config.expected_locator.as_ref() == Some(&locator));
    assert!(!raw.exists());
    drop(migrated);
    fs::remove_file(&live)?;
    load(Operation::Restore)?;
    assert!(fs::read(live)? == key);
    Ok(())
}

#[test]
fn nested_arti_key_uses_its_parent_handle_and_rejects_replaced_ancestors() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    let root = owner()?;
    let live = super::sealed::directory(root.path())?;
    let path = "state/keystore/hss/harw-session/ks_hs_id.ed25519_expanded_private";
    assert!(super::sealed::read(&live, path, 128)?.is_none());
    let mut slot = live.try_clone()?;
    for name in ["state", "keystore", "hss", "harw-session"] {
        slot = super::sealed::child(&slot, std::path::Path::new(name), true)?;
    }
    super::sealed::write(&slot, KEY_FILE, b"synthetic nested key")?;
    let read = super::sealed::read(&live, path, 128)?.ok_or("nested key absent")?;
    assert_eq!(read.as_slice(), b"synthetic nested key");
    let parent = root.path().join("state/keystore");
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o750))?;
    assert!(super::sealed::read(&live, path, 128).is_err());
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))?;
    let old = root.path().join("moved");
    fs::rename(&parent, &old)?;
    symlink(old, parent)?;
    assert!(super::sealed::read(&live, path, 128).is_err());
    Ok(())
}
