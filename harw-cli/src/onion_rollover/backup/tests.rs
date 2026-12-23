//! Disposable Arti keystores and a real signed journal. No bootstrap, live
//! registry, AuthHub daemon, or publication.
use super::*;
use crate::{
    cli::{AdminAction, Cli, Command},
    onion_identity::{private_dirs, write_private},
};
use clap::Parser as _;
use std::fs;

#[cfg(feature = "onion-internal-probe")]
mod group;

pub(super) type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(super) fn publication(root: &Path, nickname: &str) -> TestResult<Storage> {
    let path = root.join(nickname);
    let mut config = OnionServerConfig::new(path.join("state"), path.join("cache"));
    config.nickname = nickname.into();
    config.virtual_port = 443;
    for dir in [&path, &config.state_dir, &config.cache_dir] {
        private_dirs(dir)?;
    }
    Ok(Storage {
        locator: OnionServer::provision_identity(&config)?.to_string(),
        state: config.state_dir,
        cache: config.cache_dir,
        nickname: nickname.into(),
    })
}

fn exercise(plane: RolloverPlane, service: &str) -> TestResult {
    let root = tempfile::tempdir()?;
    let home = root.path();
    let signer = home.join("authority");
    let journal = home.join("journal");
    let marker = home.join("marker");
    let backup = home.join("encrypted");
    for path in [home, &signer, &journal, &marker, &backup] {
        private_dirs(path)?;
    }
    let key = PqdsaKeyPair::generate(&ML_DSA_87_SIGNING)?;
    let public = key.public_key().as_ref().to_vec();
    write_private(&signer.join(KEY_FILE), key.to_pkcs8v1()?.as_ref())?;
    let scope = RouteScope {
        deployment: "deployment".into(),
        service: service.into(),
        plane,
        node: "host".into(),
        transport_fingerprint: [1; 32],
        tenant: "tenant".into(),
        recipient_node: "peer".into(),
        recipient_fingerprint: [2; 32],
        enrollment_revision: 1,
        policy_revision: 1,
        authority_id: "controller".into(),
        authority_version: 1,
    };
    let open =
        || LocatorSigner::open_scoped(&signer, scope.clone(), public.clone(), plane, service);
    let one = publication(home, "first")?;
    let three = publication(home, "third")?;
    let genesis = RouteVersion {
        generation: 1,
        locator: one.locator.clone(),
    };
    let anchor = genesis.anchor(&scope, digest(&public))?;
    let first = store::checkpoint(anchor, anchor, anchor, 1, None);
    let retain = |active| -> TestResult {
        match plane {
            RolloverPlane::Client => ClientPublicationFence::managed(&marker, anchor)?
                .retain_active(active, |old| old == anchor)?,
            RolloverPlane::Internal => write_private(
                &marker.join("agent-onion-active-v1"),
                &[anchor, active].concat(),
            )?,
        }
        Ok(())
    };
    let inventory = |checkpoint| -> Result<_> {
        Ok(Inventory {
            signer: open()?,
            genesis: genesis.clone(),
            checkpoint,
            journal: journal.clone(),
            marker: marker.clone(),
            exchange: None,
            recipients: Vec::new(),
            plan: None,
            publications: vec![one.clone(), three.clone()],
        })
    };
    let mut command = Arguments {
        config: home.join("controller.json"),
        internal_probe: None,
        plane: if plane == RolloverPlane::Client {
            Plane::Client
        } else {
            Plane::Internal
        },
        service: service.into(),
        generation: 1,
        backup_directory: Some(backup.clone()),
        initialize: true,
        confirm: None,
        operation: Operation::Backup,
    };
    let apply = |options: &Arguments, checkpoint| -> Result<()> {
        options.execute(home, &marker, inventory(checkpoint)?, || Ok(()))
    };
    let busy = Journal::open(&journal, open()?, genesis.clone(), first, true)?;
    retain(anchor)?;
    assert!(apply(&command, first).is_err());
    drop(busy);
    apply(&command, first)?;
    assert!(apply(&command, first).is_err());
    command.initialize = false;
    let slot = blake3::Hash::from_bytes(hash((&marker, plane, service))?)
        .to_hex()
        .to_string();
    let file = |generation| backup.join(format!("managed-{slot}-{generation}.v3"));
    let old = fs::read(file(1))?;
    let _: harw_secrets::SecretRecord = serde_json::from_slice(&old)?;
    apply(&command, first)?;
    assert!(fs::read(file(1))? != old);
    let mut owner = Journal::open(&journal, open()?, genesis.clone(), first, false)?;
    let view = owner.backup_fixture_cutover(&three.locator.parse()?)?;
    assert_eq!(view.active.generation, 3);
    drop(owner);
    command.generation = 3;
    assert!(apply(&command, view.checkpoint).is_err());
    retain(view.active_record)?;
    assert!(apply(&command, first).is_err());
    apply(&command, view.checkpoint)?;
    let live = three.state.join("keystore/hss/third").join(ARTI_KEY);
    let expected = Zeroizing::new(fs::read(&live)?);
    let saved = fs::read(file(3))?;
    assert!(
        !saved
            .windows(expected.len())
            .any(|part| part == expected.as_slice())
    );
    fs::remove_file(&live)?;
    command.operation = Operation::Restore;
    write_private(&file(3), &old)?;
    assert!(apply(&command, view.checkpoint).is_err());
    assert!(!live.exists());
    write_private(&file(3), &saved)?;
    command.generation = 1;
    assert!(apply(&command, view.checkpoint).is_err());
    command.generation = 3;
    let mut changed = inventory(view.checkpoint)?;
    changed.signer.scope.authority_version += 1;
    assert!(command.execute(home, &marker, changed, || Ok(())).is_err());
    assert!(!live.exists());
    apply(&command, view.checkpoint)?;
    assert!(fs::read(&live)? == *expected);
    write_private(&live, b"conflict")?;
    assert!(apply(&command, view.checkpoint).is_err());
    assert!(fs::read(&live)? == b"conflict");
    fs::remove_file(&live)?;
    fs::remove_file(home.join(managed::DIRECTORY).join(slot).join("floor.v3"))?;
    assert!(apply(&command, view.checkpoint).is_err());
    assert!(!live.exists());
    Ok(())
}

