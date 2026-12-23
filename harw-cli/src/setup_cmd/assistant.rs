//! The two setup operations of a governed work session. The assistant gets
//! codes and configured identifiers only. No path, address, receipt or
//! credential, and no reason beyond a fixed error.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use harw_agent_dsl::roles::AgentRoleId;
use harw_ops::setup::{SetupProposalError, SetupProposalRequest, SetupProposalService, operations};
use harw_protocol::uia::AssistantSetupStepId;
use harw_registry_defaults::ConfigAgents;
use harw_runtime::{
    AssemblyContributor, AssemblyInputs, AssemblyParts, RuntimeError, RuntimeResult,
};
use harw_types::SessionId;
use serde_json::{Value, json};

use super::{
    flow::{self, Goal, PLAN_TTL, PlanArgs, adapter, now},
    local::{Site, private},
    proposals::{self, Origin},
    selection,
};

/// The most models and definitions one look names.
const MAX_TARGETS: usize = 32;
/// The most bytes of identifiers in each of the two lists, so that long names
/// shorten the list and do not hide the rest of the answer.
const MAX_NAMES: usize = 3 * 1024;

const REPAIRS: [Goal; 4] = [
    Goal::ProtectHome,
    Goal::GatewayService,
    Goal::ToolsMcp,
    Goal::WebAccess,
];

/// Adds `setup.check` and `setup.propose` for exactly this work session.
pub(crate) fn proposal_contributor(
    home: &Path,
    session: SessionId,
) -> Arc<dyn AssemblyContributor> {
    Arc::new(Contributor {
        home: home.to_owned(),
        session,
    })
}

struct Contributor {
    home: PathBuf,
    session: SessionId,
}

impl AssemblyContributor for Contributor {
    fn contribute(
        &self,
        _inputs: &AssemblyInputs<'_>,
        parts: &mut AssemblyParts,
    ) -> RuntimeResult<()> {
        let service = Arc::new(LocalSetup(self.home.clone()));
        for operation in operations(self.session.clone(), service) {
            parts
                .operations
                .try_register(operation)
                .map_err(|error| RuntimeError::Registry {
                    detail: error.to_string(),
                })?;
        }
        Ok(())
    }
}

/// Opened anew for every call, because the active profile may change.
struct LocalSetup(PathBuf);

impl SetupProposalService for LocalSetup {
    fn check(&self) -> Result<Value, SetupProposalError> {
        let site = Site::open(&self.0).map_err(|_| SetupProposalError::Unavailable)?;
        Ok(json!({
            "version":1, "observed_at_unix":now(),
            "checks":super::inspect(Some(&site.home)).checks,
            "plan":plan(&site),
            "proposal":proposals::list(&site)
                .map_or_else(|_| json!({"status":"unavailable", "state":null}), without_commands),
            "proposable":proposable(&site),
        }))
    }

    fn propose(&self, request: SetupProposalRequest) -> Result<Value, SetupProposalError> {
        let site = Site::open(&self.0).map_err(|_| SetupProposalError::Unavailable)?;
        let request = arguments(request).ok_or(SetupProposalError::Refused)?;
        request
            .validate()
            .map_err(|_| SetupProposalError::Refused)?;
        proposals::propose(&site, &request, Origin::Assistant)
            .map(without_commands)
            .map_err(|_| cause(&site, &request))
    }
}

fn arguments(request: SetupProposalRequest) -> Option<PlanArgs> {
    let model = |goal, provider, model| PlanArgs {
        provider: Some(provider),
        model: Some(model),
        ..PlanArgs::new(goal)
    };
    Some(match request {
        SetupProposalRequest::SelectUia { definition } => PlanArgs {
            definition: Some(definition),
            ..PlanArgs::new(Goal::SelectUia)
        },
        SetupProposalRequest::SelectModel {
            provider,
            model: id,
        } => model(Goal::SelectModel, provider, id),
        SetupProposalRequest::CheckProvider {
            provider,
            model: id,
        } => model(Goal::CheckProvider, provider, id),
        SetupProposalRequest::CheckGateway => PlanArgs::new(Goal::CheckGateway),
        SetupProposalRequest::RepairStep { repair } => PlanArgs::new(
            REPAIRS
                .into_iter()
                .find(|goal| proposals::repair(*goal) == Some(repair))?,
        ),
    })
}

