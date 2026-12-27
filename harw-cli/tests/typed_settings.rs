//! Exercise the actual CLI and its profile writer without user configuration.
use std::{collections::BTreeMap, ffi::OsString, fs, path::Path, process::Command};

type Result = std::result::Result<(), Box<dyn std::error::Error>>;

fn set(home: &Path, key: &str, input: &str, scope: &str, ok: bool) -> Result {
    let output = Command::new(env!("CARGO_BIN_EXE_harw"))
        .env_clear()
        .env("HOME", home)
        .current_dir(home)
        .arg("--home")
        .arg(home)
        .args(["settings", "set", key, input, scope])
        .output()?;
    assert_eq!(output.status.success(), ok, "{key}: {output:?}");
    Ok(())
}

#[test]
fn typed_profile_round_trip_and_backup() -> Result {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    set(home, "jobs.max_running", "1", "--global", true)?;
    let file = home.join("profiles/default/config.toml");
    let original = format!("# keep\n{}", fs::read_to_string(&file)?);
    fs::write(&file, &original)?;
    set(
        home,
        "agent_compiler.auto_build_uia",
        "false",
        "--global",
        true,
    )?;
    assert_eq!(
        fs::read_to_string(file.with_file_name("config.toml.bak.2"))?,
        original
    );
    for (limit, enabled) in [(1, false), (256, true)] {
        if enabled {
            set(home, "jobs.max_running", "256", "--global", true)?;
            set(
                home,
                "agent_compiler.auto_build_uia",
                "true",
                "--global",
                true,
            )?;
        }
        let text = fs::read_to_string(&file)?;
        assert!(text.contains("# keep"));
        let doc: toml::Value = toml::from_str(&text)?;
        assert_eq!(doc["jobs"]["max_running"].as_integer(), Some(limit));
        assert_eq!(
            doc["agent_compiler"]["auto_build_uia"].as_bool(),
            Some(enabled)
        );
    }
    Ok(())
}

fn backup_snapshot(profile: &Path) -> std::io::Result<BTreeMap<OsString, Vec<u8>>> {
    let mut backups = BTreeMap::new();
    for entry in fs::read_dir(profile)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("config.toml.bak.") {
            backups.insert(name, fs::read(entry.path())?);
        }
    }
    Ok(backups)
}

#[test]
fn invalid_candidates_never_rotate_or_replace() -> Result {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    set(home, "policy_profile", "strict", "--global", true)?;
    let profile = home.join("profiles/default");
    let file = profile.join("config.toml");
    let original = fs::read(&file)?;
    for (key, input) in [
        ("jobs.max_running", "0"),
        ("jobs.max_running", "257"),
        ("jobs.max_running", "4294967296"),
        ("jobs.max_running", "false"),
        ("jobs.max_running", "\"8\""),
        ("jobs.max_running", "8.0"),
        ("agent_compiler.auto_build_uia", "1"),
        ("agent_compiler.auto_build_uia", "yes"),
        ("active_uia_definition", "missing-fixture@999"),
    ] {
        let previous = backup_snapshot(&profile)?;
        set(home, key, input, "--global", false)?;
        assert_eq!(fs::read(&file)?, original);
        assert_eq!(backup_snapshot(&profile)?, previous, "{key}");
    }
    Ok(())
}

#[test]
fn inline_siblings_are_never_discarded() -> Result {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    set(home, "jobs.max_running", "4", "--global", true)?;
    let file = home.join("profiles/default/config.toml");
    let seed = "config_version = 1\nagent_compiler = { keep_versions = 2 }\n";
    fs::write(&file, seed)?;
    set(
        home,
        "agent_compiler.auto_build_uia",
        "false",
        "--global",
        false,
    )?;
    assert_eq!(fs::read_to_string(file)?, seed);
    Ok(())
}

#[test]
fn project_candidate_uses_only_project_destination() -> Result {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    set(home, "jobs.max_running", "8", "--project", true)?;
    let root = home.join("profiles/default");
    let project = fs::read_dir(root.join("projects"))?
        .next()
        .ok_or("no project")??
        .path();
    let path = project.join("settings.toml");
    let text = fs::read_to_string(&path)?;
    let doc: toml::Value = toml::from_str(&text)?;
    assert_eq!(doc["jobs"]["max_running"].as_integer(), Some(8));
    assert!(!project.join("config.toml").exists());
    set(home, "jobs.max_running", "0", "--project", false)?;
    assert_eq!(fs::read_to_string(path)?, text);
    Ok(())
}

#[test]
fn busy_writer_and_invalid_reset_leave_profile_untouched() -> Result {
    let dir = tempfile::tempdir()?;
    let home = dir.path();
    set(home, "jobs.max_running", "8", "--global", true)?;
    let file = home.join("profiles/default/config.toml");
    let before = fs::read(&file)?;
    let lock = harw_config::ConfigWriter::open_locked(&file)?;
    set(home, "jobs.max_running", "10", "--global", false)?;
    assert_eq!(fs::read(&file)?, before);
    drop(lock);
    let seed = "config_version = 1\nactive_uia_definition = 'missing-fixture@999'\n[jobs]\nmax_running = 8\n";
    fs::write(&file, seed)?;
    let output = Command::new(env!("CARGO_BIN_EXE_harw"))
        .env_clear()
        .env("HOME", home)
        .current_dir(home)
        .arg("--home")
        .arg(home)
        .args(["config", "set", "jobs.max_running"])
        .output()?;
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(file)?, seed);
    Ok(())
}
