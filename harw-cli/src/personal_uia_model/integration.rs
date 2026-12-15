//! Real Owner command, isolated gateway profile and synthetic AuthHub public key.

use clap::Parser as _;

use super::*;
use crate::personal_uia_model::{configure, resolve_profile_model};

fn invoke_model(home: &Path, args: &[&str]) -> Result<(String, Value), String> {
    let argv = [
        "harw",
        "--home",
        home.to_str().ok_or("invalid fixture home")?,
        "--json",
        "uia",
        "configure-personal-model",
        "--device",
        ORIGIN,
        "--instance",
        INSTANCE,
    ];
    let cli = Cli::try_parse_from(argv.into_iter().chain(args.iter().copied()))
        .map_err(|error| error.to_string())?;
    let Some(Command::Uia {
        action:
            UiaAction::ConfigurePersonalModel {
                device,
                instance,
                selection,
                confirm,
            },
    }) = cli.command
    else {
        return Err("wrong profile model command".into());
    };
    configure(
        &cli.global,
        &device,
        instance.as_deref(),
        &selection,
        confirm.as_deref(),
    )
}

#[test]
fn profile_route_requires_complete_current_ids_and_never_falls_back_from_a_bad_pin() -> TestResult {
    let root = tempfile::tempdir()?;
    configure_routes(root.path())?;
    let mut config = harw_config::discover_config(&[root.path().to_path_buf()])?;
    let defaults = resolve_profile_model(&config)?;
    assert_eq!(defaults.route.provider.as_str(), DEFAULT_PROVIDER);
    assert_eq!(defaults.route.model.as_str(), DEFAULT_MODEL);
    config.harness.uia_provider = Some(PERSONAL_PROVIDER.into());
    assert!(resolve_profile_model(&config).is_err());
    config.harness.uia_model = Some(PERSONAL_MODEL.into());
    let pinned = resolve_profile_model(&config)?;
    assert_eq!(pinned.route.provider.as_str(), PERSONAL_PROVIDER);
    assert_eq!(pinned.route.model.as_str(), PERSONAL_MODEL);
    config.harness.uia_provider = None;
    assert!(resolve_profile_model(&config).is_err());
    config.harness.uia_provider = Some(PERSONAL_PROVIDER.into());
    for model in ["", " unknown", "unknown", DEFAULT_MODEL] {
        config.harness.uia_model = Some(model.into());
        assert!(resolve_profile_model(&config).is_err());
    }
    config.harness.uia_model = Some(PERSONAL_MODEL.into());
    let provider = config
        .providers
        .get_mut(PERSONAL_PROVIDER)
        .ok_or("provider")?;
    provider.enabled = false;
    assert!(resolve_profile_model(&config).is_err());
    config.harness.uia_provider = None;
    config.harness.uia_model = None;
    assert!(resolve_profile_model(&config)? == defaults);
    config.harness.default_model = Some(PERSONAL_MODEL.into());
    assert!(resolve_profile_model(&config).is_err());
    config.harness.default_model = Some(DEFAULT_MODEL.into());
    config.harness.default_provider = None;
    assert!(resolve_profile_model(&config).is_err());
    config.harness.default_provider = Some(DEFAULT_PROVIDER.into());
    config.harness.default_model = None;
    assert!(resolve_profile_model(&config).is_err());
    config.harness.default_model = Some(DEFAULT_MODEL.into());
    let provider = config
        .providers
        .get_mut(DEFAULT_PROVIDER)
        .ok_or("default provider")?;
    provider.base_url = "http://example.invalid/v1".to_owned();
    assert!(resolve_profile_model(&config).is_err());
    Ok(())
}

