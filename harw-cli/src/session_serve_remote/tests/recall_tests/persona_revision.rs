//! Two independently enrolled SDK clients read only the opt-in revision.
//! The normal Discover response remains unchanged across a rename and restore.

use harwness_sdk::{
    self as sdk, AssistantPresentationClient, PersonalUiaSelection, RemoteCallErrorKind, SdkError,
};

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires live Tor for two independent Client Onion visits"]
async fn live_onion_two_readers_follow_persona_revision_across_restore_and_restart() -> TestResult {
    tokio::time::timeout(
        Duration::from_secs(720),
        Box::pin(run_fixture(FixtureScenario::PersonaRevision)),
    )
    .await?
}

pub(super) struct Fixture<'a> {
    pub(super) root: &'a Path,
    pub(super) remote: &'a Path,
    pub(super) gateway: &'a TestNode,
    pub(super) phone: &'a TestNode,
    pub(super) peer: &'a TestNode,
    pub(super) instance: AssistantInstanceRef,
    pub(super) record: &'a PersonalUiaRecord,
}

impl Fixture<'_> {
    fn grant(
        &self,
        device: &TestNode,
        previous: Option<NonZeroU64>,
        read_revision: bool,
    ) -> TestResult<NonZeroU64> {
        use AssistantCapability::{Discover, ReadPersonaRevision};

        let registry = Arc::new(Registry::open(self.remote.to_owned())?);
        let id = DeviceId::try_from_str(device.id.as_str())?;
        let member = registry.owner_provisioning_membership(&id)?;
        let directory = self.remote.join(STORE).join("grants");
        let store = PersonalUiaGrantStore::from_directory(
            open_private(&directory)?,
            self.instance.clone(),
            registry,
        )?;
        let expiry = Timestamp::now().checked_add(SignedDuration::from_secs(1800))?;
        let caps: &[AssistantCapability] = if read_revision {
            &[Discover, ReadPersonaRevision]
        } else {
            &[Discover]
        };
        Ok(store.grant(&member, previous, expiry, caps)?)
    }

    pub(super) async fn select(
        &self,
        client: &AssistantPresentationClient,
        name: &str,
    ) -> TestResult<PersonalUiaSelection> {
        let page = client.discover(&DiscoveryRequest::default()).await?;
        let [entry] = page.entries.as_slice() else {
            return Err("unexpected Persona directory".into());
        };
        assert!(entry.instance == self.instance && page.next.is_none());
        assert_eq!(entry.display_name, name);
        assert_eq!(
            entry.capabilities.as_slice(),
            [AssistantCapability::Discover]
        );
        let presentation = client.presentation(&entry.instance).await?;
        assert_eq!(
            presentation.capabilities.as_slice(),
            [AssistantCapability::Discover]
        );
        assert_eq!(presentation.display_name, name);
        assert!(presentation.description.is_none());
        assert!(presentation.definition == self.record.definition);
        assert_eq!(presentation.config_revision, self.record.config_revision);
        let mut selected = PersonalUiaSelection::default();
        selected.select(presentation)?;
        Ok(selected)
    }

    async fn read_pair(
        &self,
        a: &AssistantPresentationClient,
        b: &AssistantPresentationClient,
        name: &str,
        expected: u64,
    ) -> TestResult<PersonalUiaSelection> {
        let (first, second) = tokio::try_join!(
            Box::pin(self.select(a, name)),
            Box::pin(self.select(b, name)),
        )?;
        let (left, right) = tokio::try_join!(
            Box::pin(a.persona_revision(&first)),
            Box::pin(b.persona_revision(&second)),
        )?;
        assert!(left == right);
        assert!(left.instance == self.instance && left.definition == self.record.definition);
        assert_eq!(left.config_revision, self.record.config_revision);
        assert_eq!(left.display_name, name);
        assert_eq!(left.persona_revision, expected);
        let json = serde_json::to_value(&left)?;
        assert_eq!(json.as_object().ok_or("revision result")?.len(), 5);
        assert!(json.get("communication_style").is_none());
        assert!(json.get("self_description").is_none());
        Ok(first)
    }

    async fn edit(&self, action: &[&str], revision: u64) -> TestResult {
        let home = self.root.join("home");
        let preview = persona::owner_cli(&home, &self.phone.id, action).await?;
        let token = preview["confirmation"]
            .as_str()
            .ok_or("missing Owner preview")?;
        let confirmed = [action, &["--confirm", token]].concat();
        let reply = persona::owner_cli(&home, &self.phone.id, &confirmed).await?;
        assert_eq!(reply["persona_revision"], revision);
        Ok(())
    }

    pub(super) async fn exercise(
        mut self,
        ingress: &mut Option<RemoteIngress>,
        restart: impl AsyncFnOnce() -> TestResult<RemoteIngress>,
        scenario: FixtureScenario,
    ) -> TestResult {
        use persona::{PERSONA_NAME, REVISION_ONE_NAME};

        let phone_grant = self.grant(self.phone, None, true)?;
        let peer_grant = self.grant(self.peer, None, false)?;
        let initial = ingress.as_ref().ok_or("initial gateway missing")?;
        assert!(initial.host.persistent_uia_persona_revision_available());
        let intake = Arc::new(Mutex::new(Some(initial.intake())));
        let published = Arc::clone(&intake);
        let onion = OnionServer::launch_verified(
            OnionServerConfig::new(
                self.root.join("server-state"),
                self.root.join("server-cache"),
            ),
            |_| {},
            move |stream| {
                let current = published.lock().ok().and_then(|intake| intake.clone());
                async move {
                    if let Some(intake) = current {
                        let _ = intake.serve_onion(stream, TOR_STEP).await;
                    }
                }
            },
        )
        .await?;

        let mut phase = "publication";
        let result: TestResult = async {
            if !onion.wait_reachable(TOR_BOOTSTRAP).await {
                return Err("persona gateway never became reachable".into());
            }
            let _owner = persona::owner_socket(&self.root.join("home"), self.gateway)?;
            let key = self
                .gateway
                .identity
                .public_key
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            let profile = sdk::ConnectionProfile::from_json(
                &json!({
                    "version": 1, "label": "Persona fixture",
                    "server_node_id": self.gateway.id, "server_public_key_hex": key,
                    "onion": onion.locator().to_string(),
                })
                .to_string(),
            )?;
            let a = cycle_admission::phone_client(self.root, &profile, self.phone, "first")?;
            let b = cycle_admission::phone_client(self.root, &profile, self.peer, "second")?;
            if matches!(scenario, FixtureScenario::LearningClients) {
                phase = "owner learning";
                return Box::pin(learning_clients::exercise(
                    &self,
                    &a,
                    &b,
                    phone_grant,
                    peer_grant,
                ))
                .await;
            }
            if matches!(scenario, FixtureScenario::MemoryClients) {
                phase = "device memory";
                return Box::pin(memory_clients::exercise(
                    &self,
                    &a,
                    &b,
                    phone_grant,
                    peer_grant,
                ))
                .await;
            }
            phase = "Discover only";
            let discover_only = self.select(&b, PERSONA_NAME).await?;
            denied(&b, &discover_only).await?;
            self.grant(self.peer, Some(peer_grant), true)?;
            phase = "installed";
            let installed = Box::pin(self.read_pair(&a, &b, PERSONA_NAME, 0)).await?;

            phase = "name change";
            let patch = self.root.join("rename.json");
            fs::write(
                &patch,
                serde_json::to_vec(&json!({"name":{"set": REVISION_ONE_NAME}}))?,
            )?;
            let path = patch.to_str().ok_or("fixture path")?;
            self.edit(&["edit", "--patch", path, "--allow-discover-readership"], 1)
                .await?;
            assert!(matches!(
                a.persona_revision(&installed).await,
                Err(SdkError::RemoteCall(
                    RemoteCallErrorKind::AssistantNameChanged
                ))
            ));
            let renamed = Box::pin(self.read_pair(&a, &b, REVISION_ONE_NAME, 1)).await?;

            phase = "gateway restart";
            *intake.lock().map_err(|_| "fixture routing lock")? = None;
            ingress.take().ok_or("missing ingress")?.shutdown().await;
            *ingress = Some(Box::pin(restart()).await?);
            let host = ingress.as_ref().ok_or("new ingress")?;
            let epoch = NonZeroU64::new(host.host.epoch()).ok_or("missing epoch")?;
            assert!(epoch > self.instance.coordinator.epoch);
            self.instance.coordinator.epoch = epoch;
            *intake.lock().map_err(|_| "fixture routing lock")? = Some(host.intake());
            assert!(matches!(
                a.persona_revision(&renamed).await,
                Err(SdkError::RemoteCall(
                    RemoteCallErrorKind::AssistantCoordinatorChanged
                ))
            ));
            Box::pin(self.read_pair(&a, &b, REVISION_ONE_NAME, 1)).await?;

            phase = "restore";
            self.edit(
                &["restore", "--revision", "0", "--allow-discover-readership"],
                2,
            )
            .await?;
            Box::pin(self.read_pair(&a, &b, PERSONA_NAME, 2)).await?;
            phase = "private field only";
            fs::write(
                &patch,
                serde_json::to_vec(
                    &json!({"communication_style":{"set":"Concise fixture prose"}}),
                )?,
            )?;
            self.edit(&["edit", "--patch", path], 3).await?;
            let selected = Box::pin(self.read_pair(&a, &b, PERSONA_NAME, 3)).await?;

            phase = "withdraw only the revision grant";
            self.grant(self.phone, Some(phone_grant), false)?;
            denied(&a, &selected).await?;
            let visible = self.select(&a, PERSONA_NAME).await?;
            denied(&a, &visible).await?;
            let other = self.select(&b, PERSONA_NAME).await?;
            assert_eq!(b.persona_revision(&other).await?.persona_revision, 3);
            Ok(())
        }
        .await;
        onion.stop_and_join().await;
        result.map_err(|error| format!("persona revision during {phase}: {error}").into())
    }
}

async fn denied(
    client: &AssistantPresentationClient,
    selected: &PersonalUiaSelection,
) -> TestResult {
    assert!(matches!(
        client.persona_revision(selected).await,
        Err(SdkError::RemoteCall(
            RemoteCallErrorKind::NotFound | RemoteCallErrorKind::AuthorityDenied
        ))
    ));
    Ok(())
}
