//! Local, deterministic bootstrap. No assistant, backend or migration is
//! started on this path. Only an explicit operator resume can admit work.

#[cfg(all(target_os = "linux", feature = "onion"))]
mod assistant;
mod bootstrap;
mod flow;
pub(crate) mod graph;
mod guide;
mod journal;
mod local;
#[cfg(all(target_os = "linux", feature = "onion"))]
mod maintenance;
mod personal;
mod plan_store;
mod probe;
mod proposals;
mod selection;
mod steps;

#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) use assistant::proposal_contributor;
pub use flow::{PlanCommand, ResumeArgs, VerifyArgs};
#[cfg(all(test, target_os = "linux", feature = "onion"))]
pub(crate) use graph::Topology;
pub use graph::{StartTarget, StepId};
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) use maintenance::{extended_health, scheduled_health};

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use harw_install::doctor::{
    CheckOutcome, DoctorCheck, HomeExistsCheck, HomePermsCheck, ServiceManagerCheck, SystemCheck,
};
use serde::Serialize;

use crate::output::{OutputFormat, Printer};

pub(crate) fn run(
    home_override: Option<PathBuf>,
    action: crate::cli::SetupAction,
) -> Result<(), String> {
    if matches!(action, crate::cli::SetupAction::Status) {
        return status(home_override);
    }
    let home = crate::home::resolve_home(home_override)
        .map_err(|_| "Lokales Home nicht verfügbar. Pfad mit --home angeben.")?;
    if matches!(action, crate::cli::SetupAction::Progress { text: true }) {
        return Printer::new(OutputFormat::Text)
            .value(&progress(&home)?.text(), serde_json::Value::Null);
    }
    // The setup helper builds a runtime of its own.
    if matches!(action, crate::cli::SetupAction::HelpChat) {
        return Printer::new(OutputFormat::Json).value("", guide::run(&home)?);
    }
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Lokale Laufzeit nicht verfügbar.")?
        .block_on(flow::run(&home, action))?;
    Printer::new(OutputFormat::Json).value("", result)
}

/// The state of the active setup plan from receipts and local reads. No
/// network, credential, write or approval.
pub(crate) fn progress(home: &Path) -> Result<graph::Progress, String> {
    flow::progress(&local::Site::open(home)?)
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Pass,
    Warn,
    Fail,
    Unknown,
    Unsupported,
}

#[derive(Serialize)]
pub(crate) struct Check {
    pub(crate) id: &'static str,
    pub(crate) status: Status,
    pub(crate) evidence: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) action: Option<&'static str>,
}

impl Check {
    fn new(id: &'static str, status: Status, evidence: &'static str) -> Self {
        Self {
            id,
            status,
            evidence,
            action: None,
        }
    }

    fn action(mut self, action: &'static str) -> Self {
        self.action = Some(action);
        self
    }
}

#[derive(Serialize)]
pub(crate) struct Report {
    version: u8,
    target: &'static str,
    pub(crate) observed_at_unix: i64,
    pub(crate) checks: Vec<Check>,
}

pub(crate) fn status(home_override: Option<PathBuf>) -> Result<(), String> {
    let home = crate::home::resolve_home(home_override).ok();
    let report = inspect(home.as_deref());
    let json = serde_json::to_value(report)
        .map_err(|_| "Einrichtungsstand konnte nicht ausgegeben werden.")?;
    Printer::new(OutputFormat::Json).value("", json)
}

pub(crate) fn inspect(home: Option<&Path>) -> Report {
    let platform = match SystemCheck.run() {
        CheckOutcome::Ok(_) => Check::new("platform", Status::Pass, "supported_operating_system"),
        CheckOutcome::Warn(_) | CheckOutcome::Fail(_) => Check::new(
            "platform",
            Status::Unsupported,
            "unsupported_operating_system",
        ),
    };
    let service_manager = match ServiceManagerCheck.run() {
        CheckOutcome::Ok(_) => {
            Check::new("service_manager", Status::Pass, "platform_adapter_selected")
        }
        CheckOutcome::Warn(_) | CheckOutcome::Fail(_) => Check::new(
            "service_manager",
            Status::Unsupported,
            "no_platform_adapter",
        ),
    };
    let mut checks = vec![platform, service_manager];
    let home = match home {
        Some(home) if matches!(HomeExistsCheck::new(home).run(), CheckOutcome::Ok(_)) => {
            checks.push(Check::new("home", Status::Pass, "directory_exists"));
            let permissions = if cfg!(unix) {
                match HomePermsCheck::new(home).run() {
                    CheckOutcome::Ok(_) => {
                        Check::new("home_permissions", Status::Pass, "mode_0700")
                    }
                    CheckOutcome::Warn(_) | CheckOutcome::Fail(_) => Check::new(
                        "home_permissions",
                        Status::Warn,
                        "mode_unverified_or_not_0700",
                    )
                    .action("review_home_permissions"),
                }
            } else {
                Check::new(
                    "home_permissions",
                    Status::Unsupported,
                    "unix_mode_unavailable",
                )
            };
            checks.push(permissions);
            Some(home)
        }
        Some(path) => {
            let check = match path.metadata() {
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    Check::new("home", Status::Fail, "directory_missing").action("harw_init")
                }
                Ok(_) => Check::new("home", Status::Fail, "not_a_directory").action("select_home"),
                Err(_) => Check::new("home", Status::Unknown, "directory_unreadable")
                    .action("review_home_permissions"),
            };
            checks.push(check);
            None
        }
        None => {
            checks
                .push(Check::new("home", Status::Unknown, "home_unresolved").action("select_home"));
            None
        }
    };

    if let Some(home) = home {
        let profile = harw_home::active_profile_name(home);
        let result = harw_home::profile_dir(home, &profile);
        match result {
            Ok(profile) if profile.is_dir() => {
                checks.push(Check::new("profile", Status::Pass, "directory_exists"));
                inspect_local_config(home, &profile, &mut checks);
            }
            _ => {
                checks.push(
                    Check::new("profile", Status::Unknown, "profile_directory_unavailable")
                        .action("select_or_initialize_profile"),
                );
                checks.push(Check::new(
                    "configuration",
                    Status::Unknown,
                    "profile_unavailable",
                ));
            }
        }
    } else {
        checks.push(Check::new("profile", Status::Unknown, "home_unavailable"));
        checks.push(Check::new(
            "configuration",
            Status::Unknown,
            "home_unavailable",
        ));
    }
    checks.push(Check::new(
        "provider_authentication",
        Status::Unknown,
        "no_live_probe",
    ));
    checks.push(Check::new(
        "gateway_health",
        Status::Unknown,
        "no_live_probe",
    ));
    Report {
        version: 1,
        target: "local_home_and_active_profile",
        observed_at_unix: time::OffsetDateTime::now_utc().unix_timestamp(),
        checks,
    }
}

