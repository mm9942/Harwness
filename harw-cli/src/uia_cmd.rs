//! Read-only inventory of UIA definitions installed in local configuration.

use std::io::ErrorKind;
use std::path::Path;

use harw_agent_dsl::roles::AgentRoleId;
use harw_protocol::uia::is_safe_display_name;
use harw_registry_defaults::ConfigAgents;
use serde::Serialize;

use crate::cli::GlobalArgs;
use crate::output::Printer;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ProfileSelection {
    Unconfigured,
    Selected,
    Unavailable,
}

#[derive(Serialize)]
struct LocalDefinition {
    definition_id: String,
    display_name: Option<String>,
    selected_for_profile: bool,
}

#[derive(Serialize)]
struct LocalDefinitions {
    version: u8,
    scope: &'static str,
    profile_selection: ProfileSelection,
    definitions: Vec<LocalDefinition>,
}

pub(crate) fn list(global: &GlobalArgs) -> Result<(), String> {
    let home = crate::home::resolve_home(global.home.clone())
        .map_err(|_| "Harwness-Verzeichnis nicht verfügbar.")?;
    let profile = harw_home::active_profile_name(&home);
    let report = inspect(&home, &profile)?;
    let json = serde_json::to_value(&report)
        .map_err(|_| "Lokale UIA-Definitionen konnten nicht ausgegeben werden.")?;
    Printer::new(global.output()).value(&report.text(), json)
}

fn inspect(home: &Path, profile_name: &str) -> Result<LocalDefinitions, String> {
    match home.metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        _ => return Err("Harwness-Verzeichnis nicht lesbar.".into()),
    }
    let profile = harw_home::profile_dir(home, profile_name)
        .map_err(|_| "Aktives Profil nicht verfügbar.")?;
    // The local selection belongs to the home/profile. A project can carry
    // its own definitions, but it does not define this installed inventory.
    let config = harw_config::discover_config(&[home.to_path_buf(), profile])
        .map_err(|_| "Lokale Harwness-Konfiguration nicht lesbar.")?;
    let resolved = ConfigAgents::from_config(&config)
        .map_err(|_| "Installierte Agentendefinitionen konnten nicht aufgelöst werden.")?;
    let selected = config.harness.active_uia_definition.as_deref();
    let mut definitions: Vec<_> = resolved
        .agent_irs
        .into_iter()
        .filter(|(_, agent)| agent.role == AgentRoleId::UserInterface)
        .map(|(definition_id, agent)| LocalDefinition {
            selected_for_profile: selected == Some(definition_id.as_str()),
            definition_id,
            display_name: agent.name.filter(|name| is_safe_display_name(name)),
        })
        .collect();
    definitions.sort_unstable_by(|a, b| a.definition_id.cmp(&b.definition_id));
    let profile_selection = if definitions.iter().any(|entry| entry.selected_for_profile) {
        ProfileSelection::Selected
    } else if selected.is_some() {
        ProfileSelection::Unavailable
    } else {
        ProfileSelection::Unconfigured
    };
    Ok(LocalDefinitions {
        version: 1,
        scope: "installed_local_uia_definitions",
        profile_selection,
        definitions,
    })
}

impl LocalDefinitions {
    fn text(&self) -> String {
        let selection = match self.profile_selection {
            ProfileSelection::Unconfigured => "Keine lokale UIA für dieses Profil ausgewählt.",
            ProfileSelection::Selected => "Die lokale Profilauswahl ist als aktiv markiert.",
            ProfileSelection::Unavailable => "Die lokale Profilauswahl ist nicht verfügbar.",
        };
        let mut lines = vec![
            "Installierte lokale UIA-Definitionen".to_owned(),
            selection.to_owned(),
        ];
        for definition in &self.definitions {
            // A definition ID is not a trusted display name. Escape arbitrary
            // text in the terminal while retaining the exact ID in JSON.
            let id = definition.definition_id.escape_default();
            let name = definition.display_name.as_deref().unwrap_or("—");
            let active = if definition.selected_for_profile {
                " (aktiv)"
            } else {
                ""
            };
            lines.push(format!("{id}\t{name}{active}"));
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::{TestResult, ctx, some_or};

    fn install_definition(layer: &Path, name: &str, role: &str, display_name: &str) -> TestResult {
        let directory = layer.join("agents").join(name);
        std::fs::create_dir_all(&directory).map_err(ctx("create test agent directory"))?;
        let definition = format!(
            "schema = \"harwness.agent/v1\"\nid = \"fixture.agent.{name}@1\"\nversion = \"1.0.0\"\nrole = \"{role}\"\nspecialization = \"fixture\"\nname = \"{display_name}\"\n",
        );
        std::fs::write(directory.join("definition.toml"), definition)
            .map_err(ctx("install test definition"))
    }

    #[test]
    fn local_definitions_use_profile_selection_and_safe_names() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("temporary home"))?;
        let home = temp.path();
        let profile = harw_home::profile_dir(home, "fixture").map_err(ctx("profile directory"))?;
        install_definition(home, "z-global", "user-interface", "工房")?;
        install_definition(&profile, "a-profile", "user-interface", r"Unsafe\u202ename")?;
        install_definition(home, "worker", "worker", "Not a UIA")?;
        let config_path = profile.join("config.toml");
        let config = "active_uia_definition = \"fixture.agent.z-global@1\"\n";
        std::fs::write(&config_path, config).map_err(ctx("select test UIA"))?;

        let report = inspect(home, "fixture").map_err(ctx("collect definition inventory"))?;
        assert!(report.profile_selection == ProfileSelection::Selected);
        let [first, second] = report.definitions.as_slice() else {
            return Err(crate::test_support::TestError::Missing("two local UIAs"));
        };
        assert_eq!(first.definition_id, "fixture.agent.a-profile@1");
        assert!(first.display_name.is_none());
        assert!(!first.selected_for_profile);
        assert_eq!(second.display_name.as_deref(), Some("工房"));
        assert!(second.selected_for_profile);
        assert_eq!(
            std::fs::read_to_string(&config_path).map_err(ctx("reread config"))?,
            config
        );

        std::fs::write(
            &config_path,
            "active_uia_definition = \"fixture.agent.worker@1\"\n",
        )
        .map_err(ctx("configure a missing UIA selection"))?;
        let report = inspect(home, "fixture").map_err(ctx("recover definition inventory"))?;
        assert!(report.profile_selection == ProfileSelection::Unavailable);
        assert!(
            report
                .definitions
                .iter()
                .all(|entry| !entry.selected_for_profile)
        );
        Ok(())
    }

    #[test]
    fn listing_empty_home_does_not_initialize_it() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("temporary parent"))?;
        let home = temp.path().join("absent");
        let (cli, _) = crate::try_parse_cli_from(["harw", "uia", "list", "--json"].map(Into::into))
            .map_err(ctx("parse UIA list"))?;
        let command = some_or(cli.command, "UIA list command")?;
        crate::reject_unsupported_json(Some(&command), &cli.global)
            .map_err(ctx("list supports JSON"))?;
        crate::run_startup_migrations(&Some(command), Some(home.clone()))
            .map_err(ctx("list skips migrations"))?;
        let report = inspect(&home, "fixture").map_err(ctx("inspect missing home"))?;
        assert!(report.profile_selection == ProfileSelection::Unconfigured);
        assert!(report.definitions.is_empty());
        assert!(!home.exists());
        Ok(())
    }
}
