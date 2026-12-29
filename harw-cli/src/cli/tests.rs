//! Parse-Tests der `harw`-Grammatik.
//!
//! Enthält die aus dem früheren `cli.rs` übernommenen Tests sowie Tests für
//! den neuen Befehlsbaum, die globalen und Sitzungs-Flags und alle
//! versteckten älteren Schreibweisen.

use std::path::PathBuf;

use clap::Parser;
use harw_extension_api::ApprovalMode;

use super::*;
use crate::test_support::{TestError, TestResult, ctx};

#[test]
fn connect_telegram_pairing_parses() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "connect",
        "--channel",
        "telegram",
        "--pair",
        "ABCD-EFGH",
    ])
    .map_err(ctx("Telegram connect must parse"))?;
    let Some(Command::Connect { channel, pair }) = cli.command else {
        return Err(TestError::Unexpected("expected connect command".into()));
    };
    assert_eq!(channel, Channel::Telegram);
    assert_eq!(pair.as_deref(), Some("ABCD-EFGH"));
    Ok(())
}

#[cfg(all(target_os = "linux", feature = "onion"))]
#[test]
fn web_login_binds_one_optional_context_or_step_up_only() -> TestResult {
    let parse = |extra: &[&str]| {
        Cli::try_parse_from(
            [
                "harw",
                "uia",
                "web-login",
                "--host",
                "studio",
                "--origin",
                "https://chat.example.org",
            ]
            .into_iter()
            .chain(extra.iter().copied()),
        )
    };
    let session = "00000000-0000-4000-8000-000000000001";
    let parsed = parse(&["--context-session", session]).map_err(ctx("creator context pairing"))?;
    assert!(
        matches!(parsed.command, Some(Command::Uia { action: UiaAction::WebLogin {
        context_session: Some(id), step_up: None, ..
    }}) if id == session)
    );
    assert!(parse(&[]).is_ok());
    assert!(parse(&["--step-up", "review"]).is_ok());
    assert!(parse(&["--context-session", session, "--step-up", "review"]).is_err());
    assert!(parse(&["--context-session", ""]).is_err());
    assert!(parse(&["--context-session", "../foreign"]).is_err());
    assert!(Cli::try_parse_from(["harw", "uia", "web-login", "--host", "studio"]).is_err());
    assert!(
        Cli::try_parse_from([
            "harw",
            "uia",
            "web-login",
            "--origin",
            "https://chat.example.org"
        ])
        .is_err()
    );
    Ok(())
}

#[test]
fn client_identity_provision_is_an_explicit_operator_action() -> TestResult {
    let parsed = Cli::try_parse_from(["harw", "admin", "onion-client-identity", "provision"])
        .map_err(ctx("client onion provision"))?;
    assert!(matches!(
        parsed.command,
        Some(Command::Admin {
            action: AdminAction::OnionClientIdentity {
                agent_tools: false,
                operation: ClientOnionIdentityOperation::Provision,
            }
        })
    ));
    assert!(Cli::try_parse_from(["harw", "admin", "onion-client-identity"]).is_err());
    Ok(())
}

#[test]
fn resume_is_absent_without_the_flag() -> TestResult {
    let cli = Cli::try_parse_from(["harw"]).map_err(ctx("bare harw parses"))?;

    assert_eq!(cli.chat.resume, None);
    Ok(())
}

#[test]
fn resume_without_a_value_requests_interactive_selection() -> TestResult {
    let short = Cli::try_parse_from(["harw", "-r"]).map_err(ctx("short resume parses"))?;
    let long = Cli::try_parse_from(["harw", "--resume"]).map_err(ctx("long resume parses"))?;

    assert_eq!(short.chat.resume, Some(None));
    assert_eq!(long.chat.resume, Some(None));
    Ok(())
}

#[test]
fn resume_with_a_value_targets_that_session() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "--resume", "session-42"])
        .map_err(ctx("resume selector parses"))?;

    assert_eq!(cli.chat.resume, Some(Some("session-42".to_owned())));
    Ok(())
}

#[test]
fn resume_preserves_a_positional_prompt_when_explicitly_separated() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "-r", "--", "continue this"])
        .map_err(ctx("resume with prompt parses"))?;

    assert_eq!(cli.chat.resume, Some(None));
    assert_eq!(cli.chat.prompt.as_deref(), Some("continue this"));
    Ok(())
}

#[test]
fn resume_does_not_consume_a_subcommand_name() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "--resume", "doctor"])
        .map_err(ctx("resume before subcommand parses"))?;

    assert_eq!(cli.chat.resume, Some(None));
    assert!(matches!(cli.command, Some(Command::Doctor { .. })));
    Ok(())
}

#[test]
fn test_mode_flag_sets_the_requested_mode() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "--mode", "explore"])
        .map_err(ctx("`harw --mode explore` sollte parsen"))?;

    assert_eq!(cli.global.mode.as_deref(), Some("explore"));
    Ok(())
}

#[test]
fn test_mode_flag_rejects_an_unknown_value() {
    // `--mode` wird beim Parsen über `ModeParser` gegen
    // `harw_core::InteractionMode::parse` geprüft; ein unbekannter Modus ist
    // ein Parse-Fehler.
    let result = Cli::try_parse_from(["harw", "--mode", "bogus"]);

    assert!(
        result.is_err(),
        "ein unbekannter --mode-Wert muss scheitern, bekam {result:?}"
    );
}

#[test]
fn test_goal_flag_sets_the_goal_statement() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "--goal", "Alle Tests grün"])
        .map_err(ctx("`harw --goal ...` sollte parsen"))?;

    assert_eq!(cli.global.goal.as_deref(), Some("Alle Tests grün"));
    Ok(())
}

#[test]
fn test_analyze_without_arguments_defaults_to_bottom_up_whole_workspace() -> TestResult {
    let cli =
        Cli::try_parse_from(["harw", "analyze"]).map_err(ctx("`harw analyze` sollte parsen"))?;

    let Some(Command::Analyze(args)) = cli.command else {
        return Err(TestError::Unexpected(format!(
            "erwartete Command::Analyze, bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(args.crate_name, None);
    assert_eq!(args.order, AnalyzeOrder::BottomUp);
    assert!(!args.bottom_up);
    assert!(!args.top_down);
    assert_eq!(args.effective_order(), AnalyzeOrder::BottomUp);
    Ok(())
}

#[test]
fn test_analyze_with_crate_dry_run_and_max_parallel() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "analyze",
        "harw-plan",
        "--dry-run",
        "--max-parallel",
        "4",
    ])
    .map_err(ctx(
        "`harw analyze harw-plan --dry-run --max-parallel 4` sollte parsen",
    ))?;

    let Some(Command::Analyze(args)) = cli.command else {
        return Err(TestError::Unexpected(format!(
            "erwartete Command::Analyze, bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(args.crate_name.as_deref(), Some("harw-plan"));
    assert!(args.dry_run);
    assert_eq!(args.max_parallel, Some(4));
    Ok(())
}

#[test]
fn test_bottom_up_and_top_down_conflict_the_same_way_in_both_orders() -> TestResult {
    let forward = Cli::try_parse_from(["harw", "analyze", "--bottom-up", "--top-down"]);
    let backward = Cli::try_parse_from(["harw", "analyze", "--top-down", "--bottom-up"]);

    // Dokumentiertes Ergebnis: beide Flags gemeinsam sind ein Parse-Fehler,
    // unabhängig von der Reihenfolge — kein stiller Vorrang eines Flags.
    match (forward, backward) {
        (Err(a), Err(b)) => assert_eq!(a.kind(), b.kind()),
        (a, b) => {
            return Err(TestError::Unexpected(format!(
                "beide Reihenfolgen müssen gleich scheitern, bekam {a:?} / {b:?}"
            )));
        }
    }
    Ok(())
}

#[test]
fn test_project_trust_subcommands_parse() -> TestResult {
    let trust = Cli::try_parse_from(["harw", "project", "trust", "/tmp/proj"])
        .map_err(ctx("`harw project trust /tmp/proj` sollte parsen"))?;
    let Some(Command::Project {
        action: ProjectAction::Trust { path },
    }) = trust.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Command::Project(Trust), bekam {:?}",
            trust.command
        )));
    };
    assert_eq!(path, Some(PathBuf::from("/tmp/proj")));

    let untrust = Cli::try_parse_from(["harw", "project", "untrust"])
        .map_err(ctx("`harw project untrust` sollte parsen"))?;
    let Some(Command::Project {
        action: ProjectAction::Untrust { path },
    }) = untrust.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Command::Project(Untrust), bekam {:?}",
            untrust.command
        )));
    };
    assert_eq!(path, None);

    let status = Cli::try_parse_from(["harw", "project", "status", "."])
        .map_err(ctx("`harw project status .` sollte parsen"))?;
    let Some(Command::Project {
        action: ProjectAction::Status { path },
    }) = status.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Command::Project(Status), bekam {:?}",
            status.command
        )));
    };
    assert_eq!(path, Some(PathBuf::from(".")));
    Ok(())
}

#[test]
fn test_verbose_and_add_dir_flags_parse_and_repeat() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "--verbose",
        "--add-dir",
        "/tmp/a",
        "--add-dir",
        "/tmp/b",
    ])
    .map_err(ctx("`--verbose --add-dir ...` sollte parsen"))?;

    assert!(cli.global.verbose);
    assert_eq!(
        cli.global.add_dir,
        vec![PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")]
    );
    Ok(())
}

#[test]
fn test_verbose_and_add_dir_default_to_empty() -> TestResult {
    let cli = Cli::try_parse_from(["harw"]).map_err(ctx("bare harw parses"))?;

    assert!(!cli.global.verbose);
    assert!(cli.global.add_dir.is_empty());
    Ok(())
}

#[test]
fn test_settings_without_action_parses_for_interactive_menu() -> TestResult {
    let cli =
        Cli::try_parse_from(["harw", "settings"]).map_err(ctx("`harw settings` sollte parsen"))?;

    assert!(matches!(
        cli.command,
        Some(Command::Config { action: None })
    ));
    Ok(())
}

#[test]
fn test_settings_provider_add_parses_all_flags() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "settings",
        "provider",
        "add",
        "test",
        "--api",
        "openai-chat",
        "--base-url",
        "http://localhost:1",
        "--auth",
        "env:X",
        "--models",
        "a,b",
    ])
    .map_err(ctx("`harw settings provider add ...` sollte parsen"))?;

    let Some(Command::Config {
        action:
            Some(SettingsAction::Provider {
                action:
                    SettingsProviderAction::Add {
                        name,
                        api,
                        base_url,
                        auth,
                        models,
                        ..
                    },
            }),
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Config(Provider(Add)), bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(name, "test");
    assert_eq!(api, ApiDialect::OpenaiChat);
    assert_eq!(api.as_str(), "openai-chat");
    assert_eq!(base_url, "http://localhost:1");
    assert_eq!(auth.as_deref(), Some("env:X"));
    assert_eq!(models, vec!["a".to_owned(), "b".to_owned()]);
    Ok(())
}

#[test]
fn test_settings_model_default_parses() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "settings", "model", "default", "gpt-5.4"])
        .map_err(ctx("`harw settings model default ...` sollte parsen"))?;

    let Some(Command::Config {
        action:
            Some(SettingsAction::Model {
                action: SettingsModelAction::Default { id },
            }),
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Config(Model(Default)), bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(id, "gpt-5.4");
    Ok(())
}

#[test]
fn test_settings_get_set_default_to_global_scope() -> TestResult {
    let get = Cli::try_parse_from(["harw", "settings", "get", "default_model"])
        .map_err(ctx("`harw settings get ...` sollte parsen"))?;
    let Some(Command::Config {
        action: Some(SettingsAction::Get { key, scope }),
    }) = get.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Config(Get), bekam {:?}",
            get.command
        )));
    };
    assert_eq!(key, "default_model");
    assert!(!scope.global);
    assert!(!scope.project);

    let set = Cli::try_parse_from([
        "harw",
        "settings",
        "set",
        "default_model",
        "gpt-5.4",
        "--project",
    ])
    .map_err(ctx("`harw settings set ... --project` sollte parsen"))?;
    let Some(Command::Config {
        action: Some(SettingsAction::Set { key, value, scope }),
    }) = set.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Config(Set), bekam {:?}",
            set.command
        )));
    };
    assert_eq!(key, "default_model");
    assert_eq!(value.as_deref(), Some("gpt-5.4"));
    assert!(scope.project);
    assert!(!scope.global);
    Ok(())
}

#[test]
fn test_settings_scope_flags_conflict_in_both_orders() -> TestResult {
    let forward = Cli::try_parse_from([
        "harw",
        "settings",
        "get",
        "default_model",
        "--global",
        "--project",
    ]);
    let backward = Cli::try_parse_from([
        "harw",
        "settings",
        "get",
        "default_model",
        "--project",
        "--global",
    ]);

    match (forward, backward) {
        (Err(a), Err(b)) => assert_eq!(a.kind(), b.kind()),
        (a, b) => {
            return Err(TestError::Unexpected(format!(
                "beide Reihenfolgen müssen gleich scheitern, bekam {a:?} / {b:?}"
            )));
        }
    }
    Ok(())
}

#[test]
fn test_settings_permissions_allow_and_deny_parse() -> TestResult {
    let allow = Cli::try_parse_from([
        "harw",
        "settings",
        "permissions",
        "allow",
        "shell.exec",
        "--pattern",
        "cargo check",
    ])
    .map_err(ctx("`harw settings permissions allow ...` sollte parsen"))?;
    assert!(matches!(
        allow.command,
        Some(Command::Config {
            action: Some(SettingsAction::Permissions {
                action: SettingsPermissionsAction::Allow { .. },
            }),
        })
    ));

    let deny = Cli::try_parse_from(["harw", "settings", "permissions", "deny", "fs.write"])
        .map_err(ctx("`harw settings permissions deny ...` sollte parsen"))?;
    assert!(matches!(
        deny.command,
        Some(Command::Config {
            action: Some(SettingsAction::Permissions {
                action: SettingsPermissionsAction::Deny { .. },
            }),
        })
    ));
    Ok(())
}

#[test]
fn test_models_without_action_parses_for_list() -> TestResult {
    let cli =
        Cli::try_parse_from(["harw", "models"]).map_err(ctx("`harw models` sollte parsen"))?;
    assert!(matches!(cli.command, Some(Command::Model { action: None })));
    Ok(())
}

#[test]
fn test_models_scan_parses_provider_and_flags() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "models",
        "scan",
        "openrouter",
        "--add",
        "--free-only",
    ])
    .map_err(ctx("`harw models scan ...` sollte parsen"))?;
    let Some(Command::Model {
        action:
            Some(ModelsAction::Scan {
                provider,
                add,
                free_only,
                prune,
            }),
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Model(Scan), bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(provider.as_deref(), Some("openrouter"));
    assert!(add);
    assert!(free_only);
    assert!(!prune);
    Ok(())
}

#[test]
fn test_models_scan_without_provider_defaults_to_all() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "models", "scan"])
        .map_err(ctx("`harw models scan` sollte parsen"))?;
    let Some(Command::Model {
        action:
            Some(ModelsAction::Scan {
                provider,
                add,
                free_only,
                prune,
            }),
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Model(Scan), bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(provider, None);
    assert!(!add);
    assert!(!free_only);
    assert!(!prune);
    Ok(())
}

#[test]
fn test_models_scan_parses_prune_flag() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "models", "scan", "--prune"])
        .map_err(ctx("`harw models scan --prune` sollte parsen"))?;
    let Some(Command::Model {
        action: Some(ModelsAction::Scan { prune, .. }),
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Model(Scan), bekam {:?}",
            cli.command
        )));
    };
    assert!(prune);
    Ok(())
}

