//! Modellverweise der persönlichen UIAs des gebundenen Profils, für „Benutzt
//! von“ in `harw-ops`.
//!
//! Die Vorschau liest ohne Sperre. Beim Entfernen hält der Writer die
//! Policy-Sperre und bei konfigurierten Instanzen die Katalogsperre.
//! Ohne Speicher ist die Liste leer. Ein vorhandener, aber nicht
//! vollständig lesbarer Speicher ist ein Fehler, damit nichts entfernt wird.
//! Verweise ([`harw_config::ModelUse::PersonalUia`]) nennen nur die Instanz-ID.
//! Die Agentendefinition einer UIA zählt `harw-ops` selbst auf.
//!
//! Auch pausierte und freigegebene Instanzen zählen. Nur eine endgültig
//! stillgelegte zählt nicht, und auch das erst nach geprüftem Eintrag: Lässt
//! er sich nicht lesen, ist die ganze Liste ein Fehler.

use std::{path::Path, sync::Arc};

use harw_config::ExternalUse;
use harw_ops::model_admin::{ModelUseSource, SharedModelUseSource};

/// Ohne Dateiinhalt, Pfade oder Kennungen.
const UNREADABLE: &str = "Der Speicher der persönlichen UIAs ist nicht lesbar.";

struct PersonalUiaUses {
    remote: Result<std::path::PathBuf, String>,
}

/// Only destructive Apply needs the policy directory. Resolve it under
/// the already bound profile, with no registry, membership or host startup.
/// Provisioning takes a shared lock on this inode, so another shared lock
/// would still allow the first roster publication during the final recount.
#[cfg(target_os = "linux")]
fn lock_remote(
    home: &harw_home::ResolvedHomeContext,
    remote: &Path,
) -> std::io::Result<std::fs::File> {
    use std::{
        fs::File,
        io::{self, ErrorKind},
        os::{fd::AsFd as _, unix::fs::MetadataExt as _},
    };

    use harw_fsutil::{
        OpenMode, ensure_owned_directory, mkdir_at, open_beneath, open_dir_at, open_dir_nofollow,
    };

    fn child(parent: &File, name: &str) -> io::Result<File> {
        let name = Path::new(name);
        let directory = match open_dir_at(parent.as_fd(), name) {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if mkdir_at(parent.as_fd(), name, 0o700)? {
                    parent.sync_all()?;
                }
                open_dir_at(parent.as_fd(), name)?
            }
            other => other?,
        };
        ensure_owned_directory(&directory)?;
        Ok(directory)
    }

    let state = crate::session_serve::STATE_DIR_NAME;
    if home.profile_dir.join(state).join("remote") != remote {
        return Err(ErrorKind::InvalidInput.into());
    }
    let root = File::from(open_dir_nofollow(&home.home)?);
    ensure_owned_directory(&root)?;
    let relative = home
        .profile_dir
        .strip_prefix(&home.home)
        .map_err(|_| ErrorKind::InvalidInput)?;
    let profile = open_beneath(root.as_fd(), relative, OpenMode::read_only())?;
    ensure_owned_directory(&profile)?;
    let directory = child(&child(&profile, state)?, "remote")?;
    let original = directory.metadata()?;
    if original.mode() & 0o077 != 0 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    directory.try_lock().map_err(|_| ErrorKind::WouldBlock)?;
    let current = File::from(open_dir_nofollow(remote)?).metadata()?;
    if (original.dev(), original.ino()) != (current.dev(), current.ino()) {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(directory)
}

impl ModelUseSource for PersonalUiaUses {
    fn with_stable_uses(
        &self,
        home: &harw_home::ResolvedHomeContext,
        action: &mut dyn FnMut(),
    ) -> Result<(), String> {
        let remote = self.remote.as_ref().map_err(Clone::clone)?;
        let bound = crate::session_serve_remote::remote_state_dir_for_profile(
            &home.home,
            &home.profile_name,
        )
        .map_err(|_| UNREADABLE.to_owned())?;
        if remote != &bound {
            return Err(UNREADABLE.to_owned());
        }
        #[cfg(target_os = "linux")]
        let policy = lock_remote(home, remote).map_err(|_| UNREADABLE.to_owned())?;
        #[cfg(all(target_os = "linux", feature = "onion"))]
        {
            store::with_stable_uses(&policy, action).map_err(|_| UNREADABLE.to_owned())
        }
        #[cfg(not(all(target_os = "linux", feature = "onion")))]
        {
            // A build without the catalog reader can only operate when
            // none of the personal assistant stores exist.
            read(remote)?;
            action();
            #[cfg(target_os = "linux")]
            drop(policy);
            Ok(())
        }
    }

