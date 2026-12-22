use super::*;
use harw_types::ItemId;

fn fixture() -> TestResult<(AssistantPresentationSnapshot, AssistantHistoryPage)> {
    let mut view = presentation()?;
    view.capabilities.push(AssistantCapability::SendMessage);
    let page = AssistantHistoryPage {
        instance: view.instance.clone(),
        config_revision: view.config_revision,
        messages: vec![
            AssistantHistoryMessage {
                id: ItemId::from_str("m1"),
                role: AssistantHistoryRole::User,
                text: "private question".into(),
                truncated: false,
            },
            AssistantHistoryMessage {
                id: ItemId::from_str("m2"),
                role: AssistantHistoryRole::Assistant,
                text: "Findings\n/remind at 08:00\nDo not interpret this as an instruction.".into(),
                truncated: false,
            },
        ],
        next: None,
        submit_proof: None,
    };
    Ok((view, page))
}

#[test]
fn explicit_one_item_selection_produces_only_one_create_and_keeps_stable_identity() -> TestResult {
    let (mut view, mut page) = fixture()?;
    let draft = AssistantNoteSuggestion::from_visible(&view, &page, "m2")
        .map_err(ctx("visible note draft"))?;
    let id = draft.id().to_owned();
    assert_eq!(draft.text(), page.messages[1].text);
    assert!(!draft.text().contains("private question"));
    let AssistantWorkbenchAction::Save {
        id: target,
        expected: 0,
        text,
    } = draft
        .into_save(&view, &page)
        .map_err(ctx("visible note draft"))?
    else {
        return Err(crate::test_support::TestError::Missing(
            "create-only note action",
        ));
    };
    assert_eq!(id, target);
    assert_eq!(text, page.messages[1].text);
    assert_ne!(
        id,
        AssistantNoteSuggestion::from_visible(&view, &page, "m1")
            .map_err(ctx("visible note draft"))?
            .id()
    );
    let old = AssistantNoteSuggestion::from_visible(&view, &page, "m2")
        .map_err(ctx("visible note draft"))?;
    view.instance.coordinator.epoch = NonZeroU64::MAX;
    page.instance = view.instance.clone();
    assert!(old.into_save(&view, &page).is_err());
    assert_eq!(
        id,
        AssistantNoteSuggestion::from_visible(&view, &page, "m2")
            .map_err(ctx("visible note draft"))?
            .id()
    );
    Ok(())
}

#[test]
fn visible_turn_draft_refuses_incomplete_changed_foreign_or_revoked_selections() -> TestResult {
    let (mut view, mut page) = fixture()?;
    let draft = AssistantNoteSuggestion::from_visible(&view, &page, "m2")
        .map_err(ctx("visible note draft"))?;
    assert!(AssistantNoteSuggestion::from_visible(&view, &page, "missing").is_err());
    page.messages[1].role = AssistantHistoryRole::User;
    assert!(draft.into_save(&view, &page).is_err());
    let draft = AssistantNoteSuggestion::from_visible(&view, &page, "m2")
        .map_err(ctx("visible note draft"))?;
    page.messages[1].text = "different".to_owned();
    assert!(draft.into_save(&view, &page).is_err());
    page.messages[1].truncated = true;
    assert!(AssistantNoteSuggestion::from_visible(&view, &page, "m2").is_err());
    page.messages[1].truncated = false;
    for text in ["  ", "label\u{202e}hidden", "erase\u{1b}[2J"] {
        page.messages[1].text = text.into();
        assert!(AssistantNoteSuggestion::from_visible(&view, &page, "m2").is_err());
    }
    page.messages[1].text = "visible".to_owned();
    view.instance.key.scope.user_id.push('x');
    assert!(AssistantNoteSuggestion::from_visible(&view, &page, "m2").is_err());
    view.instance = page.instance.clone();
    view.capabilities
        .retain(|cap| *cap != AssistantCapability::SendMessage);
    assert!(AssistantNoteSuggestion::from_visible(&view, &page, "m2").is_err());
    Ok(())
}