#[test]
fn test_models_add_and_delete_parse_targets_and_picker_mode() -> TestResult {
    let cli =
        Cli::try_parse_from(["harw", "models", "add"]).map_err(ctx("picker mode should parse"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Model {
            action: Some(ModelsAction::Add { target: None, .. })
        })
    ));

    let cli = Cli::try_parse_from(["harw", "models", "add", "mistral/mistral-medium-2604"])
        .map_err(ctx("add target should parse"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Model {
            action: Some(ModelsAction::Add { target: Some(target), .. })
        }) if target == "mistral/mistral-medium-2604"
    ));

    let cli = Cli::try_parse_from(["harw", "models", "delete", "openrouter/meta-llama/x"])
        .map_err(ctx("delete target should parse"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Model {
            action: Some(ModelsAction::Remove { target, .. })
        }) if target == "openrouter/meta-llama/x"
    ));
    Ok(())
}

#[test]
fn test_models_internal_show_parses() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "models", "internal"])
        .map_err(ctx("`harw models internal` sollte parsen"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Model {
            action: Some(ModelsAction::Internal { action: None }),
        })
    ));

    let cli = Cli::try_parse_from(["harw", "models", "internal", "show"])
        .map_err(ctx("`harw models internal show` sollte parsen"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Model {
            action: Some(ModelsAction::Internal {
                action: Some(InternalAction::Show),
            }),
        })
    ));
    Ok(())
}

#[test]
fn test_models_internal_set_parses_point_model_and_provider() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "models",
        "internal",
        "set",
        "session-title",
        "nvidia/nemotron-3.5-lightning",
        "--provider",
        "openrouter",
    ])
    .map_err(ctx("`harw models internal set ...` sollte parsen"))?;
    let Some(Command::Model {
        action:
            Some(ModelsAction::Internal {
                action:
                    Some(InternalAction::Set {
                        point,
                        model,
                        provider,
                    }),
            }),
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Model(Internal(Set)), bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(point, "session-title");
    assert_eq!(model, "nvidia/nemotron-3.5-lightning");
    assert_eq!(provider.as_deref(), Some("openrouter"));
    Ok(())
}

#[test]
fn test_models_internal_main_and_reset_parse() -> TestResult {
    let main = Cli::try_parse_from(["harw", "models", "internal", "main", "explorer"])
        .map_err(ctx("`harw models internal main ...` sollte parsen"))?;
    assert!(matches!(
        main.command,
        Some(Command::Model {
            action: Some(ModelsAction::Internal {
                action: Some(InternalAction::Main { .. }),
            }),
        })
    ));

    let reset = Cli::try_parse_from(["harw", "models", "internal", "reset", "research"])
        .map_err(ctx("`harw models internal reset ...` sollte parsen"))?;
    assert!(matches!(
        reset.command,
        Some(Command::Model {
            action: Some(ModelsAction::Internal {
                action: Some(InternalAction::Reset { .. }),
            }),
        })
    ));
    Ok(())
}

#[test]
fn test_models_internal_openrouter_defaults_accepts_on_off_only() -> TestResult {
    let on = Cli::try_parse_from(["harw", "models", "internal", "openrouter-defaults", "on"])
        .map_err(ctx("`on` sollte parsen"))?;
    assert!(matches!(
        on.command,
        Some(Command::Model {
            action: Some(ModelsAction::Internal {
                action: Some(InternalAction::OpenrouterDefaults { state: OnOff::On }),
            }),
        })
    ));

    let invalid =
        Cli::try_parse_from(["harw", "models", "internal", "openrouter-defaults", "maybe"]);
    assert!(invalid.is_err(), "ungültiger Zustand muss scheitern");
    Ok(())
}

#[test]
fn test_models_default_parses() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "models", "default", "gpt-5.4"])
        .map_err(ctx("`harw models default ...` sollte parsen"))?;
    let Some(Command::Model {
        action: Some(ModelsAction::Default { id }),
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Model(Default), bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(id, "gpt-5.4");
    Ok(())
}

#[test]
fn test_web_rejects_config_dir_flag() {
    let result = Cli::try_parse_from(["harw", "web", "--config-dir", "/tmp/cfg"]);

    assert!(
        result.is_err(),
        "`harw web --config-dir` darf nicht mehr parsen, bekam {result:?}"
    );
}

// ── harw web: --system / --systemd-socket / --socket-group (H9) ─────────

/// Zerlegt `harw web …` in (socket, system, systemd_socket, socket_group).
type WebFlags = (Option<PathBuf>, bool, bool, Option<String>);

#[test]
fn web_tailnet_flag_parses_with_default_and_explicit_port() -> TestResult {
    for (args, port) in [
        (&["harw", "web", "--tailnet"][..], 8443),
        (
            &["harw", "web", "--tailnet", "--tailnet-port", "9443"][..],
            9443,
        ),
    ] {
        let cli = Cli::try_parse_from(args).map_err(ctx("`harw web --tailnet` sollte parsen"))?;
        match cli.command {
            Some(Command::Web {
                tailnet,
                tailnet_port,
                ..
            }) => {
                assert!(tailnet);
                assert_eq!(tailnet_port, port);
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartete web, bekam {other:?}"
                )));
            }
        }
    }
    assert!(
        Cli::try_parse_from(["harw", "web", "--tailnet-port", "9443"]).is_err(),
        "--tailnet-port ohne --tailnet muss abgelehnt werden"
    );
    Ok(())
}

fn parse_web(args: &[&str]) -> TestResult<WebFlags> {
    let cli = Cli::try_parse_from(args).map_err(ctx("`harw web …` sollte parsen"))?;
    match cli.command {
        Some(Command::Web {
            socket,
            system,
            systemd_socket,
            socket_group,
            ..
        }) => Ok((socket, system, systemd_socket, socket_group)),
        other => Err(TestError::Unexpected(format!(
            "erwartete web, bekam {other:?}"
        ))),
    }
}

#[test]
fn test_web_without_flags_is_the_dev_fallback() -> TestResult {
    assert_eq!(parse_web(&["harw", "web"])?, (None, false, false, None));
    Ok(())
}

#[test]
fn test_web_system_flags_parse() -> TestResult {
    assert_eq!(
        parse_web(&["harw", "web", "--system"])?,
        (None, true, false, None)
    );
    assert_eq!(
        parse_web(&[
            "harw",
            "web",
            "--system",
            "--socket",
            "/run/harw/infra/control.sock",
            "--socket-group",
            "harw-control",
        ])?,
        (
            Some(PathBuf::from("/run/harw/infra/control.sock")),
            true,
            false,
            Some("harw-control".to_owned())
        )
    );
    assert_eq!(
        parse_web(&["harw", "web", "--systemd-socket"])?,
        (None, false, true, None)
    );
    assert_eq!(
        parse_web(&["harw", "web", "--system", "--systemd-socket"])?,
        (None, true, true, None)
    );
    Ok(())
}

#[test]
fn test_web_rejects_contradicting_listener_flags() {
    for args in [
        &["harw", "web", "--systemd-socket", "--socket", "/tmp/x.sock"][..],
        &[
            "harw",
            "web",
            "--system",
            "--systemd-socket",
            "--socket-group",
            "g",
        ][..],
        &["harw", "web", "--socket-group", "g"][..],
    ] {
        let result = Cli::try_parse_from(args);
        assert!(
            result.is_err(),
            "{args:?} darf nicht parsen, bekam {result:?}"
        );
    }
}

#[test]
fn test_cloudflare_mcp_setup_and_check_parse() -> TestResult {
    let setup = Cli::try_parse_from(["harw", "mcp", "setup", "cloudflare"])
        .map_err(ctx("Cloudflare MCP setup muss parsen"))?;
    assert!(matches!(
        setup.command,
        Some(Command::Mcp {
            action: McpAction::Setup {
                server: McpServer::Cloudflare
            }
        })
    ));

    let check = Cli::try_parse_from(["harw", "mcp", "check"])
        .map_err(ctx("Cloudflare MCP check muss parsen"))?;
    assert!(matches!(
        check.command,
        Some(Command::Mcp {
            action: McpAction::Check {
                server: McpServer::Cloudflare
            }
        })
    ));
    Ok(())
}

#[test]
fn test_lens_build_parses_with_source_and_force() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "lens", "build", "--source", "docs", "--force"])
        .map_err(ctx("`harw lens build --source docs --force` muss parsen"))?;
    let Some(Command::Lens {
        action: Some(LensAction::Build { source, force }),
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Lens(Build), bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(source, Some(LensSource::Docs));
    assert!(force);
    Ok(())
}

#[test]
fn test_lens_build_without_flags_defaults_source_to_none_and_force_to_false() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "lens", "build"])
        .map_err(ctx("`harw lens build` muss parsen"))?;
    let Some(Command::Lens {
        action: Some(LensAction::Build { source, force }),
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Lens(Build), bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(source, None);
    assert!(!force);
    Ok(())
}

#[test]
fn test_lens_status_parses() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "lens", "status"])
        .map_err(ctx("`harw lens status` muss parsen"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Lens {
            action: Some(LensAction::Status)
        })
    ));
    Ok(())
}

#[test]
fn test_lens_without_subcommand_parses_with_no_action() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "lens"]).map_err(ctx("`harw lens` muss parsen"))?;
    assert!(matches!(cli.command, Some(Command::Lens { action: None })));
    Ok(())
}

// ── Gesamte Grammatik ───────────────────────────────────────────────────

#[test]
fn test_command_passes_clap_debug_assertions() {
    // Prüft u. a. doppelte Argument-IDs, Kurzflags und Konflikt-Verweise im
    // gesamten Baum, auch in versteckten Varianten.
    command().debug_assert();
}

#[test]
fn test_command_parses_the_same_as_the_derived_parser() -> TestResult {
    let matches = command()
        .try_get_matches_from(["harw", "--json", "session", "list", "--all"])
        .map_err(ctx("`command()` muss `session list --all` parsen"))?;
    assert!(matches.get_flag("json"));
    let Some(("session", session)) = matches.subcommand() else {
        return Err(TestError::Unexpected(format!(
            "erwartete Subcommand `session`, bekam {:?}",
            matches.subcommand_name()
        )));
    };
    assert_eq!(session.subcommand_name(), Some("list"));
    Ok(())
}

#[test]
fn test_legacy_commands_are_hidden_but_still_known() -> TestResult {
    let cmd = command();
    for name in ["connect", "lens", "catalog", "run", "classify", "install"] {
        let sub = cmd
            .find_subcommand(name)
            .ok_or_else(|| TestError::Unexpected(format!("`{name}` fehlt in der Grammatik")))?;
        assert!(sub.is_hide_set(), "`{name}` muss versteckt sein");
    }
    for name in [
        "chat",
        "exec",
        "session",
        "config",
        "provider",
        "model",
        "agent",
        "uia",
        "knowledge",
        "jobs",
        "cycle",
        "channel",
        "debug",
        "dod",
    ] {
        let sub = cmd
            .find_subcommand(name)
            .ok_or_else(|| TestError::Unexpected(format!("`{name}` fehlt in der Grammatik")))?;
        assert!(!sub.is_hide_set(), "`{name}` muss sichtbar sein");
    }
    Ok(())
}

// ── Arbeiten: chat, exec, session ───────────────────────────────────────

#[test]
fn test_bare_harw_starts_chat_without_subcommand() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "hallo"]).map_err(ctx("`harw hallo` sollte parsen"))?;
    assert!(cli.command.is_none());
    assert_eq!(cli.chat.prompt.as_deref(), Some("hallo"));
    assert!(!cli.chat.all);
    Ok(())
}

#[test]
fn test_root_all_flag_combines_with_resume() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "-r", "--all"])
        .map_err(ctx("`harw -r --all` sollte parsen"))?;
    assert_eq!(cli.chat.resume, Some(None));
    assert!(cli.chat.all);
    Ok(())
}

#[test]
fn test_chat_subcommand_parses_prompt_resume_and_all() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "chat", "--all", "-r", "abc123"])
        .map_err(ctx("`harw chat --all -r abc123` sollte parsen"))?;
    let Some(Command::Chat(args)) = cli.command else {
        return Err(TestError::Unexpected(format!(
            "erwartete Command::Chat, bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(args.resume, Some(Some("abc123".to_owned())));
    assert!(args.all);
    assert_eq!(args.prompt, None);

    let cli = Cli::try_parse_from(["harw", "chat", "erkläre das Projekt"])
        .map_err(ctx("`harw chat PROMPT` sollte parsen"))?;
    let Some(Command::Chat(args)) = cli.command else {
        return Err(TestError::Unexpected(format!(
            "erwartete Command::Chat, bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(args.prompt.as_deref(), Some("erkläre das Projekt"));
    assert_eq!(args.resume, None);
    Ok(())
}

#[test]
fn test_all_flag_is_not_global() {
    let result = Cli::try_parse_from(["harw", "doctor", "--all"]);
    assert!(
        result.is_err(),
        "`--all` gehört nur zu chat bzw. `session list`, bekam {result:?}"
    );
}

#[test]
fn test_exec_collects_all_prompt_words() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "exec", "fix", "the", "tests"])
        .map_err(ctx("`harw exec fix the tests` sollte parsen"))?;
    let Some(Command::Exec(args)) = cli.command else {
        return Err(TestError::Unexpected(format!(
            "erwartete Command::Exec, bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(args.prompt, vec!["fix", "the", "tests"]);
    Ok(())
}

#[test]
fn test_exec_requires_a_prompt() {
    let result = Cli::try_parse_from(["harw", "exec"]);
    assert!(
        result.is_err(),
        "`harw exec` ohne Prompt muss scheitern, bekam {result:?}"
    );
}

#[test]
fn test_exec_accepts_session_flags_before_the_subcommand() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "--approval",
        "full",
        "--model",
        "openrouter/x",
        "exec",
        "los",
    ])
    .map_err(ctx("Sitzungs-Flags vor `exec` sollten parsen"))?;
    assert_eq!(cli.global.approval, Some(ApprovalMode::FullAccess));
    assert_eq!(cli.global.model.as_deref(), Some("openrouter/x"));
    assert!(matches!(cli.command, Some(Command::Exec(_))));
    Ok(())
}

#[test]
fn test_session_list_show_and_resume_parse() -> TestResult {
    let list = Cli::try_parse_from(["harw", "session", "list", "--all"])
        .map_err(ctx("`harw session list --all` sollte parsen"))?;
    assert!(matches!(
        list.command,
        Some(Command::Session {
            action: SessionAction::List { all: true, .. }
        })
    ));

    let list = Cli::try_parse_from(["harw", "session", "list"])
        .map_err(ctx("`harw session list` sollte parsen"))?;
    assert!(matches!(
        list.command,
        Some(Command::Session {
            action: SessionAction::List { all: false, .. }
        })
    ));

    let show = Cli::try_parse_from(["harw", "session", "show", "abc"])
        .map_err(ctx("`harw session show abc` sollte parsen"))?;
    assert!(matches!(
        show.command,
        Some(Command::Session {
            action: SessionAction::Show { id }
        }) if id == "abc"
    ));

    let resume = Cli::try_parse_from(["harw", "session", "resume", "abc"])
        .map_err(ctx("`harw session resume abc` sollte parsen"))?;
    assert!(matches!(
        resume.command,
        Some(Command::Session {
            action: SessionAction::Resume { id }
        }) if id == "abc"
    ));

    let backfill = Cli::try_parse_from([
        "harw",
        "sessions",
        "backfill-projects",
        "--dry-run",
        "--since",
        "2026-01-31",
    ])
    .map_err(ctx("`harw sessions backfill-projects` sollte parsen"))?;
    assert!(matches!(
        backfill.command,
        Some(Command::Session {
            action: SessionAction::BackfillProjects(args)
        }) if args.dry_run && args.since.as_deref() == Some("2026-01-31")
    ));

    let missing = Cli::try_parse_from(["harw", "session", "show"]);
    assert!(missing.is_err(), "`session show` ohne ID muss scheitern");
    Ok(())
}

// ── Konfiguration: config, provider, model ──────────────────────────────

#[test]
fn test_config_is_the_canonical_name_of_settings() -> TestResult {
    let cli =
        Cli::try_parse_from(["harw", "config"]).map_err(ctx("`harw config` sollte parsen"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Config { action: None })
    ));

    let cli = Cli::try_parse_from(["harw", "config", "get", "default_model"])
        .map_err(ctx("`harw config get ...` sollte parsen"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Config {
            action: Some(SettingsAction::Get { key, .. })
        }) if key == "default_model"
    ));
    Ok(())
}

#[test]
fn test_config_permissions_set_mode_does_not_leak_into_global_flags() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "config", "permissions", "set-mode", "full"])
        .map_err(ctx("`harw config permissions set-mode full` sollte parsen"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Config {
            action: Some(SettingsAction::Permissions {
                action: SettingsPermissionsAction::SetMode { .. },
            }),
        })
    ));
    assert_eq!(cli.global.mode, None);
    assert_eq!(cli.global.approval, None);
    assert!(cli.global.session_flags_used().is_empty());
    Ok(())
}

