use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    sync::{Mutex, PoisonError},
};

use clap::Parser as _;

use super::*;
use crate::{
    cli::{Cli, Command, UiaAction},
    personal_uia_memory::{MemoryAction, spaces::tests::Fixture},
    session_serve_remote::personal_uia::{CONFIG_FILE, Config},
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const NODE: &str = "laptop";

// Stands in for the own key service and the protected client state only.
static KNOWN: Mutex<BTreeMap<PathBuf, Vec<VerifiedSelection>>> = Mutex::new(BTreeMap::new());

pub(super) fn known(home: &Path) -> Option<Vec<VerifiedSelection>> {
    let rows = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    rows.get(home).cloned()
}

/// A device that hosts nothing, with its private directories.
pub(in super::super) struct Laptop {
    root: tempfile::TempDir,
}

impl Laptop {
    pub(in super::super) fn new() -> TestResult<Self> {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let laptop = Self { root };
        let remote = laptop.remote()?;
        fs::create_dir_all(&remote)?;
        fs::set_permissions(&remote, fs::Permissions::from_mode(0o700))?;
        laptop.knows(vec![row("first")?]);
        Ok(laptop)
    }

    pub(in super::super) fn home(&self) -> &Path {
        self.root.path()
    }

    pub(in super::super) fn remote(&self) -> TestResult<PathBuf> {
        let profile = harw_home::active_profile_name(self.home());
        Ok(harw_home::profile_dir(self.home(), &profile)?
            .join(STATE_DIR_NAME)
            .join("remote"))
    }

    pub(in super::super) fn knows(&self, mut rows: Vec<VerifiedSelection>) {
        for row in &mut rows {
            row.profile = harw_home::active_profile_name(self.home());
        }
        KNOWN
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(self.home().to_owned(), rows);
    }

    fn enter<T>(
        &self,
        mode: Mode,
        action: &Action,
        run: impl FnOnce(&Context<'_>, &Namespace, ContentDigest) -> Result<T, HostError>,
    ) -> Result<T, String> {
        let device = DeviceId::try_from_str(NODE).map_err(|err| err.to_string())?;
        super::super::with_live(
            self.home(),
            &device,
            None,
            mode,
            action,
            |context, namespace, scope, check| {
                let seen = run(context, namespace, scope)?;
                check()?;
                Ok(seen)
            },
        )
    }

    fn ids(&self, mode: Mode) -> Result<(ContentDigest, ContentDigest), String> {
        self.enter(mode, &Action::Status, |_, namespace, scope| {
            Ok((namespace.id, scope))
        })
    }
}

impl Drop for Laptop {
    fn drop(&mut self) {
        KNOWN
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(self.root.path());
    }
}

pub(in super::super) fn row(instance: &str) -> TestResult<VerifiedSelection> {
    Ok(VerifiedSelection {
        alias: "studio".into(),
        profile: String::new(),
        node: NodeId::try_from_str(NODE)?,
        key: [7; 32],
        binding: "ab".repeat(32),
        verified: serde_json::from_value(json!({
            "instance": {
                "scope": {"issuer": "hub", "issuer_key_fingerprint": vec![1_u8; 32],
                    "tenant": "tenant", "user_id": "private-owner"},
                "instance_id": instance,
            },
            "host": "hub",
            "host_key": vec![1_u8; 32],
            "definition": {"id": "fixture", "revision": 1, "digest": "ab".repeat(32)},
            "display_name": "Sol",
            "last_verified_unix": 1_750_000_000,
        }))?,
    })
}

/// The real command, so that every refusal is one that can be typed.
pub(in super::super) fn command(tail: &[&str]) -> TestResult<SpaceArgs> {
    let base = ["harw", "uia", "memory", "--device", NODE, "spaces"];
    let cli = Cli::try_parse_from([base.as_slice(), tail].concat())?;
    let Some(Command::Uia {
        action: UiaAction::Memory(args),
    }) = cli.command
    else {
        return Err("wrong command".into());
    };
    let MemoryAction::Spaces(spaces) = args.action else {
        return Err("wrong memory action".into());
    };
    Ok(spaces)
}

#[test]
fn an_installed_store_keeps_its_name() -> TestResult {
    let fixture = Fixture::new(Mode::Local)?;
    let context = fixture.context(false);
    let own = context.installed()?;
    let expected = digest(&(
        "uia-space-namespace/v1",
        &own.catalog.instance,
        &own.catalog.coordinator_node,
        own.catalog.coordinator_key,
        &own.catalog.canonical_session,
        Mode::Local,
        Some(Identity::from_member(own.member)),
    ))?;
    assert_eq!(fixture.namespace()?.id, expected);
    Ok(())
}

#[test]
fn every_part_of_the_binding_names_its_own_store() -> TestResult {
    let laptop = Laptop::new()?;
    let (local, scope) = laptop.ids(Mode::Local)?;
    assert_ne!(local, laptop.ids(Mode::Private)?.0);
    let base = row("first")?;
    let mut others = vec![row("second")?];
    let mut other = base.clone();
    other.key = [8; 32];
    others.push(other);
    let mut other = base.clone();
    other.verified.host = NodeId::try_from_str("spare")?;
    others.push(other);
    let mut other = base.clone();
    other.verified.host_key = [9; 32];
    others.push(other);
    let mut seen = vec![local];
    for other in others {
        laptop.knows(vec![other]);
        let id = laptop.ids(Mode::Local)?.0;
        assert!(!seen.contains(&id));
        seen.push(id);
    }

    // A new definition voids open approvals and keeps every conversation.
    let mut edited = base.clone();
    edited.verified.definition.digest = "cd".repeat(32).parse()?;
    laptop.knows(vec![edited]);
    let (id, changed) = laptop.ids(Mode::Local)?;
    assert_eq!(id, local);
    assert_ne!(changed, scope);
    // A newer check of the same definition changes neither.
    let mut refreshed = base;
    refreshed.verified.last_verified_unix = NonZeroU64::MAX;
    refreshed.verified.display_name = "Luna".into();
    laptop.knows(vec![refreshed]);
    assert_eq!(laptop.ids(Mode::Local)?, (local, scope));
    Ok(())
}

#[test]
fn a_device_owner_has_no_record_and_no_membership() -> TestResult {
    let laptop = Laptop::new()?;
    laptop.enter(Mode::Local, &Action::Status, |context, _, _| {
        assert!(matches!(context.installed(), Err(HostError::Revoked)));
        assert_eq!(context.instance_label(), "first");
        assert_eq!(context.storage_node(), NODE);
        Ok(())
    })?;
    assert!(laptop.ids(Mode::Hosted).is_err());
    Ok(())
}

#[test]
fn what_needs_an_installed_assistant_is_refused() -> TestResult {
    let expiry = ["--expires-at", "2027-01-02T03:04:05Z"];
    let refused: [&[&str]; 21] = [
        &[
            "grant",
            "--right",
            "work",
            "--space",
            "a",
            "--fact",
            "f",
            "--allow-canonical-readership",
            "--allow-background",
        ],
        &["revoke", "--right", "work", "--space", "a", "--fact", "f"],
        &["clients", "status"],
        &["clients", "revoke"],
        &["remote", "detach", "--alias", "a"],
        &["remote", "unshare", "--ticket-id", "a"],
        &["shared", "list"],
        &["sources"],
        &[
            "mount",
            "--space",
            "a",
            "--fact",
            "f",
            "--profile-source",
            "--expected-revision",
            "0",
        ],
        &["custody", "status"],
        &["custody", "rotate"],
        &["backup", "verify", "--file", "a", "--key-file", "b"],
        &["create", "--space", "a", "--shared"],
        &[
            "grant",
            "--right",
            "inference",
            "--space",
            "a",
            "--fact",
            "f",
        ],
        &[
            "grant", "--right", "outreach", "--space", "a", "--fact", "f",
        ],
        &["grant", "--right", "derive", "--space", "a", "--fact", "f"],
        &[
            "revoke",
            "--right",
            "inference",
            "--space",
            "a",
            "--fact",
            "f",
        ],
        &["revoke", "--right", "derive", "--space", "a", "--fact", "f"],
        &[
            "grant",
            "--right",
            "read",
            "--space",
            "a",
            "--fact",
            "f",
            "--allow-canonical-readership",
        ],
        &[
            "grant",
            "--right",
            "write",
            "--space",
            "a",
            "--allow-background",
        ],
        &[
            "write",
            "--space",
            "a",
            "--fact",
            "f",
            "--expected-revision",
            "0",
            "--derived-from",
            "b:f",
        ],
    ];
    let laptop = Laptop::new()?;
    for tail in refused {
        let args = command(tail)?;
        for mode in [Mode::Local, Mode::Private, Mode::Hosted] {
            assert!(admit(mode, &args.action).is_err(), "{tail:?}");
            assert!(
                laptop.enter(mode, &args.action, |_, _, _| Ok(())).is_err(),
                "{tail:?}"
            );
        }
    }
    let ask = [
        "ask",
        "--thread",
        "home",
        "--provider-id",
        "local-gguf",
        "--model-id",
        "model",
    ];
    let ask = |more: &[&str]| command(&[ask.as_slice(), expiry.as_slice(), more].concat());
    assert_eq!(admit(Mode::Local, &ask(&[])?.action), Ok(()));
    assert_eq!(
        admit(Mode::Local, &ask(&["--persona"])?.action),
        Err(NO_PERSONA)
    );
    assert!(admit(Mode::Local, &ask(&["--sources", "a"])?.action).is_err());
    let allowed: [&[&str]; 4] = [
        &["status"],
        &["create", "--space", "a"],
        &["grant", "--right", "read", "--space", "a", "--fact", "f"],
        &["revoke", "--right", "write", "--space", "a"],
    ];
    for tail in allowed {
        let action = command(tail)?.action;
        assert_eq!(admit(Mode::Private, &action), Ok(()), "{tail:?}");
        assert!(admit(Mode::Hosted, &action).is_err(), "{tail:?}");
    }
    Ok(())
}

fn private_file(path: &Path, bytes: &[u8]) -> TestResult {
    fs::write(path, bytes)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[test]
fn a_broken_or_revoked_installation_never_becomes_a_device_store() -> TestResult {
    let laptop = Laptop::new()?;
    laptop.ids(Mode::Local)?;
    let index = laptop.remote()?.join(CONFIG_FILE);
    private_file(&index, b"{")?;
    assert!(laptop.ids(Mode::Local).is_err());
    // Listed, but with neither a store nor an enrolled Owner device.
    let listed = Config {
        version: 1,
        owner: row("first")?.verified.instance.scope,
        instance: AssistantInstanceId::parse("first")?,
    };
    private_file(&index, &serde_json::to_vec(&listed)?)?;
    assert!(laptop.ids(Mode::Local).is_err());
    fs::remove_file(&index)?;
    // Installed while an operation of the device was under way.
    let late = laptop.enter(Mode::Local, &Action::Status, |_, _, _| {
        fs::write(&index, serde_json::to_vec(&listed).unwrap_or_default())?;
        fs::set_permissions(&index, fs::Permissions::from_mode(0o600))?;
        Ok(())
    });
    assert!(late.is_err());
    Ok(())
}

#[test]
fn a_changed_selection_ends_the_operation_under_way() -> TestResult {
    let laptop = Laptop::new()?;
    let turned = |change: fn(&mut VerifiedSelection)| -> TestResult<bool> {
        laptop.knows(vec![row("first")?]);
        let mut next = row("first")?;
        change(&mut next);
        Ok(laptop
            .enter(Mode::Local, &Action::Status, |_, _, _| {
                laptop.knows(vec![next]);
                Ok(())
            })
            .is_err())
    };
    assert!(turned(|row| row.key = [8; 32])?);
    assert!(turned(|row| row.alias = "other".into())?);
    assert!(turned(|row| row.binding = "cd".repeat(32))?);
    assert!(turned(|row| row.verified.host_key = [9; 32])?);
    assert!(turned(|row| {
        row.verified.definition.revision = NonZeroU64::MAX;
    })?);
    assert!(!turned(|row| {
        row.verified.last_verified_unix = NonZeroU64::MAX;
        row.verified.display_name = "Luna".into();
    })?);
    Ok(())
}

#[test]
fn a_selection_is_exact_and_never_guessed() -> TestResult {
    let own = DeviceId::try_from_str(NODE)?;
    let pick = |rows: &[VerifiedSelection], wanted: Option<&str>| {
        select(rows.to_vec(), &own, wanted).map(|row| (row.alias, row.verified.host_key))
    };
    assert_eq!(pick(&[], None), Err(NO_ASSISTANT.into()));
    let first = row("first")?;
    let second = row("second")?;
    let both = [first.clone(), second.clone()];
    assert_eq!(pick(&both, None), Err(AMBIGUOUS.into()));
    assert!(pick(&both, Some("second")).is_ok());
    assert_eq!(pick(&both, Some("third")), Err(UNKNOWN.into()));
    // The same instance ID at another host needs the full name.
    let mut twin = first.clone();
    twin.alias = "twin".into();
    twin.verified.host_key = [9; 32];
    let twins = [first.clone(), twin.clone()];
    assert_eq!(pick(&twins, Some("first")), Err(AMBIGUOUS.into()));
    let name = reference(&twin.verified)?;
    assert_eq!(pick(&twins, Some(&name)), Ok(("twin".into(), [9; 32])));
    // Two aliases of one host are one assistant.
    let mut newer = first.clone();
    newer.alias = "newer".into();
    newer.verified.last_verified_unix = NonZeroU64::MAX;
    assert_eq!(pick(&[first.clone(), newer], None)?.0, "newer");
    let stranger = DeviceId::try_from_str("phone")?;
    assert!(select(vec![first], &stranger, None).is_err_and(|text| text == OTHER_DEVICE));
    Ok(())
}