#[test]
fn signed_client_backup_rejects_replaced_key_and_stale_generation() -> TestResult {
    exercise(RolloverPlane::Client, CLIENT_ONION_SERVICE)
}

#[cfg(feature = "onion-internal-probe")]
#[test]
fn signed_internal_backup_requires_current_service_floor_and_marker() -> TestResult {
    exercise(RolloverPlane::Internal, "agent-internal")
}

#[test]
fn managed_identity_cli_selects_exact_generation_and_operation() -> TestResult {
    let parsed = Cli::try_parse_from([
        "harw",
        "admin",
        "onion-managed-identity",
        "--config",
        "/fixture/settings.json",
        "--plane",
        "internal",
        "--service",
        "agent-internal",
        "--generation",
        "3",
        "--backup-directory",
        "/fixture/encrypted",
        "--internal-probe",
        "/fixture/probe.toml",
        "restore",
    ])?;
    let Some(Command::Admin {
        action: AdminAction::OnionManagedIdentity { options },
    }) = parsed.command
    else {
        return Err("wrong command".into());
    };
    assert_eq!(options.operation, Operation::Restore);
    assert_eq!(options.plane, Plane::Internal);
    assert_eq!(options.generation, 3);
    assert!(!options.initialize);
    Ok(())
}

#[test]
fn retired_key_choices_need_an_exact_generation_and_no_unused_options() -> TestResult {
    let parse = |extra: &[&str]| {
        let mut argv = vec![
            "harw",
            "admin",
            "onion-managed-identity",
            "--config",
            "/fixture/settings.json",
            "--plane",
            "client",
            "--service",
            CLIENT_ONION_SERVICE,
        ];
        argv.extend(extra);
        Cli::try_parse_from(argv)
    };
    assert!(parse(&["delete-retired"]).is_err());
    let parsed = parse(&["--generation", "1", "delete-retired", "--confirm", "review"])?;
    let Some(Command::Admin {
        action: AdminAction::OnionManagedIdentity { options },
    }) = parsed.command
    else {
        return Err("wrong command".into());
    };
    assert_eq!(options.operation, Operation::DeleteRetired);
    assert_eq!(options.generation, 1);
    assert_eq!(options.confirm.as_deref(), Some("review"));
    assert!(options.backup_directory.is_none());
    Ok(())
}