#[test]
fn test_provider_add_parses_all_flags() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "provider",
        "add",
        "lokal",
        "--api",
        "ollama",
        "--base-url",
        "http://localhost:11434",
        "--models",
        "a,b",
    ])
    .map_err(ctx("`harw provider add ...` sollte parsen"))?;
    let Some(Command::Provider {
        action:
            ProviderAction::Add {
                name,
                api,
                base_url,
                auth,
                models,
                no_auth,
                ..
            },
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Provider(Add), bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(name, "lokal");
    assert_eq!(api, ApiDialect::Ollama);
    assert_eq!(base_url, "http://localhost:11434");
    assert_eq!(auth, None);
    assert_eq!(models, vec!["a".to_owned(), "b".to_owned()]);
    assert!(!no_auth);
    Ok(())
}

/// Runde 7, Teil L1: `--no-auth` und `--auth-header` parsen; `--no-auth`
/// schließt `--auth` aus.
#[test]
fn test_provider_add_parses_no_auth_and_auth_header() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "provider",
        "add",
        "vllm",
        "--api",
        "openai-chat",
        "--base-url",
        "http://localhost:8000/v1",
        "--no-auth",
    ])
    .map_err(ctx("`harw provider add --no-auth` sollte parsen"))?;
    let Some(Command::Provider {
        action:
            ProviderAction::Add {
                no_auth,
                auth_header,
                ..
            },
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Provider(Add), bekam {:?}",
            cli.command
        )));
    };
    assert!(no_auth);
    assert_eq!(auth_header, None);

    let cli = Cli::try_parse_from([
        "harw",
        "provider",
        "add",
        "gw",
        "--api",
        "openai-chat",
        "--base-url",
        "https://gw.example/v1",
        "--auth",
        "env:GW_KEY",
        "--auth-header",
        "x-api-key",
    ])
    .map_err(ctx("`--auth-header x-api-key` sollte parsen"))?;
    let Some(Command::Provider {
        action: ProviderAction::Add { auth_header, .. },
    }) = cli.command
    else {
        return Err(TestError::Unexpected("erwartete Provider(Add)".to_owned()));
    };
    assert_eq!(auth_header.as_deref(), Some("x-api-key"));

    for conflicting in [
        vec!["--no-auth", "--auth", "env:X"],
        vec!["--no-auth", "--auth-header", "bearer"],
        vec!["--auth-header", "basic"],
    ] {
        let mut args = vec![
            "harw",
            "provider",
            "add",
            "x",
            "--api",
            "openai-chat",
            "--base-url",
            "http://localhost:1/v1",
        ];
        args.extend(conflicting.iter().copied());
        assert!(Cli::try_parse_from(args).is_err(), "{conflicting:?}");
    }
    Ok(())
}

#[test]
fn test_provider_scan_list_and_toggles_parse() -> TestResult {
    let scan = Cli::try_parse_from([
        "harw",
        "provider",
        "scan",
        "openrouter",
        "--free-only",
        "--prune",
    ])
    .map_err(ctx("`harw provider scan ...` sollte parsen"))?;
    let Some(Command::Provider {
        action:
            ProviderAction::Scan {
                provider,
                free_only,
                prune,
            },
    }) = scan.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Provider(Scan), bekam {:?}",
            scan.command
        )));
    };
    assert_eq!(provider.as_deref(), Some("openrouter"));
    assert!(free_only);
    assert!(prune);

    let scan_all = Cli::try_parse_from(["harw", "provider", "scan"])
        .map_err(ctx("`harw provider scan` sollte parsen"))?;
    assert!(matches!(
        scan_all.command,
        Some(Command::Provider {
            action: ProviderAction::Scan {
                provider: None,
                free_only: false,
                prune: false,
            }
        })
    ));

    let list = Cli::try_parse_from(["harw", "provider", "list"])
        .map_err(ctx("`harw provider list` sollte parsen"))?;
    assert!(matches!(
        list.command,
        Some(Command::Provider {
            action: ProviderAction::List
        })
    ));

    for (verb, check) in [("remove", 0_u8), ("enable", 1), ("disable", 2)] {
        let cli = Cli::try_parse_from(["harw", "provider", verb, "x"])
            .map_err(ctx("`harw provider remove|enable|disable x` sollte parsen"))?;
        let ok = match (check, &cli.command) {
            (
                0,
                Some(Command::Provider {
                    action: ProviderAction::Remove { name },
                }),
            )
            | (
                1,
                Some(Command::Provider {
                    action: ProviderAction::Enable { name },
                }),
            )
            | (
                2,
                Some(Command::Provider {
                    action: ProviderAction::Disable { name },
                }),
            ) => name == "x",
            _ => false,
        };
        assert!(ok, "`provider {verb} x` falsch geparst: {:?}", cli.command);
    }
    Ok(())
}

#[test]
fn test_model_catalog_refresh_and_remove_parse() -> TestResult {
    let catalog = Cli::try_parse_from(["harw", "model", "catalog", "--refresh"])
        .map_err(ctx("`harw model catalog --refresh` sollte parsen"))?;
    assert!(matches!(
        catalog.command,
        Some(Command::Model {
            action: Some(ModelsAction::Catalog { refresh: true })
        })
    ));

    let catalog = Cli::try_parse_from(["harw", "model", "catalog"])
        .map_err(ctx("`harw model catalog` sollte parsen"))?;
    assert!(matches!(
        catalog.command,
        Some(Command::Model {
            action: Some(ModelsAction::Catalog { refresh: false })
        })
    ));

    let remove = Cli::try_parse_from(["harw", "model", "remove", "openrouter/x"])
        .map_err(ctx("`harw model remove ...` sollte parsen"))?;
    assert!(matches!(
        remove.command,
        Some(Command::Model {
            action: Some(ModelsAction::Remove { target, .. })
        }) if target == "openrouter/x"
    ));

    let bare = Cli::try_parse_from(["harw", "model"]).map_err(ctx("`harw model` sollte parsen"))?;
    assert!(matches!(
        bare.command,
        Some(Command::Model { action: None })
    ));
    Ok(())
}

#[test]
fn test_model_internal_set_positional_model_does_not_set_global_model() -> TestResult {
    // Das positionale `model` von `internal set` und das globale `--model`
    // tragen verschiedene IDs; der Wert darf nicht nach oben durchsickern.
    let cli = Cli::try_parse_from(["harw", "model", "internal", "set", "explorer", "some/model"])
        .map_err(ctx("`harw model internal set ...` sollte parsen"))?;
    assert_eq!(cli.global.model, None);
    assert!(matches!(
        cli.command,
        Some(Command::Model {
            action: Some(ModelsAction::Internal {
                action: Some(InternalAction::Set { model, .. }),
            }),
        }) if model == "some/model"
    ));
    Ok(())
}

// ── Agenten und Wissen: agent, knowledge, jobs ──────────────────────────

#[test]
fn test_agent_skills_and_plugins_pass_hyphen_arguments_through() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw", "agent", "skills", "install", "--force", "-x", "pfad",
    ])
    .map_err(ctx(
        "`harw agent skills install --force -x pfad` sollte parsen",
    ))?;
    let Some(Command::Agent {
        action: AgentAction::Skills { args },
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Agent(Skills), bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(args, vec!["install", "--force", "-x", "pfad"]);

    let cli = Cli::try_parse_from(["harw", "agent", "skills"])
        .map_err(ctx("`harw agent skills` ohne Argumente sollte parsen"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Agent {
            action: AgentAction::Skills { args }
        }) if args.is_empty()
    ));

    let cli = Cli::try_parse_from(["harw", "--json", "agent", "plugins", "list"])
        .map_err(ctx("`harw --json agent plugins list` sollte parsen"))?;
    assert!(cli.global.json);
    assert!(matches!(
        cli.command,
        Some(Command::Agent {
            action: AgentAction::Plugins { args }
        }) if args == vec!["list".to_owned()]
    ));

    // Plan R9, Teil C: `harw agent list [SUCHE]` zeigt den Agenten-Roster.
    let cli = Cli::try_parse_from(["harw", "agent", "list", "analyse"])
        .map_err(ctx("`harw agent list analyse` sollte parsen"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Agent {
            action: AgentAction::List { query }
        }) if query.as_deref() == Some("analyse")
    ));

    let cli = Cli::try_parse_from(["harw", "agent", "uia-new"])
        .map_err(ctx("`harw agent uia-new` sollte parsen"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Agent {
            action: AgentAction::UiaNew
        })
    ));
    Ok(())
}

#[test]
fn test_diary_search_keeps_literal_after_option_terminator() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "knowledge",
        "diary",
        "search",
        "--agent",
        "root",
        "--",
        "--from=example",
    ])
    .map_err(ctx("typed diary search parses"))?;
    crate::reject_misplaced_session_flags(cli.command.as_ref(), &cli.global)
        .map_err(ctx("--agent is a diary filter"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Knowledge {
            action: KnowledgeAction::Diary {
                action: DiaryAction::Search { text, agent, from: None, to: None }
            }
        }) if text == "--from=example" && agent.as_deref() == Some("root")
    ));
    Ok(())
}

#[test]
fn test_diary_show_rejects_other_session_flags() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "knowledge",
        "diary",
        "show",
        "--agent",
        "root",
        "--mode",
        "explore",
    ])
    .map_err(ctx("typed diary show parses"))?;
    let message = crate::reject_misplaced_session_flags(cli.command.as_ref(), &cli.global)
        .err()
        .ok_or(TestError::Missing("diary show rejects --mode"))?;
    assert!(message.contains("`--mode`"), "{message}");
    assert!(!message.contains("`--agent`"), "{message}");
    Ok(())
}

#[test]
fn test_knowledge_memory_proposals_and_index_parse() -> TestResult {
    let memory = Cli::try_parse_from(["harw", "knowledge", "memory", "search", "rust --tief"])
        .map_err(ctx("`harw knowledge memory search ...` sollte parsen"))?;
    assert!(matches!(
        memory.command,
        Some(Command::Knowledge {
            action: KnowledgeAction::Memory { args }
        }) if args == vec!["search".to_owned(), "rust --tief".to_owned()]
    ));

    let proposals = Cli::try_parse_from(["harw", "knowledge", "proposals", "list"])
        .map_err(ctx("`harw knowledge proposals list` sollte parsen"))?;
    assert!(matches!(
        proposals.command,
        Some(Command::Knowledge {
            action: KnowledgeAction::Proposals { args }
        }) if args == vec!["list".to_owned()]
    ));

    let index = Cli::try_parse_from(["harw", "knowledge", "index"])
        .map_err(ctx("`harw knowledge index` sollte parsen"))?;
    assert!(matches!(
        index.command,
        Some(Command::Knowledge {
            action: KnowledgeAction::Index { action: None }
        })
    ));

    let build = Cli::try_parse_from([
        "harw",
        "knowledge",
        "index",
        "build",
        "--source",
        "knowledge",
    ])
    .map_err(ctx(
        "`harw knowledge index build --source knowledge` sollte parsen",
    ))?;
    assert!(matches!(
        build.command,
        Some(Command::Knowledge {
            action: KnowledgeAction::Index {
                action: Some(LensAction::Build {
                    source: Some(LensSource::Knowledge),
                    force: false,
                })
            }
        })
    ));
    Ok(())
}

#[test]
fn test_jobs_approve_note_and_deny_reason_parse() -> TestResult {
    let approve = Cli::try_parse_from(["harw", "jobs", "approve", "job-1", "--note", "passt"])
        .map_err(ctx("`harw jobs approve job-1 --note passt` sollte parsen"))?;
    let Some(Command::Jobs {
        action: JobsAction::Approve { id, note },
    }) = approve.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Jobs(Approve), bekam {:?}",
            approve.command
        )));
    };
    assert_eq!(id, "job-1");
    assert_eq!(note.as_deref(), Some("passt"));

    let deny = Cli::try_parse_from(["harw", "jobs", "deny", "job-2", "--reason", "zu riskant"])
        .map_err(ctx("`harw jobs deny job-2 --reason ...` sollte parsen"))?;
    let Some(Command::Jobs {
        action: JobsAction::Deny { id, reason },
    }) = deny.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Jobs(Deny), bekam {:?}",
            deny.command
        )));
    };
    assert_eq!(id, "job-2");
    assert_eq!(reason.as_deref(), Some("zu riskant"));

    let approve_plain = Cli::try_parse_from(["harw", "jobs", "approve", "job-3"])
        .map_err(ctx("`harw jobs approve job-3` sollte parsen"))?;
    assert!(matches!(
        approve_plain.command,
        Some(Command::Jobs {
            action: JobsAction::Approve { note: None, .. }
        })
    ));
    Ok(())
}

