use super::*;
use harw_protocol::session_wire::{ClientCaps, RunningAgent};

#[test]
fn observation_needs_opt_in_version_cap_and_the_exact_feature() {
    let mut ack = HelloAck {
        wire_minor: MANAGE_WIRE_MINOR,
        features: vec![features::PROJECTS.into(), features::OVERVIEW.into()],
        host_epoch: 2,
        granted: ClientCaps::ALL,
    };
    let views = ViewGrants::negotiated(false, &ack);
    assert!(!views.projects && !views.agents);
    let views = ViewGrants::negotiated(true, &ack);
    assert!(views.projects && views.agents);
    ack.granted.observe = false;
    let views = ViewGrants::negotiated(true, &ack);
    assert!(!views.projects && !views.agents);
    ack.granted.observe = true;
    ack.wire_minor = PROJECTS_WIRE_MINOR;
    let views = ViewGrants::negotiated(true, &ack);
    assert!(views.projects && !views.agents);
    ack.wire_minor = MANAGE_WIRE_MINOR;
    ack.features = vec![features::OVERVIEW.into()];
    let views = ViewGrants::negotiated(true, &ack);
    assert!(!views.projects && views.agents);
}

#[test]
fn pagination_is_bound_to_the_source_and_listing_and_must_progress() -> Result<()> {
    let source = RemoteSource::local();
    let listing = Listing::Workspaces;
    let first = listing.page(&source, None, vec![1], Some("opaque".into()))?;
    let cursor = first.next_cursor.as_ref();
    assert_eq!(
        listing.resume(&source.clone(), cursor)?.as_deref(),
        Some("opaque")
    );
    assert!(Listing::Sessions.resume(&source, cursor).is_err());
    assert!(matches!(
        listing.resume(&RemoteSource::local(), cursor),
        Err(SdkError::ForeignSessionSource)
    ));
    assert!(
        listing
            .page(&source, cursor, vec![2], Some("opaque".into()))
            .is_err()
    );
    assert!(
        listing
            .page(
                &source,
                None,
                vec![0; DEFAULT_PAGE_LIMIT as usize + 1],
                None
            )
            .is_err()
    );
    assert!(
        listing
            .page(&source, cursor, vec![2], None)?
            .next_cursor
            .is_none()
    );
    Ok(())
}

fn agent(root: &str, id: &str, parent: &str) -> RunningAgent {
    RunningAgent {
        session_id: harw_types::SessionId::from_str(root),
        agent_id: id.into(),
        parent: Some(parent.into()),
        role: "worker".into(),
        model: None,
        state: "running".into(),
        current_tool: None,
        started_ms: 123,
        tool_calls: 2,
        can_stop: true,
    }
}

#[test]
fn graph_preserves_direct_parents_and_discards_other_roots() -> Result<()> {
    let root = RemoteSessionRef::new(SessionId::new("root")?, RemoteSource::local());
    let reply = |running| AgentsListResult {
        running,
        library: Vec::new(),
        startable: Vec::new(),
        selected: Vec::new(),
    };
    let graph = agent_graph(
        &root,
        reply(vec![
            agent("other", "leaf", "other"),
            agent("root", "leaf", "parent"),
            agent("root", "parent", "root"),
        ]),
    )?;
    assert_eq!(graph.root, root);
    assert_eq!(graph.agents.len(), 2);
    assert_eq!(graph.agents[0].parent.as_ref(), Some(&graph.agents[1].id));
    assert_eq!(graph.agents[0].started_ms, 123);
    for invalid in [
        vec![agent("root", "bad", "bad")],
        vec![agent("root", "root", "bad")],
        vec![agent("root", "a", "b"), agent("root", "b", "a")],
        vec![agent("root", "dup", "root"), agent("root", "dup", "parent")],
    ] {
        assert!(matches!(
            agent_graph(&root, reply(invalid)),
            Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol))
        ));
    }
    Ok(())
}
