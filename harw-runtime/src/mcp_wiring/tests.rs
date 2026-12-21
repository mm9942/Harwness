use super::*;
use crate::{sandbox::root_sandbox_with_network, test_support::TestResult};
use harw_authority::NetworkScope;

fn server(transport: McpTransportToml) -> McpServerToml {
    let stdio = transport == McpTransportToml::Stdio;
    McpServerToml {
        name: String::new(),
        description: String::new(),
        transport,
        command: stdio.then(|| "mcp-server".to_owned()),
        args: if stdio {
            vec!["--stdio".into()]
        } else {
            Vec::new()
        },
        url: (!stdio).then(|| "https://mcp.example.com/mcp".into()),
        auth: None,
        tools: vec!["search".to_owned()],
        enabled: true,
    }
}

#[test]
fn discovery_checks_entry_and_explicit_scope_before_any_io() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let host = "mcp.example.com".to_owned();
    let allowed = root_sandbox_with_network(
        EntryKind::Tui,
        root.path(),
        NetworkScope::from_hosts([host.clone()]),
    )?;
    let mut config = ResolvedConfig::default();
    let http = server(McpTransportToml::StreamableHttp);
    let mut disabled = http.clone();
    disabled.enabled = false;
    config.mcps.insert("docs".into(), http.clone());
    config.mcps.insert("off".into(), disabled);
    assert!(server_specs(&config, EntryKind::Tui, home.path(), &allowed).is_empty());
    config.network.allow_hosts.push(host);
    for denied in [
        EntryKind::Doctor,
        EntryKind::LocalEcho,
        EntryKind::JobPrompt,
        EntryKind::SessionHost,
        EntryKind::McpServe,
    ] {
        assert!(server_specs(&config, denied, home.path(), &allowed).is_empty());
    }
    let public_web = root_sandbox_with_network(
        EntryKind::Tui,
        root.path(),
        NetworkScope::from_targets([harw_authority::EgressTarget::PublicDns]),
    )?;
    assert!(server_specs(&config, EntryKind::Tui, home.path(), &public_web).is_empty());
    let specs = server_specs(&config, EntryKind::Tui, home.path(), &allowed);
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].name, "docs");
    assert_eq!(specs[0].allowed_tools, ["search"]);
    assert!(matches!(
        specs[0].endpoint,
        McpEndpoint::Http { token: None, .. }
    ));
    let mut authenticated = http;
    authenticated.auth = Some(SecretRef::Keyring("unavailable".into()));
    config.mcps.insert("docs".into(), authenticated);
    assert!(server_specs(&config, EntryKind::Tui, home.path(), &allowed).is_empty());
    Ok(())
}

#[test]
fn loopback_needs_explicit_host_and_local_policy_and_cannot_take_credentials() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let host = "127.0.0.1".to_owned();
    let allowed = root_sandbox_with_network(
        EntryKind::Tui,
        root.path(),
        NetworkScope::from_hosts([host.clone()]),
    )?;
    let mut config = ResolvedConfig::default();
    config.network.allow_hosts.push(host);
    let mut http = server(McpTransportToml::StreamableHttp);
    http.url = Some("http://127.0.0.1:8080/mcp".into());
    assert!(allowed_endpoint(&config, home.path(), &allowed, &http).is_none());
    config.network.allow_private = true;
    assert!(allowed_endpoint(&config, home.path(), &allowed, &http).is_some());
    http.auth = Some(SecretRef::Env("PATH".into()));
    assert!(allowed_endpoint(&config, home.path(), &allowed, &http).is_none());
    Ok(())
}