#[test]
fn test_jobs_list_show_cancel_retry_parse() -> TestResult {
    let list = Cli::try_parse_from(["harw", "jobs", "list"])
        .map_err(ctx("`harw jobs list` sollte parsen"))?;
    assert!(matches!(
        list.command,
        Some(Command::Jobs {
            action: JobsAction::List { filter: None, .. }
        })
    ));

    let filtered = Cli::try_parse_from(["harw", "jobs", "list", "offen"])
        .map_err(ctx("`harw jobs list offen` sollte parsen"))?;
    assert!(matches!(
        filtered.command,
        Some(Command::Jobs {
            action: JobsAction::List { filter: Some(f), .. }
        }) if f == "offen"
    ));

    for verb in ["show", "cancel", "retry"] {
        let cli = Cli::try_parse_from(["harw", "jobs", verb, "job-9"])
            .map_err(ctx("`harw jobs show|cancel|retry ID` sollte parsen"))?;
        let ok = matches!(
            &cli.command,
            Some(Command::Jobs {
                action: JobsAction::Show { id } | JobsAction::Cancel { id } | JobsAction::Retry { id }
            }) if id == "job-9"
        );
        assert!(ok, "`jobs {verb} job-9` falsch geparst: {:?}", cli.command);
    }
    Ok(())
}

#[test]
fn test_cycle_list_status_stop_parse() -> TestResult {
    let list =
        Cli::try_parse_from(["harw", "cycle", "list"]).map_err(ctx("`harw cycle list` parsen"))?;
    assert!(matches!(
        list.command,
        Some(Command::Cycle {
            action: CycleAction::List {
                state: None,
                limit: None
            }
        })
    ));

    let filtered = Cli::try_parse_from(["harw", "cycle", "list", "running", "--limit", "20"])
        .map_err(ctx("`harw cycle list running --limit 20` sollte parsen"))?;
    assert!(matches!(
        filtered.command,
        Some(Command::Cycle {
            action: CycleAction::List { state: Some(state), limit: Some(20) }
        }) if state == "running"
    ));

    let status = Cli::try_parse_from(["harw", "cycle", "status", "x"])
        .map_err(ctx("`harw cycle status x` sollte parsen"))?;
    assert!(matches!(
        status.command,
        Some(Command::Cycle {
            action: CycleAction::Status { id }
        }) if id == "x"
    ));

    let stop = Cli::try_parse_from(["harw", "cycle", "stop", "x", "--reason", "r"])
        .map_err(ctx("`harw cycle stop x --reason r` sollte parsen"))?;
    assert!(matches!(
        stop.command,
        Some(Command::Cycle {
            action: CycleAction::Stop { id, reason: Some(reason) }
        }) if id == "x" && reason == "r"
    ));

    let stop_plain = Cli::try_parse_from(["harw", "cycle", "stop", "x"])
        .map_err(ctx("`harw cycle stop x` sollte parsen"))?;
    assert!(matches!(
        stop_plain.command,
        Some(Command::Cycle {
            action: CycleAction::Stop { reason: None, .. }
        })
    ));

    // Ein Verb ohne Auftrags-ID und ein unbekanntes Verb sind Parse-Fehler.
    assert!(Cli::try_parse_from(["harw", "cycle", "status"]).is_err());
    assert!(Cli::try_parse_from(["harw", "cycle", "kill", "x"]).is_err());
    Ok(())
}

// ── Dienste und System: channel, debug, sandbox ─────────────────────────

#[test]
fn test_channel_connect_telegram_with_pairing_code_parses() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "channel",
        "connect",
        "telegram",
        "--pair",
        "ABCD-EFGH",
    ])
    .map_err(ctx(
        "`harw channel connect telegram --pair ...` sollte parsen",
    ))?;
    let Some(Command::Channel {
        action: ChannelAction::Connect { channel, pair },
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Channel(Connect), bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(channel, Channel::Telegram);
    assert_eq!(pair.as_deref(), Some("ABCD-EFGH"));

    let misspelled = Cli::try_parse_from(["harw", "channel", "connect", "telegaram"]);
    assert!(misspelled.is_err(), "`telegaram` muss abgelehnt werden");
    Ok(())
}

#[test]
fn test_debug_echo_and_classify_parse() -> TestResult {
    let echo = Cli::try_parse_from(["harw", "debug", "echo", "hallo", "welt"])
        .map_err(ctx("`harw debug echo hallo welt` sollte parsen"))?;
    assert!(matches!(
        echo.command,
        Some(Command::Debug {
            action: DebugAction::Echo { input }
        }) if input == vec!["hallo".to_owned(), "welt".to_owned()]
    ));

    let classify = Cli::try_parse_from(["harw", "debug", "classify", "was", "ist", "das"])
        .map_err(ctx("`harw debug classify ...` sollte parsen"))?;
    assert!(matches!(
        classify.command,
        Some(Command::Debug {
            action: DebugAction::Classify { input }
        }) if input.len() == 3
    ));

    let empty = Cli::try_parse_from(["harw", "debug", "echo"]);
    assert!(empty.is_err(), "`debug echo` ohne Eingabe muss scheitern");
    Ok(())
}

#[test]
fn test_sandbox_without_action_and_with_status_parse() -> TestResult {
    let bare =
        Cli::try_parse_from(["harw", "sandbox"]).map_err(ctx("`harw sandbox` sollte parsen"))?;
    assert!(matches!(
        bare.command,
        Some(Command::Sandbox { action: None })
    ));

    let status = Cli::try_parse_from(["harw", "sandbox", "status"])
        .map_err(ctx("`harw sandbox status` sollte parsen"))?;
    assert!(matches!(
        status.command,
        Some(Command::Sandbox {
            action: Some(SandboxAction::Status)
        })
    ));
    Ok(())
}

// ── Versteckte ältere Schreibweisen ─────────────────────────────────────

#[test]
fn test_legacy_settings_provider_add_maps_to_config() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "settings",
        "provider",
        "add",
        "x",
        "--api",
        "openai-chat",
        "--base-url",
        "http://localhost:1",
    ])
    .map_err(ctx("`harw settings provider add ...` sollte parsen"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Config {
            action: Some(SettingsAction::Provider {
                action: SettingsProviderAction::Add { .. }
            })
        })
    ));
    Ok(())
}

#[test]
fn test_legacy_models_delete_maps_to_model_remove() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "models", "delete", "a/b"])
        .map_err(ctx("`harw models delete a/b` sollte parsen"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Model {
            action: Some(ModelsAction::Remove { target, .. })
        }) if target == "a/b"
    ));
    Ok(())
}

#[test]
fn test_legacy_connect_without_pair_parses() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "connect", "--channel", "telegram"])
        .map_err(ctx("`harw connect --channel telegram` sollte parsen"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Connect {
            channel: Channel::Telegram,
            pair: None
        })
    ));
    Ok(())
}

#[test]
fn test_legacy_uia_new_parses() -> TestResult {
    let cli =
        Cli::try_parse_from(["harw", "uia", "new"]).map_err(ctx("`harw uia new` sollte parsen"))?;
    assert!(matches!(
        cli.command,
        Some(Command::Uia {
            action: UiaAction::New
        })
    ));
    Ok(())
}

#[test]
fn test_legacy_run_classify_and_catalog_parse() -> TestResult {
    let run = Cli::try_parse_from(["harw", "run", "hallo", "welt"])
        .map_err(ctx("`harw run hallo welt` sollte parsen"))?;
    assert!(matches!(
        run.command,
        Some(Command::Run { input }) if input == vec!["hallo".to_owned(), "welt".to_owned()]
    ));

    let classify = Cli::try_parse_from(["harw", "classify", "eine", "zeile"])
        .map_err(ctx("`harw classify ...` sollte parsen"))?;
    assert!(matches!(
        classify.command,
        Some(Command::Classify { input }) if input.len() == 2
    ));

    let catalog = Cli::try_parse_from(["harw", "catalog", "--refresh"])
        .map_err(ctx("`harw catalog --refresh` sollte parsen"))?;
    assert!(matches!(
        catalog.command,
        Some(Command::Catalog { refresh: true })
    ));

    let catalog =
        Cli::try_parse_from(["harw", "catalog"]).map_err(ctx("`harw catalog` sollte parsen"))?;
    assert!(matches!(
        catalog.command,
        Some(Command::Catalog { refresh: false })
    ));
    Ok(())
}

// ── Globale und Sitzungs-Flags ──────────────────────────────────────────

#[test]
fn test_approval_flag_accepts_all_three_modes() -> TestResult {
    for (raw, expected) in [
        ("ask", ApprovalMode::AlwaysAsk),
        ("auto", ApprovalMode::Delegated),
        ("full", ApprovalMode::FullAccess),
    ] {
        let cli = Cli::try_parse_from(["harw", "--approval", raw])
            .map_err(ctx("`harw --approval ask|auto|full` sollte parsen"))?;
        assert_eq!(cli.global.approval, Some(expected), "Wert `{raw}`");
    }

    let cli = Cli::try_parse_from(["harw", "chat", "--approval", "ask"])
        .map_err(ctx("`--approval` hinter `chat` sollte parsen"))?;
    assert_eq!(cli.global.approval, Some(ApprovalMode::AlwaysAsk));
    Ok(())
}

#[test]
fn test_approval_flag_rejects_an_unknown_value() -> TestResult {
    let Err(error) = Cli::try_parse_from(["harw", "--approval", "immer"]) else {
        return Err(TestError::Unexpected(
            "ein unbekannter --approval-Wert muss scheitern".into(),
        ));
    };
    assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
    Ok(())
}

#[test]
fn test_profile_cwd_json_and_verbose_are_global() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "session",
        "list",
        "--profile",
        "arbeit",
        "-C",
        "/tmp/projekt",
        "--json",
        "-v",
    ])
    .map_err(ctx("globale Flags hinter `session list` sollten parsen"))?;
    assert_eq!(cli.global.profile.as_deref(), Some("arbeit"));
    assert_eq!(cli.global.cwd, Some(PathBuf::from("/tmp/projekt")));
    assert!(cli.global.json);
    assert!(cli.global.verbose);
    assert_eq!(cli.global.output(), crate::output::OutputFormat::Json);

    let cli = Cli::try_parse_from(["harw", "--cwd", "/tmp/b", "--profile", "p", "doctor"])
        .map_err(ctx("`--cwd`/`--profile` vor dem Befehl sollten parsen"))?;
    assert_eq!(cli.global.cwd, Some(PathBuf::from("/tmp/b")));
    assert_eq!(cli.global.profile.as_deref(), Some("p"));
    assert!(matches!(cli.command, Some(Command::Doctor { .. })));
    Ok(())
}

#[test]
fn test_global_defaults_match_default_impl() -> TestResult {
    let cli = Cli::try_parse_from(["harw"]).map_err(ctx("bare harw parses"))?;
    let defaults = GlobalArgs::default();
    assert_eq!(cli.global.log, defaults.log);
    assert_eq!(cli.global.log, "info");
    assert_eq!(cli.global.home, None);
    assert_eq!(cli.global.profile, None);
    assert_eq!(cli.global.cwd, None);
    assert!(!cli.global.json);
    assert!(!cli.global.verbose);
    assert!(!cli.global.log_sensitive);
    assert_eq!(cli.global.output(), crate::output::OutputFormat::Text);
    assert!(cli.global.session_flags_used().is_empty());
    Ok(())
}

#[test]
fn test_session_flags_used_lists_every_set_flag_in_order() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "--add-dir",
        "/tmp/a",
        "--goal",
        "Ziel",
        // `uia` ist zugleich ein Unterkommando und gewinnt wegen
        // `subcommand_precedence_over_arg`.
        "--agent",
        "explorer",
        "--model",
        "m",
        "--approval",
        "auto",
        "--mode",
        "explore",
    ])
    .map_err(ctx("alle Sitzungs-Flags sollten parsen"))?;
    assert_eq!(
        cli.global.session_flags_used(),
        vec![
            "--mode",
            "--approval",
            "--model",
            "--goal",
            "--agent",
            "--add-dir"
        ]
    );
    Ok(())
}

#[test]
fn test_agent_flag_sets_the_session_agent() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "--agent", "planner"])
        .map_err(ctx("`harw --agent planner` sollte parsen"))?;
    assert_eq!(cli.global.agent.as_deref(), Some("planner"));
    assert_eq!(cli.global.session_flags_used(), vec!["--agent"]);
    assert!(cli.command.is_none());

    for argv in [
        vec!["harw", "chat", "--agent", "uia"],
        vec!["harw", "exec", "--agent", "uia", "hallo"],
        vec!["harw", "analyze", "--agent", "uia"],
    ] {
        let cli = Cli::try_parse_from(argv.clone()).map_err(ctx("--agent hinter Subcommand"))?;
        assert_eq!(cli.global.agent.as_deref(), Some("uia"), "{argv:?}");
    }
    Ok(())
}

#[test]
fn test_agent_flag_does_not_capture_agent_subcommand() -> TestResult {
    // Der Subcommand `harw agent …` darf nicht als `--agent` erscheinen.
    let cli = Cli::try_parse_from(["harw", "agent", "skills"])
        .map_err(ctx("`harw agent skills` sollte parsen"))?;
    assert_eq!(cli.global.agent, None);
    assert!(cli.global.session_flags_used().is_empty());
    Ok(())
}

#[test]
fn test_session_flags_still_parse_on_other_commands() -> TestResult {
    // Das Ablehnen bei Nicht-Sitzungsbefehlen geschieht nach dem Parsen;
    // die Grammatik selbst akzeptiert die globalen Flags überall.
    let cli = Cli::try_parse_from(["harw", "doctor", "--mode", "explore"])
        .map_err(ctx("`harw doctor --mode explore` sollte parsen"))?;
    assert_eq!(cli.global.session_flags_used(), vec!["--mode"]);
    Ok(())
}

// ── analyze --order ─────────────────────────────────────────────────────

