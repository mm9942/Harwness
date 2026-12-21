//! Real Owner command, isolated gateway profile and synthetic AuthHub public key.

use clap::Parser as _;
use harw_session_host::uia_catalog::PersonalUiaProfilePolicy;

use super::*;
use crate::personal_uia_model::{
    authorizes_follow, configure, followed_selection, profile_destination, resolve_profile_model,
};

pub(super) fn invoke_model(home: &Path, args: &[&str]) -> Result<(String, Value), String> {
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

#[test]
fn followed_selection_accepts_another_model_only_at_an_approved_current_destination() -> TestResult
{
    let root = tempfile::tempdir()?;
    configure_routes(root.path())?;
    let second = "another-installed-model";
    fs::write(
        root.path().join("models").join(format!("{second}.toml")),
        format!("id = {second:?}\nprovider = {DEFAULT_PROVIDER:?}\ncontext_window = 32768\n"),
    )?;
    let mut config = harw_config::discover_config(&[root.path().to_path_buf()])?;
    let pin = profile_destination(&config, DEFAULT_PROVIDER)?;
    let mut policy = PersonalUiaProfilePolicy {
        device_choices: None,
        owner_device: DeviceId::try_from_str(ORIGIN)?,
        membership_revision: 1,
        destinations: [(DEFAULT_PROVIDER.to_owned(), pin)].into(),
    };
    let initial = followed_selection(&config, &policy)?;
    assert_eq!(initial.route.model.as_str(), DEFAULT_MODEL);
    config.harness.uia_provider = Some(DEFAULT_PROVIDER.into());
    assert!(followed_selection(&config, &policy).is_err());
    config.harness.uia_model = Some(second.into());
    let selected = followed_selection(&config, &policy)?;
    assert_eq!(selected.route.model.as_str(), second);
    assert_ne!(selected.destination, initial.destination);
    assert_eq!(profile_destination(&config, DEFAULT_PROVIDER)?, pin);
    config.harness.uia_model = Some(PERSONAL_MODEL.into());
    assert!(followed_selection(&config, &policy).is_err());
    config.harness.uia_provider = Some(PERSONAL_PROVIDER.into());
    assert!(followed_selection(&config, &policy).is_err());
    let other = profile_destination(&config, PERSONAL_PROVIDER)?;
    policy.destinations.insert(PERSONAL_PROVIDER.into(), other);
    assert_eq!(
        followed_selection(&config, &policy)?.route.model.as_str(),
        PERSONAL_MODEL
    );

    let edits: [fn(&mut harw_config::ProviderToml); 7] = [
        |provider| provider.base_url = REPLACEMENT_ENDPOINT.into(),
        |provider| provider.api = "openai-responses".into(),
        |provider| provider.auth_header = Some("bearer".into()),
        |provider| provider.gateway_identity_headers = true,
        |provider| provider.enabled = false,
        |provider| {
            provider
                .headers
                .insert("x-routing".into(), "fixture".into());
        },
        |provider| provider.auth = Some(harw_config::SecretRef::Env("FIXTURE".into())),
    ];
    for edit in edits {
        let mut changed = config.clone();
        let provider = changed
            .providers
            .get_mut(PERSONAL_PROVIDER)
            .ok_or("provider")?;
        edit(provider);
        assert!(followed_selection(&changed, &policy).is_err());
    }
    Ok(())
}

fn confirm_model(home: &Path, args: &[&str]) -> TestResult<Value> {
    let (_, preview) = invoke_model(home, args)?;
    let token = preview["confirmation"].as_str().ok_or("preview")?;
    Ok(invoke_model(home, &[args, &["--confirm", token]].concat())?.1)
}

#[test]
fn follow_profile_requires_review_of_every_destination_and_each_mode_change() -> TestResult {
    let root = tempfile::tempdir()?;
    let fixture = owner_fixture(root.path())?;
    let home = &fixture.home;
    let state = fixture.remote.join(STORE);
    let catalog = PersonalUiaCatalog::open(&state.join("catalog"))?;
    let current = || catalog.read(&fixture.record.instance);
    let follow = ["--follow-profile"];
    let both = [
        "--follow-profile",
        "--allow-profile-provider",
        PERSONAL_PROVIDER,
    ];
    let manual = [
        "--provider-id",
        DEFAULT_PROVIDER,
        "--model-id",
        DEFAULT_MODEL,
    ];
    for invalid in [
        &["--follow-profile", "--from-profile"][..],
        &["--follow-profile", "--provider-id", DEFAULT_PROVIDER],
        &["--follow-profile", "--model-id", DEFAULT_MODEL],
        &[
            "--from-profile",
            "--allow-profile-provider",
            PERSONAL_PROVIDER,
        ],
        &["--follow-profile", "--allow-profile-provider", "missing"],
    ] {
        assert!(invoke_model(home, invalid).is_err());
    }
    let path = &fixture.personal_provider_file;
    let reviewed = format!(
        "{}\n[headers]\nx-routing = \"private-routing-value\"\n",
        fs::read_to_string(path)?
    );
    fs::write(path, &reviewed)?;
    let (text, preview) = invoke_model(home, &both)?;
    let proposed = &preview["selected_profile_policy"];
    assert_eq!(preview["profile_snapshot"], "profile_default");
    assert_eq!(preview["runtime_verified"], false);
    assert_eq!(proposed["owner_device"], ORIGIN);
    assert_eq!(proposed["membership_revision"], 1);
    let destinations = proposed["destinations"].as_object().ok_or("destinations")?;
    assert_eq!(destinations.len(), 2);
    let (before_confirm, _) = text
        .split_once("Bestätigung für --confirm")
        .ok_or("review")?;
    assert!(
        before_confirm.contains(DEFAULT_PROVIDER) && before_confirm.contains(PERSONAL_PROVIDER)
    );
    assert!(before_confirm.contains("jedes dieser Ziele frühere Gesprächsteile"));
    for private in ["127.0.0.1", "private-routing-value"] {
        assert!(!text.contains(private) && !preview.to_string().contains(private));
    }
    let token = preview["confirmation"].as_str().ok_or("follow review")?;
    let confirm = ["--confirm", token];
    for mode in [&follow[..], &["--from-profile"], &manual[..]] {
        assert!(invoke_model(home, &[mode, &confirm].concat()).is_err());
    }
    let command = [&both[..], &confirm].concat();
    let config_file = fixture.profile.join("config.toml");
    let defaults = fs::read_to_string(&config_file)?;
    fs::write(
        &config_file,
        format!("{defaults}uia_provider = {DEFAULT_PROVIDER:?}\nuia_model = {DEFAULT_MODEL:?}\n"),
    )?;
    assert!(invoke_model(home, &command).is_err());
    fs::write(config_file, defaults)?;
    fs::write(
        path,
        reviewed.replace(PINNED_ENDPOINT, REPLACEMENT_ENDPOINT),
    )?;
    assert!(invoke_model(home, &command).is_err());
    write_provider(path, PERSONAL_PROVIDER, PINNED_ENDPOINT)?;
    assert!(invoke_model(home, &command).is_err());
    assert!(current()?.as_ref() == Some(&fixture.record));
    fs::write(path, reviewed)?;
    let (_, applied) = invoke_model(home, &command)?;
    assert_eq!(applied["state"], "applied");
    assert_eq!(applied["resulting_config_revision"], 2);
    assert!(invoke_model(home, &command).is_err());
    let stored = current()?.ok_or("stored policy")?;
    assert_eq!(stored.canonical_session, fixture.record.canonical_session);
    assert_eq!(serde_json::to_value(&stored.profile_policy)?, *proposed);
    let same = confirm_model(home, &both)?;
    assert_eq!(same["state"], "already_configured");
    assert_eq!(same["resulting_config_revision"], 2);
    let reduced = confirm_model(home, &follow)?;
    assert_eq!(reduced["previous_profile_policy"], *proposed);
    assert_eq!(reduced["resulting_config_revision"], 3);
    let reduced = current()?
        .and_then(|record| record.profile_policy)
        .ok_or("reduced")?;
    assert_eq!(reduced.destinations.len(), 1);
    assert!(reduced.destinations.contains_key(DEFAULT_PROVIDER));
    let fixed = confirm_model(home, &["--from-profile"])?;
    assert_eq!(fixed["resulting_config_revision"], 4);
    assert!(current()?.ok_or("snapshot")?.profile_policy.is_none());
    assert_eq!(
        confirm_model(home, &follow)?["resulting_config_revision"],
        5
    );
    assert_eq!(
        confirm_model(home, &manual)?["resulting_config_revision"],
        6
    );
    let final_record = current()?.ok_or("fixed route")?;
    assert!(final_record.profile_policy.is_none());
    assert!(final_record.model_route == stored.model_route);
    assert!(fs::read_dir(state.join("grants"))?.next().is_none());
    assert!(fs::read_dir(state.join("transcripts"))?.next().is_none());
    Ok(())
}

#[test]
fn follow_requires_the_issuing_membership_in_the_exact_instance_scope() -> TestResult {
    let root = tempfile::tempdir()?;
    let fixture = owner_fixture(root.path())?;
    let remote = &fixture.remote;
    let device = DeviceId::try_from_str(ORIGIN)?;
    assert!(authorizes_follow(
        &root.path().join("absent"),
        &fixture.record
    ));
    confirm_model(&fixture.home, &["--follow-profile"])?;
    let target = fixture
        .authhub
        .block_on(Target::open(&fixture.home, &device, Some(INSTANCE)))?;
    target.with_current_catalog(|_, exact| {
        assert!(authorizes_follow(remote, exact));
        Ok(())
    })?;
    let followed = target.record();
    assert!(!authorizes_follow(&root.path().join("absent"), followed));
    let mut changed = followed.clone();
    changed.instance.scope.tenant = TenantId::try_from_str("another-tenant")?;
    assert!(!authorizes_follow(remote, &changed));
    let mut changed = followed.clone();
    changed.instance.scope.user_id.push('x');
    assert!(!authorizes_follow(remote, &changed));
    let mut changed = followed.clone();
    let policy = changed.profile_policy.as_mut().ok_or("policy")?;
    policy.membership_revision += 1;
    assert!(!authorizes_follow(remote, &changed));
    assert_eq!(DeviceRegistry::new(remote).mark_revoked(&device)?, 1);
    assert!(!authorizes_follow(remote, followed));
    assert!(authorizes_follow(remote, &fixture.record));
    Ok(())
}

#[test]
fn profile_destinations_include_the_current_provider_and_count_unique_ids() -> TestResult {
    let root = tempfile::tempdir()?;
    let fixture = owner_fixture(root.path())?;
    let ids = (1..=8).map(|id| format!("extra-{id}")).collect::<Vec<_>>();
    for id in &ids {
        let path = fixture.profile.join("providers").join(format!("{id}.toml"));
        write_provider(&path, id, PINNED_ENDPOINT)?;
    }
    let mut args = vec![
        "--follow-profile",
        "--allow-profile-provider",
        DEFAULT_PROVIDER,
    ];
    for id in ids.iter().take(7) {
        args.extend(["--allow-profile-provider", id.as_str()]);
    }
    let (_, review) = invoke_model(&fixture.home, &args)?;
    let pins = review["selected_profile_policy"]["destinations"]
        .as_object()
        .ok_or("destinations")?;
    assert_eq!(pins.len(), 8);
    assert_ne!(pins.get("extra-1"), pins.get("extra-2"));
    args.extend(["--allow-profile-provider", "extra-8"]);
    assert!(invoke_model(&fixture.home, &args).is_err());
    Ok(())
}
