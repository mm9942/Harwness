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
            action: UiaAction::List
        })
    ));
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
            assert_eq!(request.limit.get(), MAX_INSTANCES);
            match request.cursor {
                None => Ok(first.clone()),
                Some(cursor) if cursor.as_str() == "private-cursor" => Ok(second.clone()),
                _ => Err("unexpected cursor".into()),
            }
        },
    )
    .await?;
    assert_eq!(
        serde_json::to_value(&rows)?,
        json!([
            {"instance_id":"alpha", "display_name":"Ada", "availability":"available"},
            {"instance_id":"beta", "display_name":"Ada", "availability":"available"}
        ])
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
    let next = page("beta", None)?;
    let mut foreign = next.clone();
    foreign.entries[0].instance.key.scope.user_id = "another".into();
    let mut restarted = next.clone();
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
    let checks = Cell::new(0);
    let result = collect(
        async || {
            checks.set(checks.get() + 1);
            if checks.get() == 4 {
                Err(CHANGED.to_owned())
            } else {
                Ok(())
            }
        },
        async |request: DiscoveryRequest| {
            Ok(if request.cursor.is_none() {
                first.clone()
            } else {
                next.clone()
            })
        },
    )
    .await;
    assert!(matches!(result, Err(error) if error == CHANGED));
    Ok(())
}

#[tokio::test]
async fn discovery_stops_before_following_a_loop_or_ninth_page() -> TestResult {
    let repeated = vec![
        page("alpha", Some("one"))?,
        page("beta", Some("two"))?,
        page("gamma", Some("one"))?,
    ];
    let mut excessive = Vec::new();
    for index in 0..MAX_INSTANCES {
        let id = format!("assistant-{index}");
        excessive.push(page(&id, Some(&id))?);
    }
    for pages in [repeated, excessive] {
        assert!(matches!(replay(pages).await, Err(error) if error == INVALID));
    }
    Ok(())
}