#[test]
fn profile_model_confirmation_binds_the_reviewed_snapshot_and_never_follows_later_edits()
-> TestResult {
    let root = tempfile::tempdir()?;
    let fixture = owner_fixture(root.path())?;
    let home = &fixture.home;
    let state = fixture.remote.join(STORE);
    let catalog = PersonalUiaCatalog::open(&state.join("catalog"))?;
    let current = || catalog.read(&fixture.record.instance);
    let config_file = fixture.profile.join("config.toml");
    let defaults = fs::read_to_string(&config_file)?;
    let pin = |provider: &str, model: &str| {
        fs::write(
            &config_file,
            format!("{defaults}uia_provider = {provider:?}\nuia_model = {model:?}\n"),
        )
    };
    let choose = ["--from-profile"];
    let manual = [
        "--provider-id",
        DEFAULT_PROVIDER,
        "--model-id",
        DEFAULT_MODEL,
    ];
    for invalid in [
        &[][..],
        &manual[..2],
        &manual[2..],
        &["--from-profile", "--provider-id", DEFAULT_PROVIDER],
        &["--from-profile", "--model-id", DEFAULT_MODEL],
        &[
            "--from-profile",
            "--model-id",
            DEFAULT_MODEL,
            "--provider-id",
            DEFAULT_PROVIDER,
        ],
    ] {
        assert!(invoke_model(home, invalid).is_err());
    }
    let (text, preview) = invoke_model(home, &choose)?;
    assert_eq!(preview["profile_snapshot"], "profile_default");
    assert_eq!(preview["selected_route"]["model"], DEFAULT_MODEL);
    assert_eq!(preview["runtime_verified"], false);
    assert!(text.contains("Einmalige Übernahme des Profilstandards"));
    assert!(text.contains("frühere Antworten"));
    assert!(!text.contains("127.0.0.1") && !preview.to_string().contains("127.0.0.1"));
    let token = preview["confirmation"].as_str().ok_or("preview")?;
    let confirm = ["--from-profile", "--confirm", token];
    let (_, explicit) = invoke_model(home, &manual)?;
    assert!(explicit.get("profile_snapshot").is_none());
    assert_ne!(explicit["confirmation"], token);
    assert!(invoke_model(home, &[&manual[..], &["--confirm", token]].concat()).is_err());
    let provider = fixture
        .profile
        .join("providers")
        .join(format!("{DEFAULT_PROVIDER}.toml"));
    let original = fs::read(&provider)?;
    write_provider(&provider, DEFAULT_PROVIDER, REPLACEMENT_ENDPOINT)?;
    assert!(invoke_model(home, &confirm).is_err());
    fs::write(provider, original)?;
    pin(PERSONAL_PROVIDER, PERSONAL_MODEL)?;
    assert!(invoke_model(home, &confirm).is_err());
    pin(DEFAULT_PROVIDER, DEFAULT_MODEL)?;
    assert!(invoke_model(home, &confirm).is_err());
    assert!(current()?.as_ref() == Some(&fixture.record));

    let (text, preview) = invoke_model(home, &choose)?;
    assert_eq!(preview["profile_snapshot"], "uia_pin");
    assert!(text.contains("Einmalige Übernahme der UIA-Auswahl"));
    let token = preview["confirmation"].as_str().ok_or("new preview")?;
    let confirm = ["--from-profile", "--confirm", token];
    let (_, applied) = invoke_model(home, &confirm)?;
    assert_eq!(applied["state"], "applied");
    assert_eq!(applied["resulting_config_revision"], 2);
    assert!(invoke_model(home, &confirm).is_err());
    let stored = current()?.ok_or("missing updated instance")?;
    assert_eq!(stored.canonical_session, fixture.record.canonical_session);
    let route = stored.model_route.as_ref().ok_or("missing route")?;
    assert_eq!(route.provider.as_str(), DEFAULT_PROVIDER);
    assert_eq!(route.model.as_str(), DEFAULT_MODEL);
    let (_, again) = invoke_model(home, &choose)?;
    let token = again["confirmation"].as_str().ok_or("unchanged preview")?;
    let (_, same) = invoke_model(home, &["--from-profile", "--confirm", token])?;
    assert_eq!(same["state"], "already_configured");
    assert_eq!(same["resulting_config_revision"], 2);
    pin(PERSONAL_PROVIDER, PERSONAL_MODEL)?;
    assert!(current()?.as_ref() == Some(&stored));
    assert!(fs::read_dir(state.join("grants"))?.next().is_none());
    assert!(fs::read_dir(state.join("transcripts"))?.next().is_none());
    Ok(())
}