#[test]
fn test_analyze_order_top_down_parses() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "analyze", "--order", "top-down"])
        .map_err(ctx("`harw analyze --order top-down` sollte parsen"))?;
    let Some(Command::Analyze(args)) = cli.command else {
        return Err(TestError::Unexpected(format!(
            "erwartete Command::Analyze, bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(args.order, AnalyzeOrder::TopDown);
    assert_eq!(args.effective_order(), AnalyzeOrder::TopDown);

    let invalid = Cli::try_parse_from(["harw", "analyze", "--order", "seitwärts"]);
    assert!(invalid.is_err(), "unbekannte Reihenfolge muss scheitern");
    Ok(())
}

#[test]
fn test_analyze_hidden_order_flags_still_work_alone() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "analyze", "--top-down"])
        .map_err(ctx("`harw analyze --top-down` sollte parsen"))?;
    let Some(Command::Analyze(args)) = cli.command else {
        return Err(TestError::Unexpected(format!(
            "erwartete Command::Analyze, bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(args.effective_order(), AnalyzeOrder::TopDown);

    let cli = Cli::try_parse_from(["harw", "analyze", "--bottom-up"])
        .map_err(ctx("`harw analyze --bottom-up` sollte parsen"))?;
    let Some(Command::Analyze(args)) = cli.command else {
        return Err(TestError::Unexpected(format!(
            "erwartete Command::Analyze, bekam {:?}",
            cli.command
        )));
    };
    assert_eq!(args.effective_order(), AnalyzeOrder::BottomUp);
    Ok(())
}

#[test]
fn test_hidden_order_flags_conflict_with_order() {
    for argv in [
        ["harw", "analyze", "--bottom-up", "--order", "top-down"],
        ["harw", "analyze", "--order", "top-down", "--bottom-up"],
        ["harw", "analyze", "--bottom-up", "--order", "bottom-up"],
        ["harw", "analyze", "--top-down", "--order", "bottom-up"],
        ["harw", "analyze", "--order", "top-down", "--top-down"],
    ] {
        let result = Cli::try_parse_from(argv);
        assert!(
            matches!(&result, Err(error) if error.kind() == clap::error::ErrorKind::ArgumentConflict),
            "{argv:?} muss mit einem Konflikt scheitern, bekam {result:?}"
        );
    }
}

#[test]
fn auth_prune_parses_with_and_without_provider() -> TestResult {
    let all = Cli::try_parse_from(["harw", "auth", "prune"]).map_err(ctx("auth prune"))?;
    assert!(
        matches!(
            all.command,
            Some(Command::Auth {
                action: AuthAction::Prune { provider: None },
                ..
            })
        ),
        "{:?}",
        all.command
    );
    let one = Cli::try_parse_from(["harw", "auth", "prune", "openai"])
        .map_err(ctx("auth prune openai"))?;
    assert!(
        matches!(
            one.command,
            Some(Command::Auth {
                action: AuthAction::Prune { provider: Some(ref name) },
                ..
            }) if name == "openai"
        ),
        "{:?}",
        one.command
    );
    Ok(())
}

// ── #22 Welle 2B: die Compiler-Befehle von `harw agent` ─────────────────

fn agent_action(args: &[&str]) -> TestResult<AgentAction> {
    let mut argv = vec!["harw", "agent"];
    argv.extend_from_slice(args);
    let cli = Cli::try_parse_from(argv).map_err(ctx("harw agent … sollte parsen"))?;
    match cli.command {
        Some(Command::Agent { action }) => Ok(action),
        other => Err(TestError::Unexpected(format!(
            "erwartete Agent, bekam {other:?}"
        ))),
    }
}

#[test]
fn test_agent_compiler_subcommands_parse() -> TestResult {
    assert!(matches!(
        agent_action(&["check", "a", "./b"])?,
        AgentAction::Check { targets } if targets == ["a", "./b"]
    ));
    assert!(
        matches!(agent_action(&["check"])?, AgentAction::Check { targets } if targets.is_empty())
    );
    let AgentAction::Build {
        agent,
        interface,
        native,
        artifact_only,
        runner,
        output,
        target_triple,
        harw_src,
        work_release,
        check_work_product,
        transport_profile,
    } = agent_action(&[
        "build",
        "evidence-critic",
        "--interface",
        "cli,mcp",
        "--native",
        "--runner",
        "/r",
        "-o",
        "out",
        "--target",
        "aarch64-unknown-linux-gnu",
        "--harw-src",
        "/src",
        "--transport-profile",
        "agent-outbound",
    ])?
    else {
        return Err(TestError::Unexpected("build".into()));
    };
    assert_eq!(agent, "evidence-critic");
    assert_eq!(interface, ["cli", "mcp"]);
    assert!(native && !artifact_only);
    assert_eq!(runner, Some(PathBuf::from("/r")));
    assert_eq!(output, Some(PathBuf::from("out")));
    assert_eq!(target_triple.as_deref(), Some("aarch64-unknown-linux-gnu"));
    assert_eq!(harw_src, Some(PathBuf::from("/src")));
    assert_eq!(work_release, None);
    assert!(!check_work_product);
    assert_eq!(
        transport_profile,
        Some(harw_agent_artifact::TransportProfile::AgentOutbound)
    );
    assert!(
        Cli::try_parse_from(["harw", "agent", "build", "x", "--native", "--artifact-only"])
            .is_err(),
        "--native and --artifact-only exclude each other"
    );
    assert!(matches!(
        agent_action(&["build", "x", "--artifact-only"])?,
        AgentAction::Build {
            artifact_only: true,
            ..
        }
    ));
    assert!(matches!(
        agent_action(&["inspect", "./ec"])?,
        AgentAction::Inspect { .. }
    ));
    assert!(matches!(
        agent_action(&[
            "graph",
            "--all",
            "--format",
            "mermaid",
            "--kind",
            "delegation"
        ])?,
        AgentAction::Graph {
            all: true,
            agent: None,
            ..
        }
    ));
    assert!(
        Cli::try_parse_from(["harw", "agent", "graph"]).is_err(),
        "a name or --all"
    );
    assert!(matches!(
        agent_action(&["explain", "HARW-PATCH-003"])?,
        AgentAction::Explain { field: None, .. }
    ));
    assert!(matches!(
        agent_action(&["explain", "ec", "tools.admitted"])?,
        AgentAction::Explain { field: Some(field), .. } if field == "tools.admitted"
    ));
    assert!(matches!(
        agent_action(&["new", "x", "--role", "child-orchestrator", "--extends", "a.agent.b@1", "--dir", "d"])?,
        AgentAction::New { role, extends: Some(_), dir: Some(_), .. } if role == "child-orchestrator"
    ));
    assert!(matches!(
        agent_action(&["fmt", "--check"])?,
        AgentAction::Fmt { check: true, .. }
    ));
    assert!(matches!(
        agent_action(&["diff", "a", "b@1.0.0"])?,
        AgentAction::Diff { .. }
    ));
    assert!(matches!(
        agent_action(&["test"])?,
        AgentAction::Test { agent: None }
    ));
    assert!(matches!(
        agent_action(&["run", "ec", "Prüfe", "die", "Quelle"])?,
        AgentAction::Run { prompt, .. } if prompt.len() == 3
    ));
    assert!(matches!(
        agent_action(&["versions", "ec"])?,
        AgentAction::Versions { .. }
    ));
    assert!(matches!(
        agent_action(&["use", "ec", "1.0.0"])?,
        AgentAction::Use { .. }
    ));
    assert!(matches!(
        agent_action(&[
            "clean",
            "--all",
            "--older-than",
            "7",
            "--keep",
            "2",
            "--dry-run"
        ])?,
        AgentAction::Clean {
            all: true,
            older_than: Some(7),
            keep: Some(2),
            dry_run: true
        }
    ));
    assert!(matches!(agent_action(&["doctor"])?, AgentAction::Doctor));
    assert!(matches!(
        agent_action(&["install-record", "--source-dir", "/src", "--bindir", "/bin"])?,
        AgentAction::InstallRecord { .. }
    ));
    assert!(matches!(
        agent_action(&["auto-build-uia", "--release-lock"])?,
        AgentAction::AutoBuildUia { release_lock: true }
    ));
    let cli = Cli::try_parse_from(["harw", "agent", "check", "x", "--json"])
        .map_err(ctx("--json nach dem Unterbefehl"))?;
    assert!(cli.global.json, "every command supports --json");
    Ok(())
}

#[test]
fn test_agent_work_product_check_and_build_forward_the_exact_release() -> TestResult {
    use harw_agent_compiler::commands::AgentCommand;
    let release = "0123456789abcdef".repeat(4);
    for check in [true, false] {
        let mut args = vec![
            "build", "uia", "--native", "--harw-src", "/trusted",
            "--work-release", release.as_str(),
        ];
        if check {
            args.push("--check-work-product");
        } else {
            args.extend(["-o", "out"]);
        }
        let command = crate::agent_cmd::compiler_command(agent_action(&args)?)
            .map_err(TestError::Unexpected)?;
        let AgentCommand::Build(build) = command else {
            return Err(TestError::Unexpected("build".into()));
        };
        assert!(build.native && !build.artifact_only);
        assert_eq!(build.harw_src, Some(PathBuf::from("/trusted")));
        assert_eq!(build.work_release.as_deref(), Some(release.as_str()));
        assert_eq!(build.check_work_product, check);
        assert_eq!(build.output, (!check).then(|| PathBuf::from("out")));
        assert!(build.runner.is_none());
    }
    Ok(())
}

#[test]
fn test_agent_work_product_requires_explicit_source_native_and_release() {
    let release = "a".repeat(64);
    let pin = release.as_str();
    let invalid: &[&[&str]] = &[
        &["--work-release", pin],
        &["--native", "--work-release", pin],
        &["--harw-src", "/src", "--work-release", pin],
        &["--native", "--harw-src", "/src", "--check-work-product"],
        &["--native", "--work-release", pin, "--check-work-product"],
        &["--harw-src", "/src", "--work-release", pin, "--check-work-product"],
        &["--native", "--harw-src", "/src", "--work-release"],
        &["--native", "--harw-src", "/src", "--work-release", pin, "--runner", "/r"],
        &["--artifact-only", "--harw-src", "/src", "--work-release", pin],
    ];
    for args in invalid {
        let mut argv = vec!["harw", "agent", "build", "uia"];
        argv.extend_from_slice(args);
        assert!(Cli::try_parse_from(argv).is_err(), "accepted {args:?}");
    }
    let conflicts: &[&[&str]] = &[
        &["-o", "out"], &["--output", "out"], &["--runner", "/r"],
        &["--artifact-only"], &["--work-release", pin],
    ];
    for extra in conflicts {
        let mut argv = vec![
            "harw", "agent", "build", "uia", "--native", "--harw-src", "/src",
            "--work-release", pin, "--check-work-product",
        ];
        argv.extend_from_slice(extra);
        assert!(Cli::try_parse_from(argv).is_err(), "accepted {extra:?}");
    }
}

#[test]
fn test_agent_work_product_rejects_malformed_release_in_both_modes() {
    for malformed in [
        String::new(), "a".repeat(63), "b".repeat(65), "g".repeat(64),
        format!("{} ", "a".repeat(63)),
    ] {
        for check in [true, false] {
            let mut argv = vec![
                "harw", "agent", "build", "uia", "--native", "--harw-src", "/src",
                "--work-release", malformed.as_str(),
            ];
            if check {
                argv.push("--check-work-product");
            }
            assert!(Cli::try_parse_from(argv).is_err(), "accepted {malformed:?}");
        }
    }
}

#[test]
fn test_agent_compiler_actions_map_to_commands() -> TestResult {
    use harw_agent_compiler::commands::AgentCommand;
    let command = crate::agent_cmd::compiler_command(agent_action(&[
        "build",
        "ec",
        "--interface",
        "cli",
        "--interface",
        "mcp",
    ])?)
    .map_err(TestError::Unexpected)?;
    let AgentCommand::Build(args) = command else {
        return Err(TestError::Unexpected("build".into()));
    };
    assert_eq!(args.work_release, None);
    assert!(!args.check_work_product);
    assert_eq!(
        args.interfaces,
        Some(vec![
            harw_agent_dsl::ir_v2::Interface::Cli,
            harw_agent_dsl::ir_v2::Interface::Mcp
        ])
    );
    assert!(
        crate::agent_cmd::compiler_command(agent_action(&["build", "ec", "--interface", "grpc"])?)
            .is_err()
    );
    assert!(
        crate::agent_cmd::compiler_command(agent_action(&["graph", "x", "--format", "svg"])?)
            .is_err()
    );
    Ok(())
}

// ── install --print-systemd (Crypto-Masterplan v2 H10) ──────────────────

#[test]
fn test_install_print_systemd_without_unit_parses_to_all() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "install", "--print-systemd"])
        .map_err(ctx("`harw install --print-systemd` sollte parsen"))?;
    let Some(Command::Install { print_systemd }) = cli.command else {
        return Err(TestError::Unexpected("erwartete install".into()));
    };
    assert_eq!(print_systemd, Some(None));
    Ok(())
}

#[test]
fn test_install_print_systemd_with_unit_parses_the_name() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "install", "--print-systemd", "harw-warden.socket"])
        .map_err(ctx("`harw install --print-systemd UNIT` sollte parsen"))?;
    let Some(Command::Install { print_systemd }) = cli.command else {
        return Err(TestError::Unexpected("erwartete install".into()));
    };
    assert_eq!(print_systemd, Some(Some("harw-warden.socket".to_owned())));
    Ok(())
}

#[test]
fn test_install_without_flag_parses_to_none() -> TestResult {
    let cli =
        Cli::try_parse_from(["harw", "install"]).map_err(ctx("`harw install` sollte parsen"))?;
    let Some(Command::Install { print_systemd }) = cli.command else {
        return Err(TestError::Unexpected("erwartete install".into()));
    };
    assert_eq!(print_systemd, None);
    Ok(())
}

#[test]
fn attach_bare_parses_without_target() -> TestResult {
    let cli =
        Cli::try_parse_from(["harw", "attach"]).map_err(ctx("`harw attach` sollte parsen"))?;
    let Some(Command::Attach(args)) = cli.command else {
        return Err(TestError::Unexpected("erwartete attach".into()));
    };
    assert!(args.session.is_none() && args.socket.is_none() && args.host.is_none());
    Ok(())
}

#[test]
fn attach_session_and_socket_parse() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "attach", "abc123", "--socket", "/run/h.sock"])
        .map_err(ctx("attach mit Sitzung und Socket"))?;
    let Some(Command::Attach(args)) = cli.command else {
        return Err(TestError::Unexpected("erwartete attach".into()));
    };
    assert_eq!(args.session.as_deref(), Some("abc123"));
    assert_eq!(args.socket, Some(PathBuf::from("/run/h.sock")));
    Ok(())
}

#[test]
fn attach_host_alias_parses() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "attach", "--host", "cloud1"])
        .map_err(ctx("attach --host"))?;
    let Some(Command::Attach(args)) = cli.command else {
        return Err(TestError::Unexpected("erwartete attach".into()));
    };
    assert_eq!(args.host.as_deref(), Some("cloud1"));
    Ok(())
}

#[test]
fn attach_socket_and_host_conflict_without_panic() {
    let result = Cli::try_parse_from(["harw", "attach", "--socket", "/x", "--host", "h"]);
    assert!(result.is_err());
}

#[test]
fn attach_flags_without_values_are_errors() {
    assert!(Cli::try_parse_from(["harw", "attach", "--socket"]).is_err());
    assert!(Cli::try_parse_from(["harw", "attach", "--host"]).is_err());
    assert!(Cli::try_parse_from(["harw", "attach", "a", "b"]).is_err());
}

#[test]
fn gateway_session_socket_is_off_by_default_and_parses_with_and_without_path() -> TestResult {
    fn socket_of(args: &[&str]) -> Result<Option<Option<PathBuf>>, TestError> {
        let cli = Cli::try_parse_from(args).map_err(ctx("gateway must parse"))?;
        let Some(Command::Gateway { session_socket, .. }) = cli.command else {
            return Err(TestError::Unexpected("expected gateway command".into()));
        };
        Ok(session_socket)
    }

    assert_eq!(socket_of(&["harw", "gateway"])?, None);
    assert_eq!(
        socket_of(&["harw", "gateway", "--session-socket"])?,
        Some(None)
    );
    assert_eq!(
        socket_of(&["harw", "gateway", "--session-socket=/tmp/h/s.sock"])?,
        Some(Some(PathBuf::from("/tmp/h/s.sock")))
    );
    Ok(())
}

