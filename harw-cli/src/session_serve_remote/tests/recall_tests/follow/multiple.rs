//! Two profile definitions and one Home definition share a display name.
//! Only the original UIA has a conversation grant.

use std::io::Write as _;

use super::*;
use crate::{
    personal_uia_grant::Target,
    personal_uia_provision::{device_list::inspect, provision_fixture},
};

const OWN_MODEL: &str = "fixture-definition-model";
const HOME_ID: &str = "harwness.agent.fixture-home@1";
const PROFILE_ID: &str = "harwness.agent.fixture-profile@1";

pub(super) fn install(home: &Path, profile: &Path) -> TestResult {
    // All three declare a different model from either approved UIA choice.
    fs::write(
        profile.join("models").join(format!("{OWN_MODEL}.toml")),
        format!("id = {OWN_MODEL:?}\nprovider = {PROVIDER:?}\ncontext_window = 32768\n"),
    )?;
    let models = format!("\n[models]\nprovider = {PROVIDER:?}\nmodel = {OWN_MODEL:?}\n");
    fs::OpenOptions::new()
        .append(true)
        .open(profile.join("agents/fixture-uia/definition.toml"))?
        .write_all(models.as_bytes())?;
    for (root, name, id) in [
        (profile, "fixture-profile", PROFILE_ID),
        (home, "fixture-home", HOME_ID),
    ] {
        let dir = root.join("agents").join(name);
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("definition.toml"),
            format!(
                "schema = \"harwness.agent/v1\"\nid = {id:?}\nversion = \"1.0.0\"\n\
                 role = \"user-interface\"\nspecialization = \"chat\"\nname = {:?}\n{models}",
                persona::PERSONA_NAME
            ),
        )?;
    }
    // Keep the AuthHub and listener fixture. Its Home-level selection must
    // lose to the explicit settings in the active profile.
    let config = home.join("config.toml");
    let listener = fs::read_to_string(&config)?;
    fs::write(
        config,
        format!(
            "active_uia_definition = {HOME_ID:?}\nuia_provider = {PROVIDER:?}\n\
             uia_model = {OWN_MODEL:?}\n{listener}"
        ),
    )?;
    let merged = harw_config::discover_config(&[home.to_path_buf(), profile.to_path_buf()])?;
    assert_eq!(
        merged.harness.active_uia_definition.as_deref(),
        Some(DEFINITION)
    );
    assert_eq!(merged.harness.uia_model.as_deref(), Some(MODEL));
    let installed = harw_registry_defaults::ConfigAgents::from_config(&merged)?;
    for id in [DEFINITION, PROFILE_ID, HOME_ID] {
        let own = installed
            .agent_irs
            .get(id)
            .and_then(|ir| ir.models.as_ref())
            .ok_or("missing definition model")?;
        assert_eq!(own.model.as_deref(), Some(OWN_MODEL));
    }
    Ok(())
}

pub(super) struct Siblings {
    device: DeviceId,
    rows: Vec<(PersonalUiaRecord, PersonalUiaGrantStore, NonZeroU64)>,
}

