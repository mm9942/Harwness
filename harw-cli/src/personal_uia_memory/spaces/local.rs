//! Device-local owner operations. With an installed assistant only its
//! identity, membership, peer pin and catalog are consulted, and no AuthHub,
//! cloud or model client is constructed. A device without any installed one
//! proves itself in `device`, which asks its own AuthHub and no other host.
//! Local data and keys live outside transferable profile roots.

mod device;
pub(crate) mod service;

pub(super) use device::DeviceOwner;

use std::os::unix::fs::MetadataExt as _;

use harw_protocol::uia::AssistantInstanceId;
use harw_session_host::{
    uia_catalog::PersonalUiaCatalog, uia_grants::AssistantMembershipGate as _,
};
use harw_types::PermissionTier;

use crate::{
    admin::membership::Registry,
    personal_uia_grant::active_device,
    personal_uia_provision::{STORE, lock_current_remote, open_private},
    session_serve::STATE_DIR_NAME,
    session_serve_remote::personal_uia::load_profile,
};

use super::super::storage::{open_private_child, same_identity};
use super::*;

pub(super) fn run(
    home: &Path,
    device: &DeviceId,
    requested: Option<&str>,
    args: &SpaceArgs,
    body: Option<&str>,
) -> Result<Value, String> {
    if args.mode == Mode::Hosted || args.action.discloses() {
        return Err(unavailable().to_string());
    }
    if let Action::Ask(query) = &args.action {
        return inference::run(
            home,
            device,
            requested,
            args,
            query,
            body.ok_or("Frage fehlt.")?,
        );
    }
    with_live(
        home,
        device,
        requested,
        args.mode,
        &args.action,
        |context, namespace, confirmation, check| {
            execute(context, namespace, args, body, confirmation, check)
        },
    )
}

/// The local store of an installed assistant. This ID names it on disk.
fn installed_namespace(
    profile: &str,
    catalog: &PersonalUiaRecord,
    member: &VerifiedUserMembership,
    mode: Mode,
) -> Result<Namespace, HostError> {
    if mode == Mode::Hosted {
        return Err(unavailable());
    }
    let mut namespace = Namespace::new(catalog, member, mode)?;
    namespace.id = digest(&("uia-local-memory/v1", profile, namespace.id))?;
    Ok(namespace)
}

/// Another local store of the owner whose operation `with_live` runs.
pub(super) fn namespace(context: &Context<'_>, mode: Mode) -> Result<Namespace, HostError> {
    match context.owner {
        MemoryOwner::Installed { catalog, member } => installed_namespace(
            &harw_home::active_profile_name(context.home),
            catalog,
            member,
            mode,
        ),
        MemoryOwner::Device(owner) => owner.namespace(mode),
    }
}

/// The local store of an installed assistant, for an operation that already
/// holds its policy, membership and catalog. It takes none of these guards.
pub(super) struct Beside {
    profile: String,
    directory: File,
    namespace: Namespace,
}

impl Beside {
    /// `profile` is the one that the held guards belong to.
    pub(super) fn open(
        context: &Context<'_>,
        profile: &str,
        mode: Mode,
    ) -> Result<Self, HostError> {
        let own = context.installed()?;
        if harw_home::active_profile_name(context.home) != profile {
            return Err(HostError::Revoked);
        }
        Ok(Self {
            profile: profile.to_owned(),
            directory: open_private(context.home)?,
            namespace: installed_namespace(profile, own.catalog, own.member, mode)?,
        })
    }

    pub(super) fn directory(&self) -> &File {
        &self.directory
    }

    pub(super) fn namespace(&self) -> &Namespace {
        &self.namespace
    }

