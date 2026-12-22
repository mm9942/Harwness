use std::cell::Cell;

use clap::Parser as _;
use serde_json::json;

use super::*;
use crate::cli::{Cli, Command, UiaAction};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[test]
fn discovery_requires_a_host_alias_and_keeps_list_local() -> TestResult {
    let parse = |args: &[&str]| {
        Cli::try_parse_from(["harw", "uia"].into_iter().chain(args.iter().copied()))
    };
    let cli = parse(&["discover", "--host", "studio"])?;
    let Some(Command::Uia { action }) = cli.command else {
        return Err("missing UIA action".into());
    };
    assert!(action.uses_own_configuration_flow());
    assert!(matches!(action, UiaAction::Discover { host } if host == "studio"));
    assert!(parse(&["discover"]).is_err());
    assert!(parse(&["discover", "--host", "studio", "--device", "another"]).is_err());
    assert!(parse(&["list", "--host", "studio"]).is_err());
    assert!(matches!(
        parse(&["list"])?.command,
        Some(Command::Uia {
            action: UiaAction::List {
                device: None,
                instance: None
            }
        })
    ));
    assert!(matches!(
        parse(&["list", "--device", "phone"])?.command,
        Some(Command::Uia {
            action: UiaAction::List { device: Some(id), instance: None }
        }) if id == "phone"
    ));
    assert!(parse(&["list", "--instance", "work"]).is_err());
    assert!(matches!(
        parse(&["list", "--device", "phone", "--instance", "work"])?.command,
        Some(Command::Uia {
            action: UiaAction::List { device: Some(id), instance: Some(instance) }
        }) if id == "phone" && instance == "work"
    ));
    assert!(parse(&["list", "--device", "phone", "--host", "studio"]).is_err());
    assert!(require_onion(&Target::Unix("/tmp/fixture".into())).is_err());
    let direct = Target::Node {
        alias: "studio".into(),
        endpoint: "127.0.0.1:8123".into(),
        expected_node: "fixture".into(),
        route: NodeRoute::DirectOptIn,
    };
    assert!(require_onion(&direct).is_err());
    Ok(())
}

#[test]
fn discovery_help_and_json_use_the_noninteractive_cli_path() -> TestResult {
    let Err(help) =
        crate::try_parse_cli_from(["harw", "uia", "discover", "--help"].map(Into::into))
    else {
        return Err("expected discovery help".into());
    };
    assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
    let rendered = help.to_string();
    assert!(rendered.contains("--host") && rendered.contains("Onion"));

    let root = tempfile::tempdir()?;
    let home = root.path().join("uninitialized");
    for argv in [
        ["harw", "--json", "uia", "discover", "--host", "studio"],
        ["harw", "uia", "discover", "--host", "studio", "--json"],
        ["harw", "--json", "uia", "list", "--device", "phone"],
        ["harw", "uia", "list", "--device", "phone", "--json"],
    ] {
        let (cli, _) = crate::try_parse_cli_from(argv.map(Into::into))?;
        assert!(cli.global.json);
        assert!(!crate::starts_tui(&cli));
        crate::reject_misplaced_session_flags(cli.command.as_ref(), &cli.global)?;
        crate::reject_unsupported_json(cli.command.as_ref(), &cli.global)?;
        crate::run_startup_migrations(&cli.command, Some(home.clone()))?;
        assert!(!home.exists());
    }
    Ok(())
}

fn page(id: &str, next: Option<&str>) -> TestResult<DiscoveryPage> {
    Ok(serde_json::from_value(json!({
        "entries": [{
            "instance": {
                "key": {
                    "scope": {
                        "issuer": "fixture-node", "issuer_key_fingerprint": vec![1_u8; 32],
                        "tenant": "fixture-tenant", "user_id": "private-owner"
                    },
                    "instance_id": id
                },
                "coordinator": {
                    "node": "fixture-node", "key_fingerprint": vec![1_u8; 32], "epoch": 1
                }
            },
            "display_name": "Ada", "config_revision": 1,
            "definition": {"id": "private-definition", "revision": 1, "digest": "ab".repeat(32)},
            "availability": "available", "last_verified_unix": 1, "capabilities": ["discover"]
        }],
        "next": next
    }))?)
}

#[tokio::test]
async fn discovery_keeps_distinct_ids_and_projects_only_visible_metadata() -> TestResult {
    let first = page("alpha", Some("private-cursor"))?;
    let second = page("beta", None)?;
    let rows = collect(
        async || Ok(()),
        async |request: DiscoveryRequest| {
            assert_eq!(request.limit.get(), DISCOVERY_PAGE_SIZE);
            match request.cursor {
                None => Ok(first.clone()),
                Some(cursor) if cursor.as_str() == "private-cursor" => Ok(second.clone()),
                _ => Err("unexpected cursor".into()),
            }
        },
    )
    .await?;
    assert_eq!(
        json_report(&rows),
        json!({
            "version": 1,
            "scope": "personal_remote",
            "assistants": [
                {"instance_id":"alpha", "display_name":"Ada", "availability":"available"},
                {"instance_id":"beta", "display_name":"Ada", "availability":"available"}
            ]
        })
    );
    let rendered = text(&rows);
    assert!(rendered.contains("Ada  (alpha)") && rendered.contains("Ada  (beta)"));
    assert!(!rendered.contains("private") && !rendered.contains("fixture"));
    Ok(())
}