/// Whether the request or this computer is the reason. Both stay without
/// the text, which is meant for the operator.
fn cause(site: &Site, request: &PlanArgs) -> SetupProposalError {
    let Ok(root) = site.require_root() else {
        return SetupProposalError::Unavailable;
    };
    let readable = request.goal == Goal::ProtectHome
        || (private(&root).is_ok()
            && site
                .document(&root)
                .and_then(|document| site.resolve(&document))
                .is_ok());
    if readable && proposals::offered(site, &root, request, now().saturating_add(PLAN_TTL)).is_err()
    {
        SetupProposalError::Refused
    } else {
        SetupProposalError::Unavailable
    }
}

// The operator finds the commands in harw setup proposals.
fn without_commands(mut value: Value) -> Value {
    if let Some(fields) = value.as_object_mut() {
        for name in ["plan_command", "share_command"] {
            fields.remove(name);
        }
    }
    value
}

// Neither the plan nor a receipt is named.
fn plan(site: &Site) -> Value {
    let Ok(progress) = flow::progress(site) else {
        return json!({"status":"unavailable", "state":null, "next":null, "steps":null});
    };
    json!({
        "state":progress.state, "next":progress.next,
        "steps":progress.steps.iter().map(|step| json!({
            "id":step.id, "state":step.state, "reason":step.reason,
        })).collect::<Vec<_>>(),
    })
}

/// Keeps the first entries whose names fit. The flag reports any other.
fn fitting<T>(entries: Vec<T>, bytes: impl Fn(&T) -> usize) -> (Vec<T>, bool) {
    let total = entries.len();
    let mut used = 0;
    let kept: Vec<T> = entries
        .into_iter()
        .take(MAX_TARGETS)
        .take_while(|entry| {
            used += bytes(entry);
            used <= MAX_NAMES
        })
        .collect();
    let truncated = kept.len() < total;
    (kept, truncated)
}