#[test]
fn local_listener_grant_cannot_follow_a_changed_socket_or_path() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let directory = home.path().join("secrets");
    std::fs::create_dir(&directory)?;
    let token = directory.join("mcp");
    std::fs::write(&token, "local-test-credential")?;
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600))?;
    let host = "127.0.0.1".to_owned();
    let sandbox = root_sandbox_with_network(
        EntryKind::Tui,
        root.path(),
        NetworkScope::from_hosts([host.clone()]),
    )?;
    let mut config = ResolvedConfig::default();
    config.network.allow_hosts.push(host);
    config.network.allow_private = true;
    let reference = SecretRef::File(token.display().to_string());
    config.harness.mcp_listener.enabled = true;
    config.harness.mcp_listener.listen_addr = "127.0.0.1:1337".into();
    config
        .harness
        .mcp_listener
        .principals
        .push(harw_config::McpPrincipalToml {
            id: "local".into(),
            tenant: "test".into(),
            workspace: "workspace".into(),
            credential_ref: reference.clone(),
            job_capabilities: Vec::new(),
        });
    let mut http = server(McpTransportToml::StreamableHttp);
    http.url = Some("http://127.0.0.1:1337/mcp".into());
    http.auth = Some(reference);
    let allowed = allowed_endpoint(&config, home.path(), &sandbox, &http);
    assert!(matches!(allowed, Some(McpEndpoint::LocalListener { .. })));
    assert!(!format!("{allowed:?}").contains("local-test-credential"));
    for changed in [
        "http://127.0.0.1:1337/elsewhere",
        "http://127.0.0.1:1338/mcp",
    ] {
        http.url = Some(changed.into());
        assert!(allowed_endpoint(&config, home.path(), &sandbox, &http).is_none());
    }
    Ok(())
}

#[test]
fn stdio_source_must_be_isolated_and_workspace_bound() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let allowed = crate::sandbox::root_sandbox(EntryKind::Tui, root.path())?;
    let denied = crate::sandbox::root_sandbox(EntryKind::Web, root.path())?;
    let mut stdio = server(McpTransportToml::Stdio);
    let launcher = BwrapLauncher::new("/usr/bin/bwrap".into());
    assert!(isolated_stdio(home.path(), &denied, &stdio, &launcher).is_none());
    assert!(isolated_stdio(root.path(), &allowed, &stdio, &launcher).is_none());
    let endpoint = isolated_stdio(home.path(), &allowed, &stdio, &launcher);
    let Some(McpEndpoint::IsolatedStdio {
        command,
        args,
        workspace,
    }) = endpoint
    else {
        return Err(crate::test_support::TestError::Missing(
            "isolated stdio plan",
        ));
    };
    assert_eq!(workspace, root.path().canonicalize()?);
    assert_eq!(command, "/usr/bin/bwrap");
    assert!(args.iter().any(|arg| arg == "--unshare-net"));
    assert!(args.iter().any(|arg| arg == "--clearenv"));
    assert!(
        !args
            .iter()
            .any(|arg| arg == "--bind" || arg == "--share-net")
    );
    assert!(args.ends_with(&["--".into(), "mcp-server".into(), "--stdio".into()]));
    stdio.auth = Some(SecretRef::Env("PATH".into()));
    assert!(isolated_stdio(home.path(), &allowed, &stdio, &launcher).is_none());
    Ok(())
}

#[cfg(unix)]
#[test]
fn local_credentials_are_bounded_private_and_confined_to_home() -> TestResult {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let home = tempfile::tempdir()?;
    let directory = home.path().join("secrets");
    std::fs::create_dir(&directory)?;
    let token = directory.join("mcp");
    let reference = SecretRef::File(token.display().to_string());
    std::fs::write(&token, "test-credential\n")?;
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600))?;
    assert_eq!(
        resolve_token(home.path(), &reference).as_deref(),
        Some(b"test-credential".as_slice())
    );
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o644))?;
    assert!(resolve_token(home.path(), &reference).is_none());
    let outside = home.path().join("unrelated");
    std::fs::rename(&token, &outside)?;
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600))?;
    std::fs::hard_link(&outside, &token)?;
    assert!(resolve_token(home.path(), &reference).is_none());
    std::fs::remove_file(&token)?;
    symlink(&outside, &token)?;
    assert!(resolve_token(home.path(), &reference).is_none());
    assert!(resolve_token(home.path(), &SecretRef::File(outside.display().to_string())).is_none());
    Ok(())
}