impl Siblings {
    pub(super) async fn configure(
        home: &Path,
        device: &DeviceId,
        primary: &PersonalUiaRecord,
        registry: &Arc<Registry>,
    ) -> TestResult<Self> {
        let profile = provision_fixture(home, device, PROFILE_ID).await?;
        let global = provision_fixture(home, device, HOME_ID).await?;
        assert_ne!(profile.canonical_session, global.canonical_session);
        assert!(Target::open(home, device, None).await.is_err());
        let mut rows = Vec::new();
        for (created, other) in [(&profile, &global), (&global, &profile)] {
            let id = &created.instance.instance_id;
            let preview = owner_command(home, device, id, None).await?;
            assert_eq!(preview["definition_id"], created.definition.id.as_str());
            assert_eq!(preview["profile_snapshot"], "uia_pin");
            assert_eq!(preview["selected_route"]["model"], MODEL);
            let token = preview["confirmation"].as_str().ok_or("missing preview")?;
            // Equal names and matching provider choices must not make
            // confirmations interchangeable between instances.
            assert!(
                owner_command(home, device, &other.instance.instance_id, Some(token))
                    .await
                    .is_err()
            );
            let applied = owner_command(home, device, id, Some(token)).await?;
            assert_eq!(applied["state"], "applied");
            let target = Target::open(home, device, Some(id.as_str())).await?;
            let row = target.record();
            assert!(row.definition == created.definition);
            assert!(row.model_route == primary.model_route);
            assert!(row.profile_policy == primary.profile_policy);
            assert_ne!(row.canonical_session, primary.canonical_session);
            let revision = target.apply_fixture_grant(
                Timestamp::now().checked_add(SignedDuration::from_secs(3600))?,
                &[AssistantCapability::Discover],
            )?;
            let grants = PersonalUiaGrantStore::from_maintenance_directory(
                open_private(&target.instance_dir().join("grants"))?,
                row.instance.clone(),
                row.coordinator_node.clone(),
                row.coordinator_key,
                registry.clone(),
            )?;
            rows.push((row.clone(), grants, revision));
        }
        let inventory = serde_json::to_value(inspect(home, device).await?)?;
        let definitions = inventory["definitions"]
            .as_array()
            .ok_or("missing definitions")?;
        assert_eq!(definitions.len(), 3);
        for id in [DEFINITION, PROFILE_ID, HOME_ID] {
            let entry = definitions
                .iter()
                .find(|row| row["definition_id"] == id)
                .ok_or("definition not selectable")?;
            assert_eq!(entry["selected_for_profile"], id == DEFINITION);
            assert_eq!(entry["provisioned"], true);
        }
        let instances = inventory["instances"]
            .as_array()
            .ok_or("missing instances")?;
        assert_eq!(instances.len(), 3);
        // The original conversation grant is installed only after mount.
        for record in std::iter::once(primary).chain(rows.iter().map(|(row, _, _)| row)) {
            let item = instances
                .iter()
                .find(|row| row["instance_id"] == record.instance.instance_id.as_str())
                .ok_or("missing configured instance")?;
            assert_eq!(item["definition_id"], record.definition.id.as_str());
            assert_eq!(item["definition_current"], true);
            assert_eq!(item["model_configured"], true);
            let grant = if record == primary {
                "missing"
            } else {
                "selection"
            };
            assert_eq!(item["device_grant"], grant);
        }
        Ok(Self {
            device: device.clone(),
            rows,
        })
    }

    pub(super) fn followed(&self, catalog: &PersonalUiaCatalog) -> TestResult<bool> {
        for (previous, _, _) in &self.rows {
            let row = catalog.read(&previous.instance)?.ok_or("missing sibling")?;
            if row == *previous {
                return Ok(false);
            }
            let mut expected = (*previous).clone();
            expected.config_revision = previous.config_revision.checked_add(1).ok_or("revision")?;
            expected.model_route.as_mut().ok_or("missing route")?.model =
                ModelId::try_from_str(SECOND)?;
            assert!(row == expected);
        }
        Ok(true)
    }

    pub(super) async fn discover(
        &self,
        connection: &AssistantPresentationConnection,
        primary: &PersonalUiaRecord,
        cancel: &ConnectCancellation,
    ) -> TestResult {
        let mut expected = vec![primary];
        expected.extend(self.rows.iter().map(|(row, _, _)| row));
        let mut request = DiscoveryRequest {
            cursor: None,
            limit: 2u16.try_into()?,
        };
        for size in [2, 1] {
            let page = connection.discover(&request, cancel).await?;
            assert_eq!(page.entries.len(), size);
            for row in page.entries {
                let position = expected
                    .iter()
                    .position(|record| record.instance == row.instance.key)
                    .ok_or("unexpected or repeated choice")?;
                let record = expected.remove(position);
                assert!(row.definition == record.definition);
                assert_eq!(row.config_revision, record.config_revision);
                assert_eq!(row.display_name, persona::PERSONA_NAME);
                assert_eq!(row.availability, AssistantAvailability::Available);
                assert_eq!(row.capabilities.as_slice(), [AssistantCapability::Discover]);
                let opened = connection.presentation(&row.instance, cancel).await?;
                assert!(opened.instance == row.instance && opened.definition == row.definition);
                assert_eq!(opened.config_revision, row.config_revision);
                assert_eq!(opened.availability, row.availability);
            }
            request.cursor = page.next;
            assert_eq!(request.cursor.is_some(), size == 2);
        }
        assert!(expected.is_empty());
        // The next fresh listing on this same connection must contain only
        // the original UIA. The owner still has all three local definitions.
        for (_, grants, revision) in &self.rows {
            grants.revoke(&self.device, *revision)?;
        }
        Ok(())
    }
}