async fn replay(pages: Vec<DiscoveryPage>) -> Result<Vec<Row>, String> {
    let mut pages = pages.into_iter();
    collect(
        async || Ok(()),
        async |_| pages.next().ok_or_else(|| "access withdrawn".to_owned()),
    )
    .await
}

#[tokio::test]
async fn discovery_withholds_partial_results_on_changed_authority_or_pages() -> TestResult {
    let first = page("alpha", Some("step"))?;
    let mut foreign = page("beta", None)?;
    foreign.entries[0].instance.key.scope.user_id = "another".into();
    let mut restarted = page("beta", None)?;
    restarted.entries[0].instance.coordinator.epoch = std::num::NonZeroU64::MIN.saturating_add(1);
    let empty = DiscoveryPage {
        entries: Vec::new(),
        next: None,
    };
    assert!(replay(vec![empty.clone()]).await?.is_empty());
    assert!(matches!(
        replay(vec![first.clone()]).await,
        Err(error) if error == "access withdrawn"
    ));
    for invalid in [
        foreign,
        restarted,
        page("alpha", None)?,
        page("beta", Some("step"))?,
        empty,
    ] {
        assert!(matches!(
            replay(vec![first.clone(), invalid]).await,
            Err(error) if error == INVALID
        ));
    }
    Ok(())
}

#[tokio::test]
async fn discovery_stops_on_lost_local_authority_before_or_after_each_read() -> TestResult {
    let first = page("alpha", Some("step"))?;
    let next = page("beta", None)?;
    // The local check covers the caller, alias, pin and managed role.
    // Losing any of them must withhold every row and stop further visits.
    for (withdraw_at, expected_reads) in [(1, 0), (2, 1), (3, 1), (4, 2)] {
        let checks = Cell::new(0);
        let reads = Cell::new(0);
        let result = collect(
            async || {
                checks.set(checks.get() + 1);
                if checks.get() == withdraw_at {
                    Err(CHANGED.to_owned())
                } else {
                    Ok(())
                }
            },
            async |request: DiscoveryRequest| {
                reads.set(reads.get() + 1);
                Ok(if request.cursor.is_none() {
                    first.clone()
                } else {
                    next.clone()
                })
            },
        )
        .await;
        assert!(matches!(result, Err(error) if error == CHANGED));
        assert_eq!(checks.get(), withdraw_at);
        assert_eq!(reads.get(), expected_reads);
    }
    Ok(())
}

#[tokio::test]
async fn discovery_walks_the_full_profile_with_distinct_ids_and_duplicate_names() -> TestResult {
    let mut pages = Vec::new();
    for index in 0..MAX_PROFILE_ASSISTANTS {
        let id = format!("assistant-{index}");
        pages.push(page(
            &id,
            (index + 1 < MAX_PROFILE_ASSISTANTS).then_some(id.as_str()),
        )?);
    }
    let rows = replay(pages.clone()).await?;
    assert_eq!(rows.len(), MAX_PROFILE_ASSISTANTS);
    assert_eq!(
        rows.last().ok_or("last instance")?.instance_id,
        "assistant-63"
    );
    *pages.last_mut().ok_or("last page")? = page("assistant-0", None)?;
    assert!(matches!(replay(pages).await, Err(error) if error == INVALID));
    Ok(())
}

#[tokio::test]
async fn discovery_stops_before_following_a_loop_or_exceeding_the_profile_limit() -> TestResult {
    let repeated = vec![
        page("alpha", Some("one"))?,
        page("beta", Some("two"))?,
        page("gamma", Some("one"))?,
    ];
    let mut excessive = Vec::new();
    for index in 0..MAX_PROFILE_ASSISTANTS {
        let id = format!("assistant-{index}");
        excessive.push(page(&id, Some(&id))?);
    }
    for pages in [repeated, excessive] {
        assert!(matches!(replay(pages).await, Err(error) if error == INVALID));
    }
    Ok(())
}

#[tokio::test]
async fn discovery_withholds_a_page_if_its_alias_loses_private_permissions() -> TestResult {
    use std::{fs, os::unix::fs::PermissionsExt as _};

    use harw_session_remote::alias::{AliasStore, HostAlias};

    let root = tempfile::tempdir()?;
    let store = AliasStore::new(root.path());
    let record = HostAlias {
        alias: "studio".into(),
        endpoint: format!("node:{}.onion:443", "a".repeat(56)),
        expected_node: Some("fixture-node".into()),
    };
    store.put(&record)?;
    let target = crate::attach_cmd::target_from_record(&record)?;
    require_onion(&target)?;
    let response = page("alpha", None)?;
    let reads = Cell::new(0);
    let result = collect(
        // Use the same on-disk alias reader as PinnedSource::verify without
        // changing HARW_STATE_DIR for any other client or concurrent test.
        async || {
            let current = store.get("studio").map_err(|_| CHANGED)?.ok_or(CHANGED)?;
            if crate::attach_cmd::target_from_record(&current)? != target {
                return Err(CHANGED.to_owned());
            }
            Ok(())
        },
        async |_| {
            reads.set(reads.get() + 1);
            fs::set_permissions(
                root.path().join("hosts/studio.json"),
                fs::Permissions::from_mode(0o644),
            )
            .map_err(|error| error.to_string())?;
            Ok(response.clone())
        },
    )
    .await;
    assert_eq!(reads.get(), 1);
    assert!(store.get("studio").is_err());
    assert!(matches!(result, Err(error) if error == CHANGED));
    Ok(())
}