#[test]
fn test_cleanup_defaults_to_a_dry_run_over_all_classes() -> TestResult {
    let cli =
        Cli::try_parse_from(["harw", "cleanup"]).map_err(ctx("`harw cleanup` sollte parsen"))?;
    let Some(Command::Cleanup {
        apply,
        classes,
        deadline_secs,
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Cleanup, bekam {:?}",
            cli.command
        )));
    };
    assert!(!apply, "ohne --apply ist es ein Probelauf");
    assert!(classes.is_empty());
    assert_eq!(deadline_secs, None);
    Ok(())
}

#[test]
fn test_cleanup_apply_class_and_deadline_parse() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "cleanup",
        "--apply",
        "--class",
        "tui_log",
        "--class",
        "bug_reports",
        "--deadline-secs",
        "30",
    ])
    .map_err(ctx("`harw cleanup --apply --class ...` sollte parsen"))?;
    let Some(Command::Cleanup {
        apply,
        classes,
        deadline_secs,
    }) = cli.command
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete Cleanup, bekam {:?}",
            cli.command
        )));
    };
    assert!(apply);
    assert_eq!(
        classes,
        vec!["tui_log".to_owned(), "bug_reports".to_owned()]
    );
    assert_eq!(deadline_secs, Some(30));
    assert!(Cli::try_parse_from(["harw", "cleanup", "--deadline-secs", "x"]).is_err());
    Ok(())
}

#[test]
fn device_list_parses_with_global_json() -> TestResult {
    let cli = Cli::try_parse_from(["harw", "device", "list", "--json"])
        .map_err(ctx("`harw device list --json` sollte parsen"))?;
    assert!(cli.global.json);
    let Some(Command::Device {
        action: DeviceAction::List,
    }) = cli.command
    else {
        return Err(TestError::Unexpected("erwartete device list".into()));
    };
    Ok(())
}

#[test]
fn device_set_tier_parses_tier_and_owner_confirmation() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "device",
        "set-tier",
        "dev-1",
        "owner",
        "--yes-owner",
    ])
    .map_err(ctx("set-tier mit --yes-owner"))?;
    let Some(Command::Device {
        action:
            DeviceAction::SetTier {
                device,
                tier,
                yes_owner,
            },
    }) = cli.command
    else {
        return Err(TestError::Unexpected("erwartete device set-tier".into()));
    };
    assert_eq!(device, "dev-1");
    assert_eq!(tier, DeviceTier::Owner);
    assert!(yes_owner);
    let plain = Cli::try_parse_from(["harw", "device", "set-tier", "dev-1", "observer"])
        .map_err(ctx("set-tier ohne Flag"))?;
    let Some(Command::Device {
        action: DeviceAction::SetTier { yes_owner, .. },
    }) = plain.command
    else {
        return Err(TestError::Unexpected("erwartete device set-tier".into()));
    };
    assert!(!yes_owner);
    Ok(())
}

#[test]
fn device_set_tier_rejects_unknown_tiers_and_missing_arguments() {
    for args in [
        &["harw", "device", "set-tier", "dev-1", "root"][..],
        &["harw", "device", "set-tier", "dev-1"][..],
        &["harw", "device", "set-tier"][..],
        &["harw", "device", "revoke"][..],
        &["harw", "device"][..],
    ] {
        assert!(Cli::try_parse_from(args).is_err(), "{args:?}");
    }
}

#[test]
fn device_revoke_and_node_status_parse() -> TestResult {
    let cli =
        Cli::try_parse_from(["harw", "device", "revoke", "dev-1"]).map_err(ctx("device revoke"))?;
    let Some(Command::Device {
        action: DeviceAction::Revoke { device },
    }) = cli.command
    else {
        return Err(TestError::Unexpected("erwartete device revoke".into()));
    };
    assert_eq!(device, "dev-1");
    let status = Cli::try_parse_from(["harw", "node", "status", "--json"])
        .map_err(ctx("node status --json"))?;
    assert!(matches!(
        status.command,
        Some(Command::Node {
            action: NodeAction::Status
        })
    ));
    assert!(Cli::try_parse_from(["harw", "node"]).is_err());
    Ok(())
}

#[test]
fn device_and_node_help_is_german_and_listed_in_the_root_help() -> TestResult {
    let mut root = command();
    let help = root.render_help().to_string();
    assert!(help.contains("device") && help.contains("node"), "{help}");
    for (path, needle) in [
        (&["device"][..], "set-tier"),
        (&["device", "set-tier"][..], "--yes-owner"),
        (&["device", "revoke"][..], "Handshakes"),
        (&["node", "status"][..], "Auth-Hub"),
    ] {
        let mut sub = command();
        for name in path {
            sub = sub
                .find_subcommand(name)
                .cloned()
                .ok_or(TestError::Missing("Subcommand"))?;
        }
        let text = sub.render_long_help().to_string();
        assert!(text.contains(needle), "{path:?}: {text}");
    }
    Ok(())
}

// ── dod (PL-97 D3) ─────────────────────────────────────────────────────

fn dod_action(args: &[&str]) -> TestResult<DodAction> {
    let mut argv = vec!["harw", "dod"];
    argv.extend_from_slice(args);
    let cli = Cli::try_parse_from(argv).map_err(ctx("`harw dod …` sollte parsen"))?;
    match cli.command {
        Some(Command::Dod { action }) => Ok(action),
        other => Err(TestError::Unexpected(format!(
            "erwartete dod, bekam {other:?}"
        ))),
    }
}

#[test]
fn dod_subcommands_parse_into_their_actions() -> TestResult {
    assert_eq!(dod_action(&["status"])?, DodAction::Status);
    assert_eq!(dod_action(&["doctor"])?, DodAction::Doctor);
    assert_eq!(dod_action(&["sensors"])?, DodAction::Sensors);
    assert_eq!(dod_action(&["enable"])?, DodAction::Enable);
    assert_eq!(dod_action(&["disable"])?, DodAction::Disable);
    assert_eq!(dod_action(&["restart"])?, DodAction::Restart);
    assert_eq!(dod_action(&["model"])?, DodAction::Model { action: None });
    assert_eq!(
        dod_action(&["model", "show"])?,
        DodAction::Model {
            action: Some(DodModelAction::Show)
        }
    );
    assert_eq!(
        dod_action(&["model", "set", "local/qwen2.5"])?,
        DodAction::Model {
            action: Some(DodModelAction::Set {
                model: "local/qwen2.5".to_owned()
            })
        }
    );
    assert_eq!(
        dod_action(&["model", "clear"])?,
        DodAction::Model {
            action: Some(DodModelAction::Clear)
        }
    );
    assert_eq!(
        dod_action(&["findings"])?,
        DodAction::Findings(DodFindingsArgs {
            limit: 50,
            severity: None,
            rule: None,
            since: None,
            job: None,
        })
    );
    assert_eq!(
        dod_action(&[
            "findings",
            "-n",
            "5",
            "--severity",
            "high",
            "--rule",
            "structure-drift",
            "--since",
            "24h",
            "--job",
            "job-1",
        ])?,
        DodAction::Findings(DodFindingsArgs {
            limit: 5,
            severity: Some(DodSeverity::High),
            rule: Some("structure-drift".to_owned()),
            since: Some(std::time::Duration::from_secs(86_400)),
            job: Some("job-1".to_owned()),
        })
    );
    assert_eq!(
        dod_action(&["config", "check", "--config", "/tmp/dod.toml"])?,
        DodAction::Config {
            action: DodConfigAction::Check {
                config: Some(PathBuf::from("/tmp/dod.toml")),
            },
        }
    );
    assert_eq!(
        dod_action(&["config", "suggest"])?,
        DodAction::Config {
            action: DodConfigAction::Suggest { drop_in: false },
        }
    );
    assert_eq!(
        dod_action(&["config", "suggest", "--drop-in"])?,
        DodAction::Config {
            action: DodConfigAction::Suggest { drop_in: true },
        }
    );
    for (verb, action) in [
        ("status", DodWardenAction::Status),
        ("enable", DodWardenAction::Enable),
        ("disable", DodWardenAction::Disable),
    ] {
        assert_eq!(
            dod_action(&["warden", verb])?,
            DodAction::Warden { action },
            "{verb}"
        );
    }
    assert_eq!(
        dod_action(&["install", "--print-systemd"])?,
        DodAction::Install {
            print_systemd: Some(None),
        }
    );
    assert_eq!(
        dod_action(&["install", "--print-systemd", "harw-warden.socket"])?,
        DodAction::Install {
            print_systemd: Some(Some("harw-warden.socket".to_owned())),
        }
    );
    Ok(())
}

#[test]
fn dod_rejects_out_of_range_limits_bad_spans_and_unknown_verbs() {
    for args in [
        &["findings", "-n", "0"][..],
        &["findings", "-n", "201"],
        &["findings", "--since", "5x"],
        &["findings", "--severity", "apocalyptic"],
        &["warden"],
        &["config"],
        &["kill"],
    ] {
        let mut argv = vec!["harw", "dod"];
        argv.extend_from_slice(args);
        assert!(Cli::try_parse_from(argv).is_err(), "{args:?}");
    }
}

/// Jeder Knoten unter `harw dod` trägt einen Hilfetext, jedes Argument
/// einen eigenen, und die Hilfe rendert (deutsch, wie der Rest der
/// Grammatik). `--json` ist global und gilt dort überall.
#[test]
fn dod_every_subcommand_and_argument_has_help() -> TestResult {
    fn walk(cmd: &clap::Command, path: &str, seen: &mut Vec<String>) -> TestResult {
        let about = cmd.get_about().map(ToString::to_string).unwrap_or_default();
        assert!(!about.trim().is_empty(), "`{path}` ohne Hilfetext");
        let help = cmd.clone().render_long_help().to_string();
        assert!(!help.trim().is_empty(), "`{path}`: leere Hilfe");
        for arg in cmd.get_arguments() {
            let id = arg.get_id().as_str();
            if matches!(id, "help" | "version") || arg.is_global_set() {
                continue;
            }
            assert!(
                arg.get_help()
                    .is_some_and(|help| !help.to_string().trim().is_empty()),
                "`{path}`: Argument `{id}` ohne Hilfetext"
            );
        }
        seen.push(path.to_owned());
        for sub in cmd.get_subcommands() {
            if sub.get_name() == "help" {
                continue;
            }
            walk(sub, &format!("{path} {}", sub.get_name()), seen)?;
        }
        Ok(())
    }
    let root = command();
    let dod = root
        .find_subcommand("dod")
        .ok_or(TestError::Missing("dod in der Grammatik"))?;
    let mut seen = Vec::new();
    walk(dod, "harw dod", &mut seen)?;
    for expected in [
        "harw dod status",
        "harw dod doctor",
        "harw dod findings",
        "harw dod sensors",
        "harw dod config check",
        "harw dod config suggest",
        "harw dod enable",
        "harw dod disable",
        "harw dod restart",
        "harw dod warden status",
        "harw dod warden enable",
        "harw dod warden disable",
        "harw dod install",
        "harw dod model",
        "harw dod model show",
        "harw dod model set",
        "harw dod model clear",
    ] {
        assert!(
            seen.iter().any(|path| path == expected),
            "{expected} fehlt: {seen:?}"
        );
    }
    let root_help = root.clone().render_help().to_string();
    assert!(root_help.contains("dod"), "{root_help}");
    let json = root
        .get_arguments()
        .find(|arg| arg.get_id().as_str() == "json")
        .ok_or(TestError::Missing("--json"))?;
    assert!(
        json.is_global_set(),
        "--json gilt für jeden dod-Unterbefehl"
    );
    Ok(())
}

#[test]
fn dod_install_and_the_legacy_install_parse_the_same_flag() -> TestResult {
    let legacy = Cli::try_parse_from(["harw", "install", "--print-systemd", "harw-warden.socket"])
        .map_err(ctx("`harw install --print-systemd UNIT` bleibt gültig"))?;
    let Some(Command::Install { print_systemd }) = legacy.command else {
        return Err(TestError::Unexpected("erwartete install".into()));
    };
    assert_eq!(
        DodAction::Install { print_systemd },
        dod_action(&["install", "--print-systemd", "harw-warden.socket"])?
    );
    Ok(())
}

// ── Skills: skill list|show|preview|validate (PL-97 B3) ─────────────────

/// Parst `harw <argv…>` und liefert die `skill`-Aktion.
fn skill_action(argv: &[&str]) -> TestResult<SkillAction> {
    let cli = Cli::try_parse_from(["harw"].iter().chain(argv))
        .map_err(ctx("`harw skill …` sollte parsen"))?;
    match cli.command {
        Some(Command::Skill { action }) => Ok(action),
        other => Err(TestError::Unexpected(format!(
            "erwartete Command::Skill, bekam {other:?}"
        ))),
    }
}

#[test]
fn test_skill_list_show_validate_parse() -> TestResult {
    assert!(matches!(
        skill_action(&["skill", "list"])?,
        SkillAction::List
    ));
    assert!(matches!(
        skill_action(&["skill", "show", "rust-borrow"])?,
        SkillAction::Show { name } if name == "rust-borrow"
    ));
    assert!(matches!(
        skill_action(&["skill", "validate", "harw-tool-sys/skills/sys-tools"])?,
        SkillAction::Validate { dir } if dir.as_path() == std::path::Path::new("harw-tool-sys/skills/sys-tools")
    ));
    // Ohne Name bzw. Verzeichnis und mit unbekanntem Verb: Parse-Fehler.
    assert!(Cli::try_parse_from(["harw", "skill", "show"]).is_err());
    assert!(Cli::try_parse_from(["harw", "skill", "validate"]).is_err());
    assert!(Cli::try_parse_from(["harw", "skill", "import", "x"]).is_err());
    Ok(())
}

#[test]
fn test_skill_preview_parses_task_words_and_repeatable_options() -> TestResult {
    let action = skill_action(&[
        "skill",
        "preview",
        "cargo test fails",
        "with",
        "--tool",
        "sys.ps",
        "--tool",
        "fs.read",
        "--error",
        "E0505",
        "--path",
        "src/lib.rs",
        "--command",
        "cargo test",
        "--budget",
        "1024",
        "E0505",
    ])?;
    let SkillAction::Preview {
        task,
        tools,
        errors,
        paths,
        commands,
        budget,
    } = action
    else {
        return Err(TestError::Unexpected(format!(
            "erwartete preview, bekam {action:?}"
        )));
    };
    assert_eq!(task, vec!["cargo test fails", "with", "E0505"]);
    assert_eq!(tools, vec!["sys.ps", "fs.read"]);
    assert_eq!(errors, vec!["E0505"]);
    assert_eq!(paths, vec!["src/lib.rs"]);
    assert_eq!(commands, vec!["cargo test"]);
    assert_eq!(budget, Some(1024));

    // Ohne Aufgabentext parst `preview` (die Prüfung „mindestens eine
    // Eingabe" macht der Befehl selbst).
    assert!(matches!(
        skill_action(&["skill", "preview", "--tool", "sys.ps"])?,
        SkillAction::Preview { task, .. } if task.is_empty()
    ));
    Ok(())
}

