use super::*;
use crate::{ProviderToml, test_support::{TestResult, ctx, missing}};

fn provider(name: &str, models: &[&str], enabled: bool) -> TestResult<ProviderToml> {
    let source = format!(
        "name = {name:?}\napi = \"openai-chat\"\nbase_url = \"https://example.invalid/v1\"\nmodels = {models:?}\nenabled = {enabled}\n"
    );
    Ok(toml::from_str(&source).map_err(ctx("provider fixture"))?)
}

#[test]
fn separate_provider_identity_and_role_preferences_survive_roundtrip() -> TestResult {
    let mut config = ResolvedConfig::default();
    config.providers.insert("first".into(), provider("first", &["shared", "org/one"], true)?);
    config.providers.insert("second".into(), provider("second", &["shared"], true)?);
    config.providers.insert("disabled".into(), provider("disabled", &["shared"], false)?);
    let list = catalog(&config);
    assert_eq!(list.len(), 3);
    assert!(list.iter().any(|entry| entry.provider == "first" && entry.models == ["org/one", "shared"]));
    let mut bindings = AppModelBindings::default();
    bindings.set(AppModelRole::Chat, AppModelSelection::Exact {
        provider: "first".into(), model: "shared".into(),
    });
    bindings.set(AppModelRole::Translation, AppModelSelection::Exact {
        provider: "second".into(), model: "shared".into(),
    });
    let text = toml::to_string(&bindings).map_err(ctx("encode bindings"))?;
    let saved: AppModelBindings = toml::from_str(&text).map_err(ctx("decode bindings"))?;
    assert_eq!(saved, bindings);
    assert_eq!(saved.resolve(&config, AppModelRole::Chat), Ok(Some(ModelRef::new("first", "shared"))));
    assert_eq!(saved.resolve(&config, AppModelRole::Translation), Ok(Some(ModelRef::new("second", "shared"))));
    assert_eq!(saved.resolve(&config, AppModelRole::Verification), Ok(None));
    config.providers.remove("second");
    assert_eq!(saved.resolve(&config, AppModelRole::Translation), Err(SelectionError::UnavailableProvider));
    assert_eq!(saved.resolve(&config, AppModelRole::Chat), Ok(Some(ModelRef::new("first", "shared"))));
    Ok(())
}

#[test]
fn explicit_host_uia_and_exact_fail_closed_without_silent_fallback() -> TestResult {
    let mut config = ResolvedConfig::default();
    config.providers.insert("main".into(), provider("main", &["default"], true)?);
    config.providers.insert("other".into(), provider("other", &["uia"], true)?);
    config.harness.default_provider = Some("main".into());
    config.harness.default_model = Some("default".into());
    config.harness.uia_provider = Some("other".into());
    config.harness.uia_model = Some("uia".into());
    let mut prefs = AppModelBindings::default();
    prefs.set(AppModelRole::Chat, AppModelSelection::Uia);
    prefs.set(AppModelRole::Translation, AppModelSelection::HostDefault);
    assert_eq!(prefs.resolve(&config, AppModelRole::Chat), Ok(Some(ModelRef::new("other", "uia"))));
    assert_eq!(prefs.resolve(&config, AppModelRole::Translation), Ok(Some(ModelRef::new("main", "default"))));
    config.providers.get_mut("other").ok_or_else(missing("provider fixture"))?.enabled = false;
    assert_eq!(prefs.resolve(&config, AppModelRole::Chat), Err(SelectionError::UnavailableProvider));
    prefs.set(AppModelRole::Translation, AppModelSelection::Exact {
        provider: "main".into(), model: "uia".into(),
    });
    assert_eq!(prefs.resolve(&config, AppModelRole::Translation), Err(SelectionError::UnknownModel));
    Ok(())
}

#[test]
fn profile_persistence_keeps_sibling_roles_and_does_not_overwrite_invalid_selection() -> TestResult {
    let root = tempfile::tempdir().map_err(ctx("profile fixture"))?;
    let profile = root.path();
    let mut config = ResolvedConfig::default();
    config.providers.insert("first".into(), provider("first", &["shared"], true)?);
    config.providers.insert("second".into(), provider("second", &["shared"], true)?);
    assert_eq!(super::profile::load(profile).map_err(ctx("empty profile"))?, AppModelBindings::default());
    let first = AppModelSelection::Exact { provider: "first".into(), model: "shared".into() };
    let second = AppModelSelection::Exact { provider: "second".into(), model: "shared".into() };
    super::profile::set(profile, &config, AppModelRole::Chat, first.clone()).map_err(ctx("save chat"))?;
    super::profile::set(profile, &config, AppModelRole::Translation, second.clone()).map_err(ctx("save translation"))?;
    let restored = super::profile::load(profile).map_err(ctx("reopen profile"))?;
    assert_eq!(restored.selection(AppModelRole::Chat), first);
    assert_eq!(restored.selection(AppModelRole::Translation), second);
    let invalid = AppModelSelection::Exact { provider: "first".into(), model: "unknown".into() };
    assert!(super::profile::set(profile, &config, AppModelRole::Translation, invalid).is_err());
    assert_eq!(super::profile::load(profile).map_err(ctx("verify old selection"))?, restored);
    std::fs::write(profile.join(super::profile::FILE_NAME), "invalid = true").map_err(ctx("corrupt file"))?;
    assert!(super::profile::set(profile, &config, AppModelRole::Chat, AppModelSelection::Disabled).is_err());
    assert_eq!(std::fs::read_to_string(profile.join(super::profile::FILE_NAME)).map_err(ctx("protected corrupt file"))?, "invalid = true");
    Ok(())
}

#[test]
fn external_account_reference_is_persisted_per_role_but_never_native_authority()->TestResult {
    let root=tempfile::tempdir().map_err(ctx("profile fixture"))?;
    let config=ResolvedConfig::default();
    let external=AppModelSelection::External{provider:"chatgpt-plan".into(),account:"a".repeat(64),model:"gpt-fixture".into()};
    super::profile::set(root.path(),&config,AppModelRole::Translation,external.clone()).map_err(ctx("save external reference"))?;
    let saved=super::profile::load(root.path()).map_err(ctx("reopen profile"))?;
    assert_eq!(saved.selection(AppModelRole::Translation),external);
    assert_eq!(saved.selection(AppModelRole::Chat),AppModelSelection::Disabled);
    assert_eq!(saved.resolve(&config,AppModelRole::Translation),Err(SelectionError::ExternalOwnerRequired));
    let invalid=AppModelSelection::External{provider:"chatgpt-plan".into(),account:"raw-secret-token".into(),model:"gpt-fixture".into()};
    assert!(super::profile::set(root.path(),&config,AppModelRole::Chat,invalid).is_err());
    assert_eq!(super::profile::load(root.path()).map_err(ctx("verify earlier selection"))?,saved);
    let mut tampered=saved.clone();
    tampered.set(AppModelRole::Chat,AppModelSelection::External{provider:"chatgpt-plan".into(),account:"a".repeat(64),model:"SK-like-secret".into()});
    std::fs::write(root.path().join(super::profile::FILE_NAME),toml::to_string(&tampered).map_err(ctx("tampered fixture"))?)
        .map_err(ctx("fixture write"))?;
    assert!(super::profile::load(root.path()).is_err());
    Ok(())
}