    /// Whether the store is still the one of the active profile.
    pub(super) fn current(&self, context: &Context<'_>) -> Result<(), HostError> {
        if harw_home::active_profile_name(context.home) != self.profile
            || !same_identity(&open_private(context.home)?, &self.directory)?
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

pub(super) fn with_live<T>(
    home: &Path,
    device: &DeviceId,
    requested: Option<&str>,
    mode: Mode,
    action: &Action,
    run: impl FnOnce(
        &Context<'_>,
        &Namespace,
        ContentDigest,
        &dyn Fn() -> Result<(), HostError>,
    ) -> Result<T, HostError>,
) -> Result<T, String> {
    if mode == Mode::Hosted || action.discloses() {
        return Err(unavailable().to_string());
    }
    let instance = requested
        .map(AssistantInstanceId::parse)
        .transpose()
        .map_err(|_| "Ungültige Personal-UIA-Instanz-ID.")?;
    let profile = harw_home::active_profile_name(home);
    let path = harw_home::profile_dir(home, &profile)
        .map_err(|_| STORAGE_ERROR)?
        .join(STATE_DIR_NAME)
        .join("remote");
    let remote = open_private(&path).map_err(|_| STORAGE_ERROR)?;
    // Only an index that lists nothing leads to the memory of this device. An
    // unreadable one, or a listed assistant that is paused, revoked or
    // damaged, never does.
    if load_profile(&remote)
        .map_err(|err| err.to_string())?
        .entries()
        .next()
        .is_none()
    {
        let place = device::Place {
            home,
            profile: &profile,
            path: &path,
            remote: &remote,
        };
        return device::with_live(&place, device, requested, mode, action, run);
    }
    let mut run = Some(run);
    let registry = Registry::open(path.clone())?;
    let member = registry.owner_provisioning_membership(device)?;
    let _policy = lock_current_remote(&path, &remote)?;
    let mut result = None;
    registry
        .with_current_member(&member, &mut || {
            if active_device(&path, &member)?.tier != PermissionTier::Owner {
                return Err(HostError::Revoked);
            }
            let index = load_profile(&remote)?;
            let owner = index
                .entries()
                .next()
                .map(|(key, _)| &key.scope)
                .ok_or_else(unavailable)?;
            if owner.tenant != member.tenant || owner.user_id != member.user_id {
                return Err(unavailable());
            }
            let (key, slot) = index.select(owner, instance.as_ref())?;
            let root = open_private_child(&remote, STORE)?;
            let installed = slot.open_root(&root, key)?;
            let catalog =
                PersonalUiaCatalog::from_directory(open_private_child(&root, "catalog")?)?;
            let record = catalog.read(key)?.ok_or_else(unavailable)?;
            if record.coordinator_node != key.scope.issuer
                || record.coordinator_key != key.scope.issuer_key_fingerprint
            {
                return Err(unavailable());
            }
            catalog.with_exact_records(&[&record], || {
                require_host(home, &record, action)?;
                let home_directory = open_private(home)?;
                let namespace = installed_namespace(&profile, &record, &member, mode)?;
                let context = Context {
                    home,
                    instance: &home_directory,
                    owner: MemoryOwner::Installed {
                        catalog: &record,
                        member: &member,
                    },
                    identity: Identity::from_member(&member),
                    send: None,
                    device_grant: None,
                    processor: None,
                    source_epoch: None,
                    now: Timestamp::now(),
                };
                let meta = installed.metadata()?;
                let confirmation = digest(&(
                    "uia-local-review/v1",
                    &profile,
                    meta.dev(),
                    meta.ino(),
                    &record,
                ))?;
                let operation = run.take().ok_or_else(unavailable)?;
                result = Some(operation(&context, &namespace, confirmation, &|| {
                    require_host(home, &record, action)?;
                    if harw_home::active_profile_name(home) != profile
                        || !same_identity(&open_private(home)?, &home_directory)?
                        || !same_identity(&open_private(&path)?, &remote)?
                        || !same_identity(
                            &slot.open_root(&open_private_child(&remote, STORE)?, key)?,
                            &installed,
                        )?
                    {
                        return Err(HostError::Revoked);
                    }
                    Ok(())
                })?);
                Ok(())
            })
        })
        .map_err(|err| err.to_string())?;
    result.ok_or_else(|| unavailable().to_string())
}

#[cfg(test)]
mod transfer_tests {
    use std::error::Error;

    use super::{
        super::tests::Fixture,
        device::tests::{Laptop, command},
        *,
    };

    type TestResult<T = ()> = Result<T, Box<dyn Error>>;

    const TEXT: &str = "The kettle whistles at noon.";

    fn own() -> TestResult<DeviceId> {
        Ok(DeviceId::try_from_str("laptop")?)
    }

    fn call(laptop: &Laptop, args: &SpaceArgs, body: Option<&str>) -> TestResult<Value> {
        let device = own()?;
        let Action::Transfer(plan) = &args.action else {
            return Ok(run(laptop.home(), &device, None, args, body)?);
        };
        let done = transfer::on_device(laptop.home(), &device, None, args, plan)?;
        Ok(done)
    }

    /// Preview and confirmation of one command.
    fn change(laptop: &Laptop, id: &str, tail: &[&str], body: Option<&str>) -> TestResult<Value> {
        let mut args = command(&[tail, &["--mutation-id", id]].concat())?;
        let preview = call(laptop, &args, body)?;
        args.confirm = preview["confirmation"].as_str().map(str::to_owned);
        let applied = call(laptop, &args, body)?;
        assert_eq!(applied["state"], "applied");
        Ok(preview)
    }

    fn plan<'a>(from: &'a str, to: &'a str) -> [&'a str; 13] {
        [
            "transfer",
            "--from-mode",
            from,
            "--from",
            "a:label",
            "--expected-source-revision",
            "1",
            "--to-mode",
            to,
            "--to",
            "b:label",
            "--expected-revision",
            "0",
        ]
    }

    /// Both stores of the device hold a readable `a:label` and can write `b`.
    fn stocked() -> TestResult<Laptop> {
        let laptop = Laptop::new()?;
        let end = Timestamp::now()
            .checked_add(jiff::SignedDuration::from_hours(1))?
            .to_string();
        for mode in ["local", "private"] {
            let change = |id: &str, tail: &[&str], body: Option<&str>| {
                let tail = [tail, &["--memory-mode", mode]].concat();
                change(&laptop, id, &tail, body)
            };
            for space in ["a", "b"] {
                change(
                    &format!("create-{space}"),
                    &["create", "--space", space],
                    None,
                )?;
                let grant = ["grant", "--right", "write", "--space", space];
                let grant = [grant.as_slice(), &["--expires-at", end.as_str()]].concat();
                change(&format!("write-{space}"), &grant, None)?;
            }
            for (revision, space) in [("0", "a"), ("1", "b")] {
                let select = ["select", "--read", "a,b", "--write", space];
                let select = [select.as_slice(), &["--expected-revision", revision]].concat();
                change(&format!("select-{space}"), &select, None)?;
                if space == "a" {
                    let write = ["write", "--space", "a", "--fact", "label"];
                    let write = [write.as_slice(), &["--expected-revision", "0"]].concat();
                    change("fact", &write, Some(TEXT))?;
                    let grant = ["grant", "--right", "read", "--space", "a"];
                    let more = ["--fact", "label", "--expires-at", end.as_str()];
                    change("read-a", &[grant.as_slice(), &more].concat(), None)?;
                }
            }
        }
        Ok(laptop)
    }

    #[test]
    fn a_device_copies_only_from_its_local_into_its_private_store() -> TestResult {
        let laptop = stocked()?;
        for (from, to) in [
            ("local", "hosted"),
            ("hosted", "local"),
            ("hosted", "hosted"),
            ("private", "local"),
            ("private", "private"),
            ("local", "local"),
        ] {
            let args = command(&[plan(from, to).as_slice(), &["--mutation-id", "copy"]].concat())?;
            assert!(call(&laptop, &args, None).is_err(), "{from} {to}");
        }
        let preview = change(&laptop, "copy", &plan("local", "private"), None)?;
        assert_eq!(preview["text"], TEXT);
        assert_eq!(preview["mode"], "private");
        assert_eq!(preview["details"]["source"]["residence"], "local");
        let inspect = |mode: &str| -> TestResult<Value> {
            let tail = ["inspect", "--space", "b", "--fact", "label"];
            let args = command(&[tail.as_slice(), &["--memory-mode", mode]].concat())?;
            call(&laptop, &args, None)
        };
        assert_eq!(inspect("private")?["transferred"]["residence"], "local");
        assert!(inspect("local").is_err());
        Ok(())
    }

    #[test]
    fn an_installed_local_store_keeps_its_id() -> TestResult {
        let f = Fixture::new(Mode::Local)?;
        let context = f.context(false);
        let (record, member) = (context.record(), context.holder());
        for mode in [Mode::Local, Mode::Private] {
            let former = Namespace::new(record, member, mode)?.id;
            let former = digest(&("uia-local-memory/v1", "default", former))?;
            assert_eq!(
                installed_namespace("default", record, member, mode)?.id,
                former
            );
        }
        assert!(installed_namespace("default", record, member, Mode::Hosted).is_err());
        let active = harw_home::active_profile_name(context.home);
        let beside = Beside::open(&context, &active, Mode::Local)?;
        assert_eq!(beside.namespace().id, namespace(&context, Mode::Local)?.id);
        beside.current(&context)?;
        assert!(Beside::open(&context, "another", Mode::Local).is_err());
        Ok(())
    }
}
