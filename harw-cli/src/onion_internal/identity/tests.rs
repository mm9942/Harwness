use std::fs;

use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn settings(home: &Path) -> Result<Settings, Box<dyn std::error::Error>> {
    let settings = Settings {
        service_id: "internal-test".into(),
        node_id: NodeId::try_from_str("test-internal")?,
        directory: home.join("internal"),
        peers_file: home.join("pins"),
    };
    crate::onion_identity::private_dirs(home)?;
    crate::onion_identity::private_dirs(&settings.directory)?;
    Ok(settings)
}

#[test]
fn provision_backup_and_restore_bind_service_record_generation_and_signer() -> TestResult {
    let home = tempfile::tempdir()?;
    let settings = settings(home.path())?;
    let path = &settings.directory;
    let dir = sealed::directory(path)?;
    let _lock = identity_lock(&dir)?;
    assert!(identity_lock(&dir).is_err());
    let authority = Authority::fixture(6);
    let service = Service {
        home: home.path(),
        settings: &settings,
        dir: &dir,
        authority: &authority,
    };
    service.provision()?;
    let mut record = read_record(&dir)?;
    let key = fs::read(path.join(KEY_FILE))?;
    let before = fs::read(path.join(SEALED))?;
    assert!(
        !before
            .windows(key.len())
            .any(|window| window == key.as_slice())
    );
    assert!(!path.join(BACKUP_FILE).exists());
    service.backup(&record)?;
    assert!(fs::read(path.join(SEALED))? != before);

    fs::remove_dir_all(path.join("state"))?;
    let other = Authority::fixture(7);
    let wrong = Service {
        authority: &other,
        ..service
    };
    assert!(wrong.restore(&record).is_err());
    let foreign = Settings {
        service_id: "foreign".into(),
        node_id: settings.node_id.clone(),
        directory: settings.directory.clone(),
        peers_file: settings.peers_file.clone(),
    };
    assert!(
        Service {
            settings: &foreign,
            ..service
        }
        .restore(&record)
        .is_err()
    );
    record.locator_generation += 1;
    assert!(service.restore(&record).is_err());
    record.locator_generation -= 1;
    let original = record.locator.clone();
    let pin = record.locator()?;
    let port = if pin.locator().port() == 9999 {
        9443
    } else {
        9999
    };
    record.locator = OnionLocator::new(pin.locator().host(), port)?.to_string();
    assert!(service.restore(&record).is_err());
    record.locator = original;
    let digest = record.key_digest.clone();
    record.key_digest = blake3::hash(b"incorrect").to_hex().to_string();
    assert!(service.restore(&record).is_err());
    record.key_digest = digest;
    assert!(!path.join(KEY_FILE).exists());
    service.restore(&record)?;
    assert!(fs::read(path.join(KEY_FILE))? == key);
    fs::remove_file(path.join(RECORD_FILE))?;
    assert!(read_record(&dir).is_err());
    assert!(service.provision().is_err());
    Ok(())
}

#[test]
fn internal_migration_refuses_missing_live_key_then_replaces_only_a_verified_backup() -> TestResult
{
    let home = tempfile::tempdir()?;
    let settings = settings(home.path())?;
    let path = &settings.directory;
    let dir = sealed::directory(path)?;
    let _lock = identity_lock(&dir)?;
    let authority = Authority::fixture(7);
    let service = Service {
        home: home.path(),
        settings: &settings,
        dir: &dir,
        authority: &authority,
    };
    for name in ["state", "cache"] {
        sealed::child(&dir, Path::new(name), true)?;
    }
    let locator = OnionServer::provision_identity(&server_config(path))?;
    let key = secret_key(&dir, KEY_FILE)?;
    let record = IdentityRecord {
        version: 1,
        locator_generation: 1,
        locator: locator.to_string(),
        key_digest: blake3::hash(&key).to_hex().to_string(),
    };
    sealed::write(&dir, RECORD_FILE, toml::to_string(&record)?.as_bytes())?;
    sealed::write(&dir, BACKUP_FILE, b"wrong key")?;
    assert!(service.migrate(&record).is_err());
    sealed::write(&dir, BACKUP_FILE, &key)?;
    fs::remove_file(path.join(KEY_FILE))?;
    assert!(service.restore(&record).is_err());
    assert!(service.migrate(&record).is_err());
    assert!(path.join(BACKUP_FILE).exists());
    crate::onion_identity::write_private(&path.join(KEY_FILE), &key)?;
    service.migrate(&record)?;
    assert!(!path.join(BACKUP_FILE).exists());
    fs::remove_file(path.join(KEY_FILE))?;
    let saved = fs::read(path.join(SEALED))?;
    sealed::write(&dir, SEALED, &key)?;
    assert!(service.restore(&record).is_err());
    assert!(!path.join(KEY_FILE).exists());
    sealed::write(&dir, SEALED, &saved)?;
    service.restore(&record)?;
    assert!(fs::read(path.join(KEY_FILE))? == *key);
    Ok(())
}

#[test]
fn internal_rollback_floor_remains_independent_across_path_spellings_and_lost_keys() -> TestResult {
    let home = tempfile::tempdir()?;
    let configured = settings(home.path())?;
    let path = &configured.directory;
    let dir = sealed::directory(path)?;
    let _lock = identity_lock(&dir)?;
    let authority = Authority::fixture(8);
    let service = Service {
        home: home.path(),
        settings: &configured,
        dir: &dir,
        authority: &authority,
    };
    service.provision()?;
    let record = read_record(&dir)?;
    let alternate = Settings {
        service_id: configured.service_id.clone(),
        node_id: configured.node_id.clone(),
        directory: home.path().join("./internal//"),
        peers_file: configured.peers_file.clone(),
    };
    let alias = Service {
        settings: &alternate,
        ..service
    };
    alias.backup(&record)?;
    let original = fs::read(path.join(KEY_FILE))?;
    crate::onion_identity::write_private(&path.join(KEY_FILE), b"different live identity")?;
    assert!(service.restore(&record).is_err());
    assert_eq!(fs::read(path.join(KEY_FILE))?, b"different live identity");
    fs::remove_file(path.join(KEY_FILE))?;
    let slot = blake3::hash(path.as_os_str().as_encoded_bytes())
        .to_hex()
        .to_string();
    let custody = home.path().join(".onion-identity-custody").join(slot);
    let floor = custody.join("floor.v3");
    let retained = fs::read(&floor)?;
    fs::remove_file(&floor)?;
    assert!(alias.restore(&record).is_err());
    assert!(!path.join(KEY_FILE).exists());
    assert!(!floor.exists());
    crate::onion_identity::write_private(&floor, &retained)?;
    alias.restore(&record)?;
    assert!(fs::read(path.join(KEY_FILE))? == original);
    fs::remove_file(path.join(KEY_FILE))?;
    fs::remove_file(custody.join("kek"))?;
    assert!(service.restore(&record).is_err());
    assert!(!path.join(KEY_FILE).exists());
    assert!(!custody.join("kek").exists());
    Ok(())
}
