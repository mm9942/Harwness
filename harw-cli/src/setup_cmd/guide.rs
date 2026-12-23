//! `harw setup help-chat`. The checks and next commands need no model, and a
//! single installed UIA is proposed without one. Where a route exists, the
//! existing setup helper may be asked in every other case, after it has named
//! the exact provider and model. It can keep one proposal and nothing else.

use std::path::Path;

use harw_registry_defaults::ConfigAgents;
use serde_json::{Value, json};

use crate::uia_bootstrap::{SetupHelpChat, run_setup_help_chat};

use super::{
    flow::{Goal, PlanArgs},
    local::Site,
    proposals::{self, Origin},
};

const PLAN: &str = "harw setup plan";
const STATUS: &str = "harw setup status";
const PROPOSALS: &str = "harw setup proposals";
const NEW_UIA: &str = "harw uia new";
const ONBOARD: &str = "harw onboard";

/// Called outside any Tokio runtime, because the helper starts its own.
pub(super) fn run(home: &Path) -> Result<Value, String> {
    let report = |state: &str, next: &[&str]| {
        json!({
            "version":1, "state":state, "checks":super::inspect(Some(home)).checks, "next":next,
        })
    };
    let opened = Site::open(home).and_then(|site| {
        let root = site.root()?;
        Ok((site, root))
    });
    let (site, root) = match opened {
        Ok((site, Some(root))) => (site, root),
        Ok((_, None)) => return Ok(report("home_missing", &[PLAN])),
        Err(_) => return Ok(report("setup_unreadable", &[STATUS])),
    };
    let loaded = site
        .document(&root)
        .and_then(|document| site.resolve(&document))
        .ok()
        .and_then(|config| {
            let agents = ConfigAgents::from_config(&config).ok()?;
            Some((config, agents))
        });
    let Some((config, agents)) = loaded else {
        return Ok(report("setup_unreadable", &[STATUS]));
    };
    if config.harness.active_uia_definition.is_some()
        || crate::embedded_uia::embedded_uia().is_some()
    {
        return Ok(report("uia_active", &[NEW_UIA, PROPOSALS]));
    }
    let SetupHelpChat {
        selection,
        suggested_new_uia,
        uia_chosen,
    } = run_setup_help_chat(&site.home, &config, &agents)?;
    if uia_chosen {
        return Ok(report("uia_active", &[NEW_UIA, PROPOSALS]));
    }
    // Without a route nothing was asked. A single UIA needs none.
    if selection.is_none()
        && (config.harness.default_provider.is_none() || config.harness.default_model.is_none())
    {
        return Ok(report("no_model_route", &[ONBOARD, NEW_UIA]));
    }
    let mut next = Vec::new();
    let mut proposal = None;
    if let Some(definition) = selection {
        let request = PlanArgs {
            definition: Some(definition),
            ..PlanArgs::new(Goal::SelectUia)
        };
        proposal = Some(
            proposals::propose(&site, &request, Origin::SetupHelp)
                .unwrap_or_else(|_| json!("unavailable")),
        );
        next.push(PROPOSALS);
    }
    if suggested_new_uia || next.is_empty() {
        next.push(NEW_UIA);
    }
    let proposed = proposal.as_ref().is_some_and(Value::is_object);
    let state = if proposed { "proposed" } else { "no_proposal" };
    let mut result = report(state, &next);
    if let Some(proposal) = proposal {
        result["proposal"] = proposal;
    }
    if suggested_new_uia {
        result["new_uia_draft"] = json!("not_stored");
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    #[test]
    fn without_a_route_it_reports_checks_and_next_steps_only() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("private-path-marker");
        let missing = run(&home)?;
        assert_eq!(missing["state"], "home_missing");
        assert_eq!(missing["next"], json!([PLAN]));
        assert!(!home.exists());

        let config = crate::home::ensure_home(&home)?
            .profile_dir
            .join("config.toml");
        std::fs::write(&config, "")?;
        let empty = run(&home)?;
        assert_eq!(empty["state"], "no_model_route");
        assert!(
            empty["checks"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty())
        );
        assert!(empty.get("proposal").is_none());

        std::fs::write(&config, "invalid = [\"private-config-canary\"\n")?;
        let broken = run(&home)?;
        assert_eq!(broken["state"], "setup_unreadable");
        assert_eq!(broken["next"], json!([STATUS]));
        for output in [&missing, &empty, &broken] {
            let text = output.to_string();
            assert!(!text.contains("private-path-marker"));
            assert!(!text.contains("private-config-canary"));
        }
        Ok(())
    }

    #[test]
    fn a_single_installed_uia_is_proposed_without_a_model() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let profile = crate::home::ensure_home(home)?.profile_dir;
        let config = profile.join("config.toml");
        std::fs::write(&config, "")?;
        let id = "harwness.agent.setup-uia@1";
        let dir = profile.join("agents/setup-uia");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("definition.toml"),
            format!(
                "schema = \"harwness.agent/v1\"\nid = \"{id}\"\nversion = \"1.0.0\"\nrole = \"user-interface\"\nspecialization = \"terminal-ui\"\nname = \"Fixture\"\ndescription = \"Setup fixture\"\n"
            ),
        )?;
        std::fs::write(dir.join("identity.md"), "private-identity-marker")?;
        let result = run(home)?;
        assert_eq!(result["state"], "proposed");
        assert_eq!(result["next"], json!([PROPOSALS]));
        assert!(result.get("new_uia_draft").is_none());
        let proposal = &result["proposal"];
        assert_eq!(proposal["origin"], "setup_help");
        assert_eq!(proposal["approval"], "none");
        assert_eq!(proposal["proposal"]["step"], "select_uia");
        assert!(
            proposal["plan_command"]
                .as_str()
                .is_some_and(|command| command.contains(id))
        );
        assert!(!result.to_string().contains("private-identity-marker"));
        assert_eq!(std::fs::read_to_string(&config)?, "");
        Ok(())
    }
}
