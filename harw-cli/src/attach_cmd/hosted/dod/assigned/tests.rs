use super::*;

// Public locator vector from harw-onion. These tests resolve an in-memory
// alias table only. No transport is installed.
const HOST: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion";

fn target(alias: &str, port: u16) -> Target {
    Target::Node {
        alias: alias.into(),
        endpoint: format!("{HOST}:{port}"),
        expected_node: format!("node-{alias}"),
        route: NodeRoute::OnionOnly,
    }
}

#[test]
fn validate_the_whole_alias_list_before_resolution() {
    for invalid in [
        vec![],
        vec!["east".to_owned(), "east".to_owned()],
        vec!["east".into(), "../unlisted".into()],
        vec!["east".into(), HOST.into()],
        vec!["east".into(), "west,extra".into()],
        (1..=9).map(|i| format!("h{i}")).collect(),
    ] {
        let mut calls = 0;
        assert!(
            targets(&invalid, |name| {
                calls += 1;
                Ok(target(name, 443))
            })
            .is_err()
        );
        assert_eq!(calls, 0);
    }
    let hosts: Vec<_> = (1..=8).rev().map(|i| format!("h{i}")).collect();
    let mut resolved = Vec::new();
    let mut port = 443;
    let selected = targets(&hosts, |name| {
        resolved.push(name.to_owned());
        port += 1;
        Ok(target(name, port))
    });
    assert!(matches!(selected, Ok(nodes) if nodes.len() == 8));
    assert_eq!(resolved, hosts);
}

#[test]
fn no_alias_substitution_duplicate_route_or_direct_downgrade() {
    let names = ["east".to_owned(), "west".to_owned()];
    for second in [
        Err("unavailable".into()),
        Ok(target("other", 444)),
        Ok(Target::Unix("/tmp/other.sock".into())),
        Ok(Target::Node {
            alias: "west".into(),
            endpoint: format!("{HOST}:444"),
            expected_node: "node-west".into(),
            route: NodeRoute::DirectOptIn,
        }),
        Ok(Target::Node {
            alias: "west".into(),
            endpoint: "127.0.0.1:7777".into(),
            expected_node: "node-west".into(),
            route: NodeRoute::OnionOnly,
        }),
        Ok(Target::Node {
            alias: "west".into(),
            endpoint: format!("{HOST}:444"),
            expected_node: "node-east".into(),
            route: NodeRoute::OnionOnly,
        }),
        Ok(Target::Node {
            alias: "west".into(),
            endpoint: format!("{}:443", HOST.to_ascii_uppercase()),
            expected_node: "node-west".into(),
            route: NodeRoute::OnionOnly,
        }),
    ] {
        let mut choices = [Ok(target("east", 443)), second].into_iter();
        assert!(targets(&names, |_| choices.next().ok_or("unselected")?).is_err());
    }
}
