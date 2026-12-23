use harw_knowledge::{
    AgentId, KnowledgeStore, VisibilityScope,
    kanban::board::{
        Board, BoardId, CardId, CardRecord, CardState, Lane, LaneId, LaneKind, lock_board,
        save_board, save_card,
    },
};
use harw_protocol::Cursor;

use super::*;
use crate::test_support::{TestResult, ctx, some_or};

#[test]
fn explicit_operator_board_has_only_counts_and_a_grant_specific_revision() -> TestResult {
    let dir = tempfile::tempdir().map_err(ctx("fixture"))?;
    let home = dir.path().join("home");
    let project = dir.path().join("work");
    std::fs::create_dir_all(project.join(".git")).map_err(ctx("project"))?;
    let profile = harw_home::active_profile_name(&home);
    let path = harw_home::profile_dir(&home, &profile).map_err(ctx("profile"))?;
    std::fs::create_dir_all(&path).map_err(ctx("profile directory"))?;
    harw_home::trust::trust_project(&home, &project).map_err(ctx("trust"))?;
    let store = KnowledgeStore::new(&harw_home::knowledge_dir(&path));
    let lane = LaneId::new("todo");
    let board = Board {
        id: BoardId::new("test-board"),
        name: "secret-board".into(),
        visibility: VisibilityScope::OperatorOnly,
        lanes: vec![lane.clone()],
    };
    let lanes = [Lane {
        id: lane.clone(),
        board_id: board.id.clone(),
        kind: LaneKind::Status(CardState::Todo),
        bound_worker: None,
    }];
    save_board(&store, &board, &lanes).map_err(ctx("board"))?;
    let mut card = CardRecord {
        id: CardId::new("card-1"),
        lane_id: lane,
        title: "secret-title".into(),
        body: "secret-body".into(),
        work_id: None,
        parents: vec![],
        tags: vec![],
        visibility: VisibilityScope::OperatorOnly,
    };
    let author = AgentId::new("author");
    {
        let _lock = lock_board(&store, &board.id).map_err(ctx("board lock"))?;
        save_card(&store, &board.id, &card, &author, Timestamp::now()).map_err(ctx("card"))?;
    }
    let selection = Selection {
        goal: None,
        plan: None,
        board: Some("test-board".into()),
    };
    let read = |key| with_selection(&home, &profile, &project, None, &selection, &key, Ok);
    let rows = read([1; 32]).map_err(ctx("rows"))?;
    let second = read([2; 32]).map_err(ctx("aliases"))?;
    assert_eq!(rows.digest, second.digest);
    let row = some_or(rows.kanban.as_ref(), "status")?;
    let other = some_or(second.kanban.as_ref(), "new grant")?;
    assert_ne!(row.id, other.id);
    assert_ne!(row.revision, other.revision);
    assert_eq!((row.total, row.completed, row.blocked), (1, None, None));
    let tenant = TenantId::try_from_str("tenant").map_err(ctx("tenant"))?;
    assert!(
        with_selection(
            &home,
            &profile,
            &project,
            Some(&tenant),
            &selection,
            &[1; 32],
            Ok
        )
        .is_err()
    );
    let grant = Grant {
        session_id: SessionId::parse("test-session").map_err(ctx("session"))?,
        workspace: project.clone(),
        selection: selection.clone(),
        digest: rows.digest.clone(),
        alias_key: [1; 32],
        host_epoch: 1,
        expires_at: Timestamp::from_second(Timestamp::now().as_second() + 50)
            .map_err(ctx("expiry"))?,
    };
    let bind = PlanStatusRequest {
        session_id: grant.session_id.clone(),
        head: Cursor::default(),
        expected_binding: None,
    };
    let reply = grant
        .reply(&bind, rows, "owner/attachment-1")
        .map_err(ctx("bind"))?;
    assert!(reply.kanban.is_none());
    let inspect = reply.inspection(&bind).map_err(ctx("inspection"))?;
    let value = grant
        .reply(
            &inspect,
            read([1; 32]).map_err(ctx("read"))?,
            "owner/attachment-1",
        )
        .map_err(ctx("projection"))?;
    let wire = serde_json::to_string(&value).map_err(ctx("wire"))?;
    assert!(!wire.contains("test-board") && !wire.contains("secret-") && !wire.contains("card-1"));
    assert!(
        grant
            .reply(
                &inspect,
                read([1; 32]).map_err(ctx("read"))?,
                "owner/attachment-2"
            )
            .is_err()
    );
    card.title = "changed".into();
    save_card(&store, &board.id, &card, &author, Timestamp::now()).map_err(ctx("change"))?;
    assert!(
        grant
            .reply(
                &inspect,
                read([1; 32]).map_err(ctx("changed"))?,
                "owner/attachment-1"
            )
            .is_err()
    );
    card.visibility = VisibilityScope::SelfOnly;
    save_card(&store, &board.id, &card, &author, Timestamp::now()).map_err(ctx("hidden"))?;
    assert!(read([1; 32]).is_err());
    Ok(())
}

#[test]
fn an_isolated_project_shows_no_board_of_the_profile() -> TestResult {
    use crate::runtime_entry::memory_fixture::World;

    let world = World::new()?;
    let garden = world.isolated("garden")?;
    let shop = world.folder("shop")?;
    std::fs::create_dir(shop.join(".git")).map_err(ctx("project marker"))?;
    let store = KnowledgeStore::new(&harw_home::knowledge_dir(&world.profile_dir()));
    let lane = LaneId::new("todo");
    let board = Board {
        id: BoardId::new("test-board"),
        name: "board".into(),
        visibility: VisibilityScope::OperatorOnly,
        lanes: vec![lane.clone()],
    };
    let lanes = [Lane {
        id: lane.clone(),
        board_id: board.id.clone(),
        kind: LaneKind::Status(CardState::Todo),
        bound_worker: None,
    }];
    save_board(&store, &board, &lanes).map_err(ctx("board"))?;
    let card = CardRecord {
        id: CardId::new("card-1"),
        lane_id: lane,
        title: "title".into(),
        body: String::new(),
        work_id: None,
        parents: vec![],
        tags: vec![],
        visibility: VisibilityScope::OperatorOnly,
    };
    {
        let _lock = lock_board(&store, &board.id).map_err(ctx("board lock"))?;
        save_card(
            &store,
            &board.id,
            &card,
            &AgentId::new("author"),
            Timestamp::now(),
        )
        .map_err(ctx("card"))?;
    }
    let selection = Selection {
        goal: None,
        plan: None,
        board: Some("test-board".into()),
    };
    // Both folders are trusted, so only the memory of the project differs.
    for folder in [&garden, &shop] {
        harw_home::trust::trust_project(&world.home, folder).map_err(ctx("trust"))?;
    }
    let read = |folder: &std::path::Path| {
        with_selection(
            &world.home,
            "default",
            folder,
            None,
            &selection,
            &[1; 32],
            Ok,
        )
    };
    assert!(matches!(read(&garden), Err(PortError::Revoked)));
    assert!(read(&shop).is_ok());
    Ok(())
}