    fn uses(&self) -> Result<Vec<ExternalUse>, String> {
        read(self.remote.as_ref().map_err(Clone::clone)?)
    }
}

/// Die Quelle für das Profil, an das `home` gebunden ist. Sie liest bei jedem
/// Aufruf neu.
pub(crate) fn shared(home: &harw_home::ResolvedHomeContext) -> SharedModelUseSource {
    Arc::new(PersonalUiaUses {
        remote: crate::session_serve_remote::remote_state_dir_for_profile(
            &home.home,
            &home.profile_name,
        )
        .map_err(|_| UNREADABLE.to_owned()),
    })
}

#[cfg(all(target_os = "linux", feature = "onion"))]
fn read(remote_dir: &Path) -> Result<Vec<ExternalUse>, String> {
    store::read(remote_dir).map_err(|_| UNREADABLE.to_owned())
}

/// Dieser Build kann den Speicher nicht lesen. Fehlt er, gibt es keine
/// Verweise; sonst bleibt die Quelle unlesbar.
#[cfg(not(all(target_os = "linux", feature = "onion")))]
fn read(remote_dir: &Path) -> Result<Vec<ExternalUse>, String> {
    for name in [
        "personal-uia",
        "personal-uia-presentation.json",
        "personal-uia-fleet.json",
    ] {
        match std::fs::symlink_metadata(remote_dir.join(name)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(UNREADABLE.to_owned()),
        }
    }
    Ok(Vec::new())
}

#[cfg(all(target_os = "linux", feature = "onion"))]
mod store {
    use std::{io, os::fd::AsFd as _, path::Path};