#[test]
fn test_skill_preview_budget_outside_the_config_range_is_a_usage_error() -> TestResult {
    for budget in ["12", "70000", "viel"] {
        let Err(error) = Cli::try_parse_from(["harw", "skill", "preview", "x", "--budget", budget])
        else {
            return Err(TestError::Unexpected(format!(
                "--budget {budget} muss abgelehnt werden"
            )));
        };
        assert_eq!(error.exit_code(), 2, "--budget {budget}: {error}");
    }
    Ok(())
}

/// Jeder `skill`-Unterbefehl und jedes seiner Argumente trägt einen
/// Hilfetext; `--json` wird vor und hinter dem Befehl angenommen und nicht
/// als „ohne JSON-Form" abgelehnt.
#[test]
fn test_skill_tree_has_help_text_and_accepts_json() -> TestResult {
    let root = command();
    let skill = root
        .find_subcommand("skill")
        .ok_or(TestError::Missing("`skill` fehlt in der Grammatik"))?;
    assert!(!skill.is_hide_set(), "`skill` muss sichtbar sein");
    assert!(
        skill
            .get_about()
            .is_some_and(|about| !about.to_string().trim().is_empty())
    );
    for name in ["list", "show", "preview", "validate"] {
        let sub = skill
            .find_subcommand(name)
            .ok_or(TestError::Missing("skill-Unterbefehl"))?;
        assert!(
            sub.get_about()
                .is_some_and(|about| !about.to_string().trim().is_empty()),
            "`skill {name}` braucht einen Hilfetext"
        );
        for arg in sub.get_arguments() {
            assert!(
                arg.get_help()
                    .is_some_and(|help| !help.to_string().trim().is_empty()),
                "`skill {name}`: Argument `{}` braucht einen Hilfetext",
                arg.get_id()
            );
        }
    }
    let help = skill.clone().render_help().to_string();
    for name in ["list", "show", "preview", "validate"] {
        assert!(help.contains(name), "{help}");
    }

    for argv in [
        &["harw", "skill", "list", "--json"][..],
        &["harw", "--json", "skill", "show", "x"],
        &[
            "harw",
            "skill",
            "preview",
            "cargo test",
            "--json",
            "--tool",
            "sys.ps",
        ],
        &["harw", "skill", "validate", "dir", "--json"],
    ] {
        let cli = Cli::try_parse_from(argv).map_err(ctx("`harw skill … --json` parsen"))?;
        assert!(cli.global.json, "{argv:?}");
        crate::reject_unsupported_json(cli.command.as_ref(), &cli.global)
            .map_err(ctx("`harw skill …` nimmt --json an"))?;
    }
    Ok(())
}

// ── PL-97 B5: Regeln für den ganzen Befehlsbaum ────────────────────────────

/// Befehle, die `--json` an der Dispatch-Schranke
/// (`crate::reject_unsupported_json`) ablehnen und nur Text ausgeben.
///
/// Jeder Eintrag deckt den Pfad selbst und alle Unterbefehle darunter ab,
/// außer dem Wurzelbefehl und dem JSON-fähigen Zweig `harw gateway control`.
/// Neue Befehle sollen `--json` über den bestehenden `Printer` liefern;
/// wer bewusst reinen Text ausgibt, trägt sich hier mit Grund ein.
const TEXT_ONLY_COMMANDS: &[(&str, &str)] = &[
    // Interaktive Oberflächen und Dialoge: es gibt kein Ergebnis-Objekt.
    ("harw", "ohne Subcommand startet der interaktive Chat"),
    ("harw chat", "interaktiver Chat"),
    ("harw exec", "Modell-Ausgabe wird als Text gestreamt"),
    ("harw analyze", "Agentenlauf mit gestreamter Ausgabe"),
    ("harw session resume", "setzt den interaktiven Chat fort"),
    (
        "harw attach",
        "interaktive Verbindung zu einer Host-Sitzung",
    ),
    ("harw onboard", "interaktiver Einrichtungsassistent"),
    (
        "harw config",
        "Menü und Konfigurationsdialoge; älterer Befehl ohne JSON-Form",
    ),
    // Ältere Verwaltungsbefehle ohne JSON-Form (vor PL-97, nicht Teil von B5).
    ("harw model scan", "älterer Befehl ohne JSON-Form"),
    ("harw model internal", "älterer Befehl ohne JSON-Form"),
    ("harw model roles", "älterer Befehl ohne JSON-Form"),
    ("harw model image", "älterer Befehl ohne JSON-Form"),
    ("harw model default", "älterer Befehl ohne JSON-Form"),
    ("harw model catalog", "älterer Befehl ohne JSON-Form"),
    ("harw auth", "älterer Befehl; liest Geheimnisse interaktiv"),
    (
        "harw admin",
        "Admin- und Enrollment-Verwaltung mit Textausgabe",
    ),
    ("harw project", "älterer Befehl ohne JSON-Form"),
    ("harw pr-review", "Agentenlauf mit gestreamter Ausgabe"),
    ("harw mcp", "älterer Befehl ohne JSON-Form"),
    ("harw channel", "interaktive Kopplung eines Kanals"),
    ("harw init", "älterer Befehl ohne JSON-Form"),
    ("harw doctor", "älterer Befehl ohne JSON-Form"),
    ("harw update", "Installationsvorgang mit Rückfrage"),
    ("harw tailscale", "älterer Befehl ohne JSON-Form"),
    ("harw uninstall", "Deinstallation mit Rückfrage"),
    ("harw completions", "gibt ein Shell-Skript aus"),
    ("harw bug-report", "älterer Befehl ohne JSON-Form"),
    ("harw sandbox", "älterer Befehl ohne JSON-Form"),
    ("harw debug", "Entwickler-Diagnose ohne JSON-Form"),
    (
        "harw kill",
        "reicht alle Argumente an das Kill-Werkzeug weiter",
    ),
    // Dienste laufen im Vordergrund oder steuern Dienst-Einheiten.
    ("harw gateway", "Dienst im Vordergrund bzw. Dienst-Einheit"),
    ("harw serve", "Dienst im Vordergrund"),
    (
        "harw __local-work-driver",
        "interner Prozess für einen bereits angenommenen Auftrag",
    ),
    #[cfg(all(target_os = "linux", feature = "onion"))]
    (
        "harw __local-intent-cycle",
        "interner Prozess für einen angenommenen Intent Cycle",
    ),
    ("harw web", "Dienst im Vordergrund"),
    #[cfg(all(unix, feature = "onion-terminal-client"))]
    (
        "harw terminal",
        "Terminalansicht und Statusausgabe als Text",
    ),
    #[cfg(all(unix, feature = "onion-operator-command-client"))]
    ("harw command", "Profile und Quittungen als Text"),
    (
        "harw service",
        "steuert systemd/launchd, älterer Befehl ohne JSON-Form",
    ),
    // Versteckte ältere Schreibweisen (siehe `PERMANENT_ALIASES`) bleiben
    // bei der Ausgabeform ihres Ursprungs.
    (
        "harw connect",
        "ältere Schreibweise von `harw channel connect`",
    ),
    (
        "harw lens",
        "ältere Schreibweise von `harw knowledge index`",
    ),
    (
        "harw uia new",
        "ältere Schreibweise von `harw agent uia-new`",
    ),
    (
        "harw catalog",
        "ältere Schreibweise von `harw model catalog`",
    ),
    ("harw run", "ältere Schreibweise von `harw debug echo`"),
    (
        "harw classify",
        "ältere Schreibweise von `harw debug classify`",
    ),
    (
        "harw install",
        "ältere Schreibweise von `harw dod install --print-systemd`; \
         die JSON-Form hat nur der neue Name",
    ),
];

/// Der Quellscanner liest auch cfg-inaktive Aufrufe von require_text.
/// Der Befehlsbaum enthält diese Pfade nur im Linux-Build mit Onion.
const ONION_TEXT_ONLY_COMMANDS: &[(&str, &str)] = &[
    (
        "harw session allow-plan-status",
        "zeitlich begrenzte Freigabe im Vordergrund",
    ),
    (
        "harw uia work",
        "interaktive Arbeitssitzung mit lokalen Freigaben",
    ),
    (
        "harw diagnose",
        "interaktive Einladungen, Freigaben, Erfassungen und Terminalansicht",
    ),
];

/// Befehle, die die Dispatch-Schranke passieren, `--json` aber erst im
/// Befehl selbst per `Printer::require_text` ablehnen und nur Text ausgeben.
///
/// Gleiche Abdeckungsregel wie `TEXT_ONLY_COMMANDS`. Der Test verlangt, dass
/// jeder Eintrag die Schranke passiert (sonst gehört er in
/// `TEXT_ONLY_COMMANDS`), nicht veraltet ist und dass jedes
/// Literal `"harw …"` als Argument von `require_text` in `harw-cli/src` von einer der beiden
/// Listen abgedeckt wird.
const RUNTIME_TEXT_ONLY_COMMANDS: &[(&str, &str)] = &[
    (
        "harw provider",
        "zur Laufzeit abgelehnt von `Printer::require_text` (provider_cmd.rs)",
    ),
    (
        "harw knowledge index",
        "zur Laufzeit abgelehnt von `Printer::require_text` (knowledge_cmd.rs)",
    ),
    (
        "harw agent uia-new",
        "zur Laufzeit abgelehnt von `Printer::require_text` (agent_cmd.rs)",
    ),
];

/// Versteckte Befehle: dauerhafte ältere Schreibweisen (mit neuem Namen)
/// und interne Einstiege, die nur Skripte wie `make install` aufrufen.
const HIDDEN_COMMANDS: &[(&str, &str)] = &[
    (
        "harw __local-work-driver",
        "intern: abgekoppelter WorkDriver",
    ),
    #[cfg(all(target_os = "linux", feature = "onion"))]
    (
        "harw __local-intent-cycle",
        "intern: abgekoppelter Intent Cycle",
    ),
    ("harw connect", "harw channel connect"),
    ("harw lens", "harw knowledge index"),
    ("harw uia new", "harw agent uia-new"),
    ("harw catalog", "harw model catalog"),
    ("harw run", "harw debug echo"),
    ("harw classify", "harw debug classify"),
    ("harw install", "harw dod install --print-systemd"),
    ("harw agent install-record", "intern: `make install`"),
    (
        "harw agent auto-build-uia",
        "intern: Start und `make install`",
    ),
    ("harw sandbox leases", "intern: Prozess-lokale Diagnose"),
    ("harw sandbox revoke", "intern: Prozess-lokale Diagnose"),
];

/// Dauerhafte Alias-Namen von Befehlen (sichtbar oder versteckt).
const PERMANENT_ALIASES: &[(&str, &str)] = &[
    ("harw session", "sessions"),
    ("harw config", "settings"),
    ("harw model", "models"),
    ("harw model remove", "delete"),
    ("harw completions", "completion"),
];

/// Ein Knoten des Befehlsbaums mit seinem Pfad ab `harw`.
struct CommandNode {
    path: Vec<String>,
    /// Pfad mit den Pflichtargumenten jeder übergeordneten Ebene in Aufrufreihenfolge.
    probe_prefix: Vec<String>,
    command: clap::Command,
    /// Der Knoten selbst oder ein Vorfahr ist versteckt.
    hidden: bool,
}

/// Sammelt alle Befehle unterhalb von `harw` (ohne den Wurzelbefehl).
fn collect_command_nodes(
    command: &clap::Command,
    path: &[String],
    prefix: &[String],
    hidden: bool,
    out: &mut Vec<CommandNode>,
) {
    for sub in command.get_subcommands() {
        let mut sub_path = path.to_vec();
        sub_path.push(sub.get_name().to_owned());
        let sub_hidden = hidden || sub.is_hide_set();
        let mut probe_prefix = prefix.to_vec();
        probe_prefix.push(sub.get_name().to_owned());
        let mut for_children = probe_prefix.clone();
        append_probe_arguments(&mut for_children, sub, &sub_path, false);
        collect_command_nodes(sub, &sub_path, &for_children, sub_hidden, out);
        out.push(CommandNode {
            path: sub_path,
            probe_prefix,
            command: sub.clone(),
            hidden: sub_hidden,
        });
    }
}

/// Alle Befehle von `harw` samt Wurzel (Pfad leer).
fn command_nodes() -> Vec<CommandNode> {
    let root = command();
    let mut nodes = Vec::new();
    collect_command_nodes(&root, &[], &[], false, &mut nodes);
    nodes.push(CommandNode {
        path: Vec::new(),
        probe_prefix: Vec::new(),
        command: root,
        hidden: false,
    });
    nodes
}