fn proposable(site: &Site) -> Value {
    let steps: Vec<AssistantSetupStepId> = REPAIRS
        .into_iter()
        .filter(|goal| adapter(*goal).unsupported().is_none())
        .filter_map(proposals::repair)
        .collect();
    let config = site
        .require_root()
        .and_then(|root| site.document(&root))
        .and_then(|document| site.resolve(&document));
    let Ok(config) = config else {
        return json!({
            "status":"unavailable", "models":null, "models_truncated":null,
            "definitions":null, "definitions_truncated":null, "repair_steps":steps,
        });
    };
    let (routes, more) = selection::routes(&config, MAX_TARGETS);
    let (routes, cut) = fitting(routes, |(provider, model, _)| provider.len() + model.len());
    let models: Vec<Value> = routes
        .into_iter()
        .map(|(provider, model, selected)| {
            json!({"provider":provider, "model":model, "selected":selected})
        })
        .collect();
    let mut value = json!({
        "models":models, "models_truncated":more || cut, "repair_steps":steps,
    });
    match ConfigAgents::from_config(&config) {
        Ok(agents) => {
            let mut ids: Vec<String> = agents
                .executable_agents
                .iter()
                .filter(|(_, agent)| agent.role() == AgentRoleId::UserInterface)
                .map(|(id, _)| id.clone())
                .collect();
            ids.sort();
            let (ids, truncated) = fitting(ids, String::len);
            value["definitions"] = json!(ids);
            value["definitions_truncated"] = json!(truncated);
        }
        Err(_) => {
            value["status"] = json!("unavailable");
            value["definitions"] = Value::Null;
            value["definitions_truncated"] = Value::Null;
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    fn configured(home: &Path) -> TestResult<PathBuf> {
        let profile = crate::home::ensure_home(home)?.profile_dir;
        fs::write(
            profile.join("models/fixture-model.toml"),
            "id = \"fixture-model\"\nprovider = \"fixture\"\ncontext_window = 32768\n",
        )?;
        fs::write(
            profile.join("providers/fixture.toml"),
            "name = \"fixture\"\napi = \"openai-chat\"\nbase_url = \"http://127.0.0.1:38348/v1\"\nenabled = true\nauth_header = \"none\"\n",
        )?;
        Ok(profile)
    }

    fn select(model: &str) -> SetupProposalRequest {
        SetupProposalRequest::SelectModel {
            provider: "fixture".to_owned(),
            model: model.to_owned(),
        }
    }

    #[test]
    fn the_assistant_sees_codes_and_ids_and_changes_no_configuration() -> TestResult {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("private-path-marker");
        fs::create_dir(&home)?;
        let config = configured(&home)?.join("config.toml");
        let initial = fs::read(&config)?;
        let setup = LocalSetup(home.clone());
        let before = setup.check().map_err(|_| "check")?;
        assert_eq!(before["proposal"]["state"], "none");
        assert_eq!(before["plan"]["state"], "not_started");
        assert_eq!(before["proposable"]["models_truncated"], false);
        assert!(
            before["proposable"]["models"]
                .as_array()
                .is_some_and(|rows| {
                    rows.contains(
                        &json!({"provider":"fixture", "model":"fixture-model", "selected":false}),
                    )
                })
        );
        let proposed = setup
            .propose(select("fixture-model"))
            .map_err(|_| "propose")?;
        assert_eq!(proposed["origin"], "assistant");
        assert_eq!(proposed["applied"], false);
        let after = setup.check().map_err(|_| "check")?;
        assert_eq!(after["proposal"]["state"], "pending");
        for output in [&before, &proposed, &after] {
            let text = output.to_string();
            for private in [
                "private-path-marker",
                "127.0.0.1",
                "harw setup plan",
                "receipt_id",
            ] {
                assert!(!text.contains(private), "{private}");
            }
        }
        assert_eq!(fs::read(&config)?, initial);
        assert!(setup.propose(select("other")) == Err(SetupProposalError::Refused));
        assert!(setup.propose(select("../other")) == Err(SetupProposalError::Refused));
        Ok(())
    }

    #[test]
    fn an_unreadable_part_is_unknown_and_never_an_empty_list() -> TestResult {
        let temp = tempfile::tempdir()?;
        let config = configured(temp.path())?.join("config.toml");
        fs::write(&config, "invalid = [\"private-config-canary\"\n")?;
        let setup = LocalSetup(temp.path().to_owned());
        let seen = setup.check().map_err(|_| "check")?;
        assert_eq!(seen["proposable"]["status"], "unavailable");
        for list in ["models", "models_truncated", "definitions"] {
            assert!(seen["proposable"][list].is_null());
        }
        assert!(!seen.to_string().contains("private-config-canary"));
        let refused = setup.propose(select("fixture-model"));
        assert!(refused == Err(SetupProposalError::Unavailable));
        let missing = LocalSetup(temp.path().join("missing"));
        assert!(missing.propose(select("fixture-model")) == Err(SetupProposalError::Unavailable));
        assert!(!temp.path().join("missing").exists());
        Ok(())
    }

    #[test]
    fn long_names_shorten_a_list_and_say_so() {
        let (kept, truncated) = fitting(vec!["a".repeat(200); 20], String::len);
        assert_eq!((kept.len(), truncated), (15, true));
        let (kept, truncated) = fitting(vec!["a".to_owned(); 40], String::len);
        assert_eq!((kept.len(), truncated), (MAX_TARGETS, true));
        let (kept, truncated) = fitting(vec!["a".to_owned(); 3], String::len);
        assert_eq!((kept.len(), truncated), (3, false));
    }
}