fn inspect_local_config(home: &Path, profile: &Path, checks: &mut Vec<Check>) {
    // Only the two home-owned configuration layers are part of bootstrap.
    let layers = [home.to_path_buf(), profile.to_path_buf()];
    let result = harw_config::discover_config(&layers).and_then(|config| {
        config.validate()?;
        Ok(config)
    });
    let Ok(config) = result else {
        checks.push(
            Check::new(
                "configuration",
                Status::Fail,
                "resolution_or_validation_failed",
            )
            .action("review_local_configuration"),
        );
        return;
    };
    checks.push(Check::new(
        "configuration",
        Status::Pass,
        "local_layers_validated",
    ));

    if crate::onboarding::workspace_setup_seen(&config) {
        checks.push(Check::new(
            "onboarding",
            Status::Pass,
            "workspace_setup_seen",
        ));
    } else {
        checks.push(
            Check::new("onboarding", Status::Warn, "first_run_setup_available")
                .action("harw_onboard"),
        );
    }
    let selected = match config.harness.default_provider.as_deref() {
        None => Check::new("provider_selection", Status::Unknown, "no_explicit_default")
            .action("harw_onboard"),
        Some(name) => match config.providers.get(name) {
            None => Check::new(
                "provider_selection",
                Status::Warn,
                "default_provider_unresolved",
            )
            .action("review_local_configuration"),
            Some(provider) if !provider.enabled => Check::new(
                "provider_selection",
                Status::Warn,
                "default_provider_disabled",
            )
            .action("harw_onboard"),
            Some(_) => Check::new(
                "provider_selection",
                Status::Pass,
                "enabled_default_in_configuration",
            ),
        },
    };
    checks.push(selected);
    checks.push(match config.harness.default_model.as_deref() {
        Some(model) if !model.trim().is_empty() => Check::new(
            "model_selection",
            Status::Pass,
            "explicit_default_in_configuration",
        ),
        _ => Check::new("model_selection", Status::Unknown, "no_explicit_default")
            .action("harw_onboard"),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    use crate::test_support::{TestResult, ctx};

    #[test]
    fn cold_start_reports_missing_home_without_creating_it() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("temporary parent"))?;
        let missing_home = temp.path().join("private-home-marker");
        let report = inspect(Some(&missing_home));
        assert!(report.checks.iter().any(|check| {
            check.id == "home" && check.status == Status::Fail && check.action == Some("harw_init")
        }));
        assert!(!missing_home.exists());
        let rendered = serde_json::to_string(&report).map_err(ctx("setup JSON"))?;
        assert!(!rendered.contains("private-home-marker"));
        assert!(rendered.contains("no_live_probe"));
        Ok(())
    }

    #[test]
    fn malformed_configuration_does_not_leak_values_or_change_the_file() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("temporary home"))?;
        let home = temp.path();
        let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))
            .map_err(ctx("active profile directory"))?;
        std::fs::create_dir_all(profile).map_err(ctx("create test profile"))?;
        let config_path = home.join("config.toml");
        let invalid = "invalid = [\"private-config-value\"\n";
        std::fs::write(&config_path, invalid).map_err(ctx("write invalid test config"))?;
        let report = inspect(Some(home));
        assert!(
            report
                .checks
                .iter()
                .any(|check| { check.id == "configuration" && check.status == Status::Fail })
        );
        let rendered = serde_json::to_string(&report).map_err(ctx("setup JSON"))?;
        assert!(!rendered.contains("private-config-value"));
        assert_eq!(
            std::fs::read_to_string(config_path).map_err(ctx("reread test config"))?,
            invalid
        );
        Ok(())
    }

    #[test]
    fn setup_status_skips_startup_migrations() -> TestResult {
        let temp = tempfile::tempdir().map_err(ctx("temporary parent"))?;
        let home = temp.path().join("absent");
        let cli = crate::cli::Cli::try_parse_from(["harw", "setup", "status", "--json"])
            .map_err(ctx("parse setup status"))?;
        crate::reject_unsupported_json(cli.command.as_ref(), &cli.global)
            .map_err(ctx("setup JSON support"))?;
        crate::run_startup_migrations(&cli.command, Some(home.clone()))
            .map_err(ctx("setup migration gate"))?;
        assert!(!home.exists());
        Ok(())
    }
}