    use harw_config::{ExternalUse, ModelUse};
    use harw_fsutil::open_dir_at;
    use harw_protocol::uia::AssistantChatRoute;
    use harw_session_host::{
        HostError,
        uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord, PersonalUiaState},
    };

    use crate::{
        personal_uia_provision::{STORE, open_private},
        session_serve_remote::personal_uia::load_profile,
    };

    // The caller holds the exclusive directory policy lock. Keep the
    // exact records under the catalog lock through the final recount.
    pub(super) fn with_stable_uses(
        remote: &std::fs::File,
        action: &mut dyn FnMut(),
    ) -> Result<(), HostError> {
        let profile = load_profile(remote)?;
        if profile.entries().next().is_none() {
            action();
            return Ok(());
        }
        let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
        let catalog =
            PersonalUiaCatalog::from_directory(open_dir_at(state.as_fd(), Path::new("catalog"))?)?;
        let records = profile
            .entries()
            .map(|(key, _)| catalog.read(key)?.ok_or(HostError::Revoked))
            .collect::<Result<Vec<_>, HostError>>()?;
        let exact: Vec<_> = records.iter().collect();
        catalog.with_exact_records(&exact, || {
            if load_profile(remote)? != profile {
                return Err(HostError::Revoked);
            }
            action();
            Ok(())
        })
    }

    pub(super) fn read(remote_dir: &Path) -> Result<Vec<ExternalUse>, HostError> {
        let remote = match open_private(remote_dir) {
            Ok(remote) => remote,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let profile = load_profile(&remote)?;
        let mut entries = profile.entries().peekable();
        if entries.peek().is_none() {
            return Ok(Vec::new());
        }
        // Ab hier nennt das Profil Instanzen: alles Fehlende ist ein Fehler.
        let state = open_dir_at(remote.as_fd(), Path::new(STORE))?;
        let catalog =
            PersonalUiaCatalog::from_directory(open_dir_at(state.as_fd(), Path::new("catalog"))?)?;
        let mut uses = Vec::new();
        for (key, slot) in entries {
            let record = catalog.read(key)?.ok_or(HostError::Revoked)?;
            if record.lifecycle.state == PersonalUiaState::Retired {
                continue;
            }
            record_uses(&record, &mut uses);
            chat_uses(&slot.open_root(&state, key)?, &record, &mut uses)?;
        }
        Ok(uses)
    }

    fn entry(record: &PersonalUiaRecord, place: &str, provider: &str, model: &str) -> ExternalUse {
        let instance = record.instance.instance_id.as_str();
        ExternalUse {
            usage: ModelUse::PersonalUia(instance.to_owned()),
            place: format!("personal UIA '{instance}' {place}"),
            layer: None,
            provider: Some(provider.to_owned()),
            model: model.to_owned(),
        }
    }

    /// Hauptroute, bestätigte Auswahl und Zielanbieter des Katalogeintrags.
    fn record_uses(record: &PersonalUiaRecord, uses: &mut Vec<ExternalUse>) {
        let main = record
            .model_route
            .as_ref()
            .map(|route| (route.provider.as_str(), route.model.as_str()));
        let mut named = Vec::new();
        if let Some((provider, model)) = main {
            named.push(provider);
            uses.push(entry(record, "model_route", provider, model));
        }
        let Some(policy) = &record.profile_policy else {
            return;
        };
        for choice in policy.device_choices.iter().flat_map(|menu| &menu.approved) {
            let (provider, model) = (choice.provider.as_str(), choice.model.as_str());
            named.push(provider);
            if main != Some((provider, model)) {
                uses.push(entry(record, "approved model", provider, model));
            }
        }
        // Ein Ziel ohne Modell nennt nur den Anbieter.
        for provider in policy.destinations.keys() {
            if !named.contains(&provider.as_str()) {
                uses.push(entry(record, "approved destination", provider, ""));
            }
        }
    }

    /// Eigene Modelle für Aufträge und Nachdenken aus den versiegelten
    /// Gesprächseinstellungen. Ohne Datei folgen beide der Instanz.
    fn chat_uses(
        directory: &std::fs::File,
        record: &PersonalUiaRecord,
        uses: &mut Vec<ExternalUse>,
    ) -> Result<(), HostError> {
        let settings = crate::personal_uia_chat_settings::current(directory, record)?;
        // Die Felder sind privat; gelesen wird ihre gespeicherte Form.
        let settings = serde_json::to_value(&settings).map_err(|_| HostError::Revoked)?;
        for (field, place) in [
            ("worker", "worker model"),
            ("reflection", "reflection model"),
        ] {
            let stored = settings.get(field).ok_or(HostError::Revoked)?;
            let route: AssistantChatRoute =
                serde_json::from_value(stored.clone()).map_err(|_| HostError::Revoked)?;
            match route {
                AssistantChatRoute::FollowAssistant {} => {}
                AssistantChatRoute::Model { choice } => {
                    uses.push(entry(record, place, &choice.provider, &choice.model));
                }
            }
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod policy_tests {
    use std::{fs, os::unix::fs::symlink};

    use crate::test_support::{TestResult, ctx};

    fn fixture() -> TestResult<(tempfile::TempDir, harw_home::ResolvedHomeContext)> {
        let root = tempfile::tempdir().map_err(ctx("fixture"))?;
        let profile = harw_home::profile_dir(root.path(), "default").map_err(ctx("profile"))?;
        fs::create_dir_all(&profile).map_err(ctx("create profile"))?;
        let project =
            harw_home::project::discover_project(root.path(), &[]).map_err(ctx("project"))?;
        let home = harw_home::ResolvedHomeContext::new(root.path(), "default".to_owned(), project)
            .map_err(ctx("home context"))?;
        Ok((root, home))
    }

    #[test]
    fn first_removal_excludes_provisioning_and_refuses_a_busy_policy() -> TestResult {
        let (_root, home) = fixture()?;
        let source = super::shared(&home);
        let state = home.profile_dir.join(crate::session_serve::STATE_DIR_NAME);
        let remote = state.join("remote");
        assert_eq!(source.uses(), Ok(Vec::new()));
        assert!(!state.exists());

        let mut held = None;
        source.with_stable_uses(&home, &mut || {
            held = Some(fs::File::open(&remote).map(|dir| {
                matches!(dir.try_lock_shared(), Err(fs::TryLockError::WouldBlock))
            }));
        }).map_err(ctx("first removal"))?;
        assert!(matches!(held, Some(Ok(true))));
        assert!(fs::read_dir(&remote).map_err(ctx("empty policy directory"))?.next().is_none());

        let policy = harw_node_listener::RegistryIdentityMapper::new(&remote)
            .try_lock_human_policy()
            .map_err(|_| crate::test_support::TestError::Missing("shared policy"))?;
        let mut called = 0;
        assert!(source.with_stable_uses(&home, &mut || called += 1).is_err());
        assert_eq!(called, 0);
        drop(policy);
        source.with_stable_uses(&home, &mut || called += 1).map_err(ctx("released policy"))?;
        assert_eq!(called, 1);
        Ok(())
    }

    #[test]
    fn a_redirected_state_directory_never_receives_a_remote_child() -> TestResult {
        let (_root, home) = fixture()?;
        let outside = tempfile::tempdir().map_err(ctx("outside"))?;
        symlink(outside.path(), home.profile_dir.join(crate::session_serve::STATE_DIR_NAME))
            .map_err(ctx("redirect state"))?;
        let mut called = 0;
        assert!(super::shared(&home).with_stable_uses(&home, &mut || called += 1).is_err());
        assert_eq!(called, 0);
        assert!(!outside.path().join("remote").exists());
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux", feature = "onion"))]
mod tests {
    use std::{
        fs,
        num::NonZeroU64,
        os::unix::fs::{DirBuilderExt as _, PermissionsExt as _},
        path::Path,
    };

    use harw_config::ModelUse;
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantModelChoice, AssistantScope,
        DefinitionRef,
    };
    use harw_session_host::uia_catalog::{
        LifecycleChange, PersonalUiaCatalog, PersonalUiaDeviceChoices, PersonalUiaModelRoute,
        PersonalUiaProfilePolicy, PersonalUiaRecord,
    };
    use harw_types::{ContentDigest, DeviceId, ModelId, NodeId, ProviderId, SessionId, TenantId};

    use super::read;
    use crate::{
        session_serve_remote::personal_uia::{CONFIG_FILE, Config},
        test_support::{TestResult, ctx},
    };

    const INSTANCE: &str = "fixture-personal-uia";

    fn private_dir(path: &Path) -> TestResult {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(ctx("private directory"))?;
        Ok(())
    }

    /// A remote directory with one personal UIA, its route and one more
    /// approved model.
    fn fixture() -> TestResult<(tempfile::TempDir, PersonalUiaRecord)> {
        let remote = tempfile::tempdir().map_err(ctx("remote directory"))?;
        fs::set_permissions(remote.path(), fs::Permissions::from_mode(0o700))
            .map_err(ctx("private remote directory"))?;
        let node = NodeId::try_from_str("fixture-node").map_err(ctx("node"))?;
        let scope = AssistantScope {
            issuer: node.clone(),
            issuer_key_fingerprint: [1; 32],
            tenant: TenantId::try_from_str("fixture-tenant").map_err(ctx("tenant"))?,
            user_id: "fixture-user".to_owned(),
        };
        let instance = AssistantInstanceId::parse(INSTANCE).map_err(ctx("instance"))?;
        let config = Config {
            version: 1,
            owner: scope.clone(),
            instance: instance.clone(),
        };
        let config_path = remote.path().join(CONFIG_FILE);
        fs::write(
            &config_path,
            serde_json::to_vec(&config).map_err(ctx("config"))?,
        )
        .map_err(ctx("write config"))?;
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600))
            .map_err(ctx("private config"))?;

        let choice = |provider: &str, model: &str| AssistantModelChoice {
            provider: provider.to_owned(),
            model: model.to_owned(),
            effort: None,
        };
        let record = PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            instance: AssistantInstanceKey {
                instance_id: instance,
                scope,
            },
            coordinator_node: node,
            coordinator_key: [1; 32],
            canonical_session: SessionId::new(),
            definition: DefinitionRef {
                id: "fixture.agent.personal@1".to_owned(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"fixture definition"),
            },
            config_revision: NonZeroU64::MIN,
            model_route: Some(PersonalUiaModelRoute {
                provider: ProviderId::try_from_str("main-provider").map_err(ctx("provider"))?,
                model: ModelId::try_from_str("main-model").map_err(ctx("model"))?,
            }),
            profile_policy: Some(PersonalUiaProfilePolicy {
                device_choices: Some(PersonalUiaDeviceChoices {
                    approved_revision: NonZeroU64::MIN,
                    approved: vec![
                        choice("main-provider", "main-model"),
                        choice("other-provider", "other-model"),
                    ],
                    selected: 0,
                }),
                owner_device: DeviceId::try_from_str("phone").map_err(ctx("device"))?,
                membership_revision: 1,
                destinations: [
                    ("main-provider".to_owned(), ContentDigest::of(b"main")),
                    ("other-provider".to_owned(), ContentDigest::of(b"other")),
                ]
                .into(),
            }),
        };
        let state = remote.path().join("personal-uia");
        private_dir(&state)?;
        private_dir(&state.join("catalog"))?;
        PersonalUiaCatalog::open(&state.join("catalog"))
            .map_err(ctx("open catalog"))?
            .compare_and_set(None, &record)
            .map_err(ctx("store record"))?;
        Ok((remote, record))
    }

    #[test]
    fn no_store_is_an_empty_list_and_creates_nothing() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("root"))?;
        let remote = root.path().join("session-host").join("remote");
        assert!(read(&remote).map_err(ctx("missing store"))?.is_empty());
        assert!(!root.path().join("session-host").exists());
        Ok(())
    }

    #[test]
    fn a_busy_catalog_prevents_the_removal_callback() -> TestResult {
        let (remote, _) = fixture()?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(remote.path().join("personal-uia/catalog/.catalog.lock"))
            .map_err(ctx("catalog lock"))?;
        let mut called = 0;
        lock.try_lock().map_err(ctx("hold catalog writer"))?;
        let directory = crate::personal_uia_provision::open_private(remote.path())
            .map_err(ctx("private remote"))?;
        let refusal = super::store::with_stable_uses(&directory, &mut || called += 1);
        assert!(refusal.is_err());
        assert_eq!(called, 0);
        drop(lock);
        super::store::with_stable_uses(&directory, &mut || called += 1)
            .map_err(ctx("stable roster"))?;
        assert_eq!(called, 1);
        Ok(())
    }

    #[test]
    fn route_and_approved_model_are_both_uses() -> TestResult {
        let (remote, _) = fixture()?;
        let uses = read(remote.path()).map_err(ctx("read store"))?;
        let found: Vec<_> = uses
            .iter()
            .map(|entry| (entry.provider.as_deref(), entry.model.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                (Some("main-provider"), "main-model"),
                (Some("other-provider"), "other-model"),
            ]
        );
        assert!(
            uses.iter()
                .all(|entry| entry.usage == ModelUse::PersonalUia(INSTANCE.to_owned()))
        );
        Ok(())
    }

    #[test]
    fn only_a_retired_instance_no_longer_counts() -> TestResult {
        let (remote, record) = fixture()?;
        let catalog = PersonalUiaCatalog::open(&remote.path().join("personal-uia/catalog"))
            .map_err(ctx("open catalog"))?;
        let paused = catalog
            .change_lifecycle(&record, LifecycleChange::Pause, NonZeroU64::MIN, None)
            .map_err(ctx("pause"))?;
        assert_eq!(read(remote.path()).map_err(ctx("read paused"))?.len(), 2);
        catalog
            .change_lifecycle(&paused, LifecycleChange::Retire, NonZeroU64::MIN, None)
            .map_err(ctx("retire"))?;
        assert!(read(remote.path()).map_err(ctx("read retired"))?.is_empty());
        Ok(())
    }

    #[test]
    fn a_damaged_store_is_an_error_without_its_content() -> TestResult {
        let (remote, _) = fixture()?;
        let catalog = remote.path().join("personal-uia").join("catalog");
        for entry in fs::read_dir(&catalog).map_err(ctx("list catalog"))? {
            let path = entry.map_err(ctx("catalog entry"))?.path();
            if path.extension().is_some_and(|kind| kind == "json") {
                fs::write(&path, b"{\"secret-marker\":1}").map_err(ctx("damage"))?;
            }
        }
        let reason = read(remote.path()).err();
        assert!(reason.is_some_and(|text| !text.contains("secret-marker")));
        Ok(())
    }
}