/// `harw …` als lesbarer Pfad.
fn path_label(path: &[String]) -> String {
    std::iter::once("harw")
        .chain(path.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Ein Beispielwert für ein Pflichtargument: eine gültige Referenz, der erste
/// mögliche Wert eines `ValueEnum` oder `1` für Text, Pfade und Zahlen.
fn sample_value(arg: &clap::Arg, path: &[String]) -> String {
    if path
        .get(..3)
        .is_some_and(|p| p == ["uia", "persona", "learning"])
    {
        match arg.get_id().as_str() {
            "field" => return "communication-style".into(),
            "scope" => return "converse".into(),
            "value" => return "concise".into(),
            "event" => return "ab".repeat(32),
            _ => {}
        }
    }
    if path
        .get(..4)
        .is_some_and(|p| p == ["uia", "notebook", "diagnose", "requester"])
    {
        match arg.get_id().as_str() {
            "sources" => return "studio=1".into(),
            "seconds" => return "5".into(),
            _ => {}
        }
    }
    if path == ["uia", "chat", "outreach", "watch"] && arg.get_id() == "enabled" {
        return "true".into();
    }
    if path == ["uia", "memory", "spaces", "availability"] && arg.get_id() == "online" {
        return "true".into();
    }
    #[cfg(all(unix, feature = "onion-terminal-client"))]
    if arg.get_id() == "terminal" {
        return "11111111111111111111111111111111:1".to_owned();
    }
    #[cfg(all(unix, feature = "onion-operator-command-client"))]
    if path.first().is_some_and(|group| group == "command") && arg.get_id() == "receipt" {
        let receipt = harw_protocol::operator_command::Receipt {
            request_id: "11111111111111111111111111111111".to_owned(),
            digest: [3; 32],
        };
        return format!(
            "command1:node-a:{}:device-a:{}:{}",
            "01".repeat(32),
            "02".repeat(32),
            receipt.token(),
        );
    }
    arg.get_possible_values()
        .first()
        .map_or_else(|| "1".to_owned(), |value| value.get_name().to_owned())
}

/// Pflichtargumente gehören direkt hinter das jeweilige Unterkommando. Ein
/// optionales Positionsargument darf das nächste Unterkommando nicht verschlucken.
fn append_probe_arguments(
    argv: &mut Vec<String>,
    command: &clap::Command,
    path: &[String],
    leaf: bool,
) {
    // Diese Auswahl muss vor dem jeweiligen Unterbefehl stehen.
    if path == ["admin", "child-info-journal"] {
        argv.extend(["--sender-config", "sender.toml"].map(str::to_owned));
    }
    for arg in command.get_arguments() {
        if !(arg.is_required_set() || leaf && arg.is_positional()) {
            continue;
        }
        if let Some(long) = arg.get_long() {
            argv.push(format!("--{long}"));
        } else if arg.is_last_set() {
            argv.push("--".to_owned());
        }
        if arg.get_action().takes_values() {
            argv.push(sample_value(arg, path));
        }
    }
}

/// Baut eine parsebare Kommandozeile mit Pflichtoptionen aller Ebenen.
/// Bedingt erforderliche Alternativen werden von clap nicht als Pflicht markiert.
fn probe_argv(node: &CommandNode) -> Vec<String> {
    let mut argv = vec!["harw".to_owned(), "--json".to_owned()];
    argv.extend_from_slice(&node.probe_prefix);
    if node.path == ["session", "allow-plan-status"] {
        argv.extend(["--goal", "goal-1"].map(str::to_owned));
    } else if node.path == ["node", "rollover-recipient"] {
        argv.push("--refresh-roster".to_owned());
    } else if node.path == ["uia", "avatar"] {
        argv.push("--clear".to_owned());
    } else if node.path == ["uia", "notebook", "research"] {
        argv.extend(["--source", "turn.json"].map(str::to_owned));
    } else if node.path == ["uia", "configure-personal-model"] {
        argv.push("--from-profile".to_owned());
    } else if node.path == ["uia", "grant-personal"] {
        argv.extend(["--expires-at", "2027-01-01T10:00:00Z"].map(str::to_owned));
    } else if node.path == ["uia", "memory", "spaces", "mount"] {
        argv.push("--profile-source".to_owned());
    } else if node.path == ["uia", "memory", "spaces", "clients", "share"] {
        argv.extend(["--spaces", "private"].map(str::to_owned));
    }
    append_probe_arguments(&mut argv, &node.command, &node.path, true);
    argv
}

/// Ob ein Knoten selbst aufrufbar ist: ein Blatt oder ein Befehl mit
/// optionalem Unterbefehl.
fn is_invocable(command: &clap::Command) -> bool {
    !command.has_subcommands() || !command.is_subcommand_required_set()
}

/// Der Eintrag aus `entries`, der `label` selbst oder als Vorfahr abdeckt;
/// der Wurzeleintrag `harw` gilt nur für sich selbst.
fn covering_entry(entries: &[(&'static str, &'static str)], label: &str) -> Option<&'static str> {
    entries
        .iter()
        .map(|(path, _)| *path)
        .filter(|path| {
            label == *path || (*path != "harw" && label.starts_with(&format!("{path} ")))
        })
        .max_by_key(|path| path.len())
}

/// Der Eintrag aus `TEXT_ONLY_COMMANDS`, der `label` abdeckt.
fn text_only_entry(label: &str) -> Option<&'static str> {
    match covering_entry(TEXT_ONLY_COMMANDS, label)
        .or_else(|| covering_entry(ONION_TEXT_ONLY_COMMANDS, label))
    {
        Some("harw diagnose")
            if matches!(
                label,
                "harw diagnose list"
                    | "harw diagnose status"
                    | "harw diagnose logs"
                    | "harw diagnose capture-status"
                    | "harw diagnose stop"
                    | "harw diagnose session"
            ) =>
        {
            None
        }
        Some("harw gateway")
            if label == "harw gateway control" || label.starts_with("harw gateway control ") =>
        {
            None
        }
        entry => entry,
    }
}

/// Der Eintrag aus `RUNTIME_TEXT_ONLY_COMMANDS`, der `label` abdeckt.
fn runtime_text_only_entry(label: &str) -> Option<&'static str> {
    covering_entry(RUNTIME_TEXT_ONLY_COMMANDS, label)
}

/// Sammelt alle `.rs`-Dateien unterhalb von `dir` (rekursiv).
fn collect_rust_sources(
    dir: &std::path::Path,
    out: &mut Vec<std::path::PathBuf>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_rust_sources(&path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

/// Alle String-Literale `"harw …"`, die direkt an `require_text(` übergeben
/// werden, mit der Datei, in der sie stehen.
fn require_text_literals(source: &str) -> Vec<String> {
    const NEEDLE: &str = "require_text(\"";
    let mut literals = Vec::new();
    let mut rest = source;
    while let Some(start) = rest.find(NEEDLE) {
        rest = &rest[start + NEEDLE.len()..];
        if let Some(end) = rest.find('"') {
            let literal = &rest[..end];
            if literal == "harw" || literal.starts_with("harw ") {
                literals.push(literal.to_owned());
            }
            rest = &rest[end..];
        }
    }
    literals
}

/// PL-97 B5: jeder sichtbare Befehl und Unterbefehl hat einen Hilfetext.
#[test]
fn every_visible_command_has_help_text() {
    let missing: Vec<String> = command_nodes()
        .into_iter()
        .filter(|node| !node.hidden)
        .filter(|node| {
            let about = node
                .command
                .get_about()
                .or_else(|| node.command.get_long_about());
            !about.is_some_and(|text| !text.to_string().trim().is_empty())
        })
        .map(|node| path_label(&node.path))
        .collect();
    assert!(missing.is_empty(), "Befehle ohne Hilfetext: {missing:?}");
}

/// PL-97 B5: jeder aufrufbare Befehl liefert `--json` über den `Printer`
/// oder steht in `TEXT_ONLY_COMMANDS` — und kein Eintrag dort ist veraltet.
#[test]
fn every_command_supports_json_or_is_listed_as_text_only() -> TestResult {
    let mut wrongly_rejected = Vec::new();
    let mut wrongly_listed = Vec::new();
    let mut wrongly_runtime = Vec::new();
    let mut used = std::collections::BTreeSet::new();
    let mut used_runtime = std::collections::BTreeSet::new();
    for node in command_nodes()
        .into_iter()
        .filter(|node| is_invocable(&node.command))
    {
        let label = path_label(&node.path);
        let argv = probe_argv(&node);
        let cli = Cli::try_parse_from(&argv)
            .map_err(|error| TestError::Unexpected(format!("{argv:?} parst nicht: {error}")))?;
        assert!(cli.global.json, "{argv:?}: --json fehlt");
        let accepts_json =
            crate::reject_unsupported_json(cli.command.as_ref(), &cli.global).is_ok();
        let runtime = runtime_text_only_entry(&label);
        match (accepts_json, text_only_entry(&label), runtime) {
            (true, None, None) => {}
            (true, None, Some(entry)) => {
                used_runtime.insert(entry);
            }
            (true, Some(entry), _) => wrongly_listed.push(format!("{label} (Eintrag {entry})")),
            (false, None, None) => wrongly_rejected.push(label),
            (false, Some(entry), None) => {
                used.insert(entry);
            }
            (false, _, Some(entry)) => {
                wrongly_runtime.push(format!("{label} (Eintrag {entry})"));
            }
        }
    }
    assert!(
        wrongly_rejected.is_empty(),
        "lehnen --json ab, fehlen aber in TEXT_ONLY_COMMANDS: {wrongly_rejected:?}"
    );
    assert!(
        wrongly_listed.is_empty(),
        "nehmen --json an, stehen aber in TEXT_ONLY_COMMANDS: {wrongly_listed:?}"
    );
    assert!(
        wrongly_runtime.is_empty(),
        "lehnen --json schon an der Schranke ab, stehen aber in \
         RUNTIME_TEXT_ONLY_COMMANDS: {wrongly_runtime:?}"
    );
    let stale: Vec<&str> = TEXT_ONLY_COMMANDS
        .iter()
        .chain(
            ONION_TEXT_ONLY_COMMANDS
                .iter()
                .filter(|_| cfg!(all(target_os = "linux", feature = "onion"))),
        )
        .map(|(path, _)| *path)
        .filter(|path| !used.contains(path))
        .collect();
    assert!(stale.is_empty(), "veraltete TEXT_ONLY_COMMANDS: {stale:?}");
    let stale_runtime: Vec<&str> = RUNTIME_TEXT_ONLY_COMMANDS
        .iter()
        .map(|(path, _)| *path)
        .filter(|path| !used_runtime.contains(path))
        .collect();
    assert!(
        stale_runtime.is_empty(),
        "veraltete RUNTIME_TEXT_ONLY_COMMANDS: {stale_runtime:?}"
    );
    Ok(())
}

/// PL-97 B5: jeder Befehlspfad, den der Quelltext von `harw-cli` per
/// `require_text` mit einem Literal `"harw …"` zur Laufzeit auf Text festlegt, steht in
/// `RUNTIME_TEXT_ONLY_COMMANDS` oder `TEXT_ONLY_COMMANDS`.
#[test]
fn every_runtime_require_text_path_is_listed() -> TestResult {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rust_sources(&src, &mut files)
        .map_err(|error| TestError::Unexpected(format!("{}: {error}", src.display())))?;
    let mut found = 0_usize;
    let mut unlisted = Vec::new();
    for file in &files {
        let source = std::fs::read_to_string(file)
            .map_err(|error| TestError::Unexpected(format!("{}: {error}", file.display())))?;
        for literal in require_text_literals(&source) {
            found += 1;
            if runtime_text_only_entry(&literal).is_none() && text_only_entry(&literal).is_none() {
                unlisted.push(format!("{literal} ({})", file.display()));
            }
        }
    }
    // Schutz gegen einen Scanner, der still nichts mehr findet.
    assert!(
        found > 0,
        "keine require_text-Literale in {}",
        src.display()
    );
    assert!(
        unlisted.is_empty(),
        "require_text ohne Eintrag in RUNTIME_TEXT_ONLY_COMMANDS/TEXT_ONLY_COMMANDS: {unlisted:?}"
    );
    Ok(())
}

/// PL-97 B5: versteckte Befehle und Alias-Namen sind genau die explizit
/// gelisteten; die neuen Namen der älteren Schreibweisen existieren.
#[test]
fn hidden_commands_and_aliases_are_listed_explicitly() -> TestResult {
    let nodes = command_nodes();
    let hidden: std::collections::BTreeSet<String> = nodes
        .iter()
        .filter(|node| node.command.is_hide_set())
        .map(|node| path_label(&node.path))
        .collect();
    let listed: std::collections::BTreeSet<String> = HIDDEN_COMMANDS
        .iter()
        .map(|(path, _)| (*path).to_owned())
        .collect();
    assert_eq!(
        hidden, listed,
        "versteckte Befehle weichen von HIDDEN_COMMANDS ab"
    );

    let aliases: std::collections::BTreeSet<(String, String)> = nodes
        .iter()
        .flat_map(|node| {
            let label = path_label(&node.path);
            node.command
                .get_all_aliases()
                .map(move |alias| (label.clone(), alias.to_owned()))
                .collect::<Vec<_>>()
        })
        .collect();
    let listed_aliases: std::collections::BTreeSet<(String, String)> = PERMANENT_ALIASES
        .iter()
        .map(|(path, alias)| ((*path).to_owned(), (*alias).to_owned()))
        .collect();
    assert_eq!(
        aliases, listed_aliases,
        "Alias-Namen weichen von PERMANENT_ALIASES ab"
    );

    // Jede ältere Schreibweise zeigt auf einen existierenden Befehl, und der
    // neue Name parst mit denselben Pflichtargumenten.
    for (_, target) in HIDDEN_COMMANDS
        .iter()
        .filter(|(_, target)| target.starts_with("harw "))
    {
        let argv: Vec<&str> = target.split(' ').collect();
        Cli::try_parse_from(argv.iter().chain(["--help"].iter()))
            .err()
            .filter(|error| error.kind() == clap::error::ErrorKind::DisplayHelp)
            .ok_or_else(|| TestError::Unexpected(format!("`{target}` ist kein Befehl")))?;
    }
    Ok(())
}

#[test]
fn gateway_control_requires_one_unambiguous_target_and_named_session_action() -> TestResult {
    let cli = Cli::try_parse_from([
        "harw",
        "gateway",
        "control",
        "--host",
        "own-cloud",
        "sessions",
        "--internal",
    ])
    .map_err(ctx("parse owned host internal page"))?;
    let Some(Command::Gateway {
        action: Some(GatewayAction::Control(control)),
        ..
    }) = cli.command
    else {
        return Err(TestError::Unexpected(
            "not a gateway control command".into(),
        ));
    };
    assert_eq!(control.host.as_deref(), Some("own-cloud"));
    assert!(matches!(
        control.action,
        GatewayControlAction::Sessions { internal: true, .. }
    ));
    assert!(
        Cli::try_parse_from([
            "harw",
            "gateway",
            "control",
            "--host",
            "own-cloud",
            "--socket",
            "/run/harw.sock",
            "inspect",
        ])
        .is_err()
    );
    assert!(
        Cli::try_parse_from([
            "harw",
            "gateway",
            "control",
            "sessions",
            "--internal",
            "--project",
            "mine",
        ])
        .is_err()
    );
    assert!(Cli::try_parse_from(["harw", "gateway", "control", "create-empty",]).is_err());
    Ok(())
}

#[test]
fn jobs_verify_artifact_requires_an_explicit_project_task_and_revision() -> TestResult {
    let args = ["harw", "jobs", "verify-artifact", "--project", ".", "--plan-id", "p-a",
        "--task-id", "proof", "--revision", "3"];
    let cli = Cli::try_parse_from(args).map_err(ctx("artifact verification"))?;
    assert!(matches!(cli.command, Some(Command::Jobs {
        action: JobsAction::VerifyArtifact { revision: 3, plan_id, task_id, .. }
    }) if plan_id == "p-a" && task_id == "proof"));
    for key in [3, 5, 7, 9] {
        let mut missing = args.to_vec();
        missing.drain(key..key + 2);
        assert!(Cli::try_parse_from(missing).is_err());
    }
    for bad in ["0", "-1", "current"] {
        let mut invalid = args;
        invalid[10] = bad;
        assert!(Cli::try_parse_from(invalid).is_err());
    }
    let mut impersonate = args.to_vec();
    impersonate.extend(["--tenant", "tui"]);
    assert!(Cli::try_parse_from(impersonate).is_err());
    Ok(())
}

#[test]
fn check_relations_requires_independent_pins_and_has_no_build_mode() -> TestResult {
    let release = "12".repeat(32);
    let layout = "ab".repeat(32);
    let args = ["check-relations", "fixture", "--release", &release,
        "--layout", &layout, "--target", "x86_64-unknown-linux-gnu"];
    let parsed = agent_action(&args)?;
    assert!(matches!(parsed, AgentAction::CheckRelations {
        release: ref r, layout: ref l, ..
    } if r == &release && l == &layout));
    for skip in [2, 4, 6] {
        let mut incomplete = args.to_vec();
        incomplete.drain(skip..skip + 2);
        assert!(agent_action(&incomplete).is_err());
    }
    let mut invalid = args;
    invalid[5] = "unknown";
    assert!(agent_action(&invalid).is_err());
    let mut build = args.to_vec();
    build.push("--native");
    assert!(agent_action(&build).is_err());
    Ok(())
}
