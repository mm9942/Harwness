use super::*;
use crate::ImageFormat;
use crate::test_support::{TestResult, ctx};
mod note_suggestion;

fn presentation() -> TestResult<AssistantPresentationSnapshot> {
    Ok(AssistantPresentationSnapshot {
        instance: AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: NodeId::try_from_str("enrollment-hub").map_err(ctx("issuer"))?,
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("tenant").map_err(ctx("tenant"))?,
                    user_id: "member-7".to_owned(),
                },
                instance_id: AssistantInstanceId::parse("uia_75").map_err(ctx("instance"))?,
            },
            coordinator: CoordinatorRef {
                node: NodeId::try_from_str("coordinator").map_err(ctx("coordinator"))?,
                key_fingerprint: [2; 32],
                epoch: NonZeroU64::MIN,
            },
        },
        display_name: "Míra".to_owned(),
        description: None,
        avatar: None,
        definition: DefinitionRef {
            id: "personal-uia".to_owned(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"definition"),
        },
        config_revision: NonZeroU64::MIN,
        availability: AssistantAvailability::Available,
        last_verified_unix: NonZeroU64::MIN,
        capabilities: vec![
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
        ],
        unread_count: Some(0),
    })
}

#[test]
fn inbox_and_permissions_are_exact_and_read_acknowledgements_need_a_review() -> TestResult {
    use crate::test_support::missing;
    use harw_types::ItemId;

    let view = presentation()?;
    let request = AssistantPermissionsRequest {
        instance: view.instance.clone(),
        definition: view.definition.clone(),
        config_revision: view.config_revision,
    };
    let mut permissions = AssistantPermissionsReply {
        instance: view.instance.clone(),
        definition: view.definition.clone(),
        config_revision: view.config_revision,
        grant_revision: NonZeroU64::MIN,
        capabilities: view.capabilities.clone(),
        checked_at: jiff::Timestamp::UNIX_EPOCH,
        expires_at: jiff::Timestamp::MAX,
    };
    assert!(permissions.validate_for(&request).is_ok());
    permissions.expires_at = permissions.checked_at;
    assert!(permissions.validate_for(&request).is_err());
    permissions.expires_at = jiff::Timestamp::MAX;
    permissions
        .capabilities
        .push(AssistantCapability::Configure);
    assert!(permissions.validate_for(&request).is_err());
    permissions
        .capabilities
        .push(AssistantCapability::SendMessage);
    assert!(permissions.validate_for(&request).is_ok());
    permissions
        .capabilities
        .push(AssistantCapability::SendMessage);
    assert!(permissions.validate_for(&request).is_err());

    let mut request = AssistantInboxRequest {
        instance: view.instance.clone(),
        definition: view.definition.clone(),
        config_revision: view.config_revision,
        grant_revision: None,
        through: Some(ItemId::from_str("latest")),
    };
    assert!(request.validate().is_err());
    request.grant_revision = Some(NonZeroU64::MIN);
    let mut reply = AssistantInboxReply {
        instance: view.instance,
        definition: view.definition,
        config_revision: view.config_revision,
        grant_revision: NonZeroU64::MIN,
        unread_count: 0,
        latest_unread: None,
        initials: "M".into(),
        avatar_png: None,
        through: request.through.clone(),
        checked_at: jiff::Timestamp::UNIX_EPOCH,
        expires_at: jiff::Timestamp::MAX,
    };
    assert!(reply.validate_for(&request).is_ok());
    reply.expires_at = reply.checked_at;
    assert!(reply.validate_for(&request).is_err());
    reply.expires_at = jiff::Timestamp::MAX;
    reply.unread_count = 1;
    assert!(reply.validate_for(&request).is_err());
    let mut read = request.clone();
    read.through = None;
    read.grant_revision = None;
    reply.through = None;
    assert!(reply.validate_for(&read).is_err());
    reply.latest_unread = Some(ItemId::from_str("answer"));
    assert!(reply.validate_for(&read).is_ok());
    reply.latest_unread = Some(ItemId::from_str("invalid\n"));
    assert!(reply.validate_for(&read).is_err());
    reply.latest_unread = Some(ItemId::from_str("answer"));
    reply.unread_count = 0;
    assert!(reply.validate_for(&read).is_err());
    reply.latest_unread = None;
    reply.through = request.through.clone();
    reply.avatar_png = Some(b"https://example.org/track".to_vec());
    assert!(reply.validate_for(&request).is_err());
    reply.avatar_png = None;
    reply.through = Some(ItemId::from_str("older"));
    assert!(reply.validate_for(&request).is_err());
    reply.through = request.through.clone();
    reply.grant_revision = NonZeroU64::new(2).ok_or_else(missing("grant revision"))?;
    assert!(reply.validate_for(&request).is_err());
    Ok(())
}

#[test]
fn discovery_request_rejects_oversized_values_and_caller_identity() -> TestResult {
    let request: DiscoveryRequest = serde_json::from_str(r#"{"cursor":"_page-token","limit":1}"#)
        .map_err(ctx("decode discovery request"))?;
    assert_eq!(request.limit.get(), 1);
    assert_eq!(
        request.cursor.as_ref().map(DiscoveryCursor::as_str),
        Some("_page-token"),
    );
    assert_eq!(
        serde_json::to_value(request).map_err(ctx("encode discovery request"))?,
        serde_json::json!({"cursor":"_page-token","limit":1}),
    );
    for raw in [
        r#"{"limit":0}"#,
        r#"{"limit":65}"#,
        r#"{"cursor":"https://wrong"}"#,
        r#"{"tenant":"wrong"}"#,
        r#"{"user_id":"wrong"}"#,
    ] {
        assert!(serde_json::from_str::<DiscoveryRequest>(raw).is_err());
    }
    let too_long = serde_json::json!({"cursor":"x".repeat(MAX_CURSOR_BYTES + 1)});
    assert!(serde_json::from_value::<DiscoveryRequest>(too_long).is_err());
    assert!(serde_json::from_str::<AssistantInstanceId>(r#""a/b""#).is_err());
    Ok(())
}

#[test]
fn owner_work_reference_is_bounded_completed_metadata() -> TestResult {
    use harw_types::ItemId;
    use serde_json::json;

    let selected = presentation()?;
    let reference = AssistantOwnerWorkReference {
        version: AssistantOwnerWorkReference::VERSION,
        instance: selected.instance,
        config_revision: selected.config_revision,
        client_request_id: ItemId::from_str("request-42"),
        user_message: ItemId::from_str("user-42"),
        assistant_message: ItemId::from_str("assistant-42"),
        text_digest: ContentDigest::of(b"private original text"),
    };
    let encoded = reference
        .encode_document()
        .map_err(ctx("encode owner work reference"))?;
    let decoded = AssistantOwnerWorkReference::decode_document(&encoded)
        .map_err(ctx("decode owner work reference"))?;
    assert!(decoded == reference);
    let document: serde_json::Value =
        serde_json::from_slice(&encoded).map_err(ctx("document fields"))?;
    let expected_fields = [
        "version",
        "instance",
        "config_revision",
        "client_request_id",
        "user_message",
        "assistant_message",
        "text_digest",
    ];
    assert!(document.as_object().is_some_and(|fields| {
        fields.len() == expected_fields.len()
            && expected_fields
                .iter()
                .all(|field| fields.contains_key(*field))
    }));
    for (field, invalid) in [
        ("version", json!(2)),
        ("client_request_id", json!("bad/request")),
        ("assistant_message", json!("user-42")),
        ("task", json!("Do work")),
        ("text", json!("private original text")),
        ("proof", json!("token")),
    ] {
        let mut modified = document.clone();
        modified[field] = invalid;
        let bytes = serde_json::to_vec(&modified).map_err(ctx("encode invalid fixture"))?;
        assert!(AssistantOwnerWorkReference::decode_document(&bytes).is_err());
    }
    let mut oversized = encoded;
    oversized.resize(MAX_ASSISTANT_OWNER_WORK_REFERENCE_BYTES + 1, b' ');
    assert!(AssistantOwnerWorkReference::decode_document(&oversized).is_err());
    Ok(())
}

#[test]
fn verified_cycle_replay_retains_the_completed_attempt_after_reselection() -> TestResult {
    use harw_types::WorkId;

    let selected = presentation()?;
    let result = AssistantCycleResult {
        attempt_epoch: NonZeroU64::MIN,
        sequence: NonZeroU64::MIN,
        verified_criteria: std::num::NonZeroU32::MIN,
        requires_owner_acceptance: true,
    };
    let completed = AssistantJobStatusReply {
        instance: selected.instance,
        config_revision: selected.config_revision,
        trigger_id: WorkId::from_str("trigger"),
        work_id: WorkId::from_str("occurrence"),
        job_revision: 4,
        state: AssistantJobState::Completed,
        updated_at: jiff::Timestamp::UNIX_EPOCH,
        result: Some(result),
    };
    let mut replay = completed.clone();
    replay.instance.coordinator.epoch = NonZeroU64::MIN.saturating_add(1);
    assert!(replay.follows(&completed));
    replay.job_revision += 1;
    assert!(replay.follows(&completed));
    let current = AssistantJobStatusRequest {
        instance: replay.instance.clone(),
        config_revision: replay.config_revision,
        trigger_id: replay.trigger_id.clone(),
        work_id: replay.work_id.clone(),
    };
    assert!(replay.validate_for(&current).is_ok());
    let mut other = replay.clone();
    other.instance.key.instance_id = AssistantInstanceId::parse("uia_76").map_err(ctx("other"))?;
    assert!(other.validate_for(&current).is_err());
    assert!(!other.follows(&completed));

    // Individually valid counts cannot disagree for the same final checkpoint.
    replay.result = Some(AssistantCycleResult {
        verified_criteria: result.verified_criteria.saturating_add(1),
        ..result
    });
    assert!(replay.validate_for(&current).is_ok());
    assert!(!replay.follows(&completed));
    replay.result = Some(AssistantCycleResult {
        attempt_epoch: result.attempt_epoch.saturating_add(1),
        ..result
    });
    assert!(!replay.follows(&completed));
    replay.result = Some(AssistantCycleResult {
        sequence: result.sequence.saturating_add(1),
        ..result
    });
    assert!(!replay.follows(&completed));
    replay.result = None;
    assert!(!replay.follows(&completed));
    let legacy = AssistantJobStatusReply {
        result: None,
        ..completed.clone()
    };
    assert!(replay.follows(&legacy));
    replay.state = AssistantJobState::Running;
    assert!(!replay.follows(&legacy));
    assert!(!replay.follows(&completed));
    Ok(())
}

#[test]
fn presentation_uses_stable_identity_and_bounds_visible_fields() -> TestResult {
    let original = presentation()?;
    assert_eq!(original.validate(), Ok(()));
    let mut renamed = original.clone();
    renamed.display_name = "Alfred".to_owned();
    renamed.config_revision = NonZeroU64::MIN.saturating_add(1);
    assert!(original.instance.key == renamed.instance.key);
    renamed.instance.coordinator.epoch = NonZeroU64::MIN.saturating_add(1);
    assert!(original.instance.key == renamed.instance.key);
    assert!(original.instance != renamed.instance);

    let mut other_issuer = renamed.clone();
    other_issuer.instance.key.scope.issuer_key_fingerprint = [3; 32];
    assert!(renamed.instance.key != other_issuer.instance.key);
    renamed.display_name.push('\u{202e}');
    assert_eq!(renamed.validate(), Err(UiaProtocolError::Presentation));
    renamed.display_name = "界".repeat(MAX_DISPLAY_NAME_CHARS + 1);
    assert_eq!(renamed.validate(), Err(UiaProtocolError::Presentation));

    let mut invalid_avatar = original.clone();
    invalid_avatar.avatar = Some(
        MediaRef::new(
            ContentDigest::of(b"image"),
            ImageFormat::Png,
            1024,
            MAX_AVATAR_EDGE + 1,
            1,
        )
        .map_err(ctx("avatar media reference"))?,
    );
    assert_eq!(
        invalid_avatar.validate(),
        Err(UiaProtocolError::Presentation)
    );

    let mut observer = original;
    observer
        .capabilities
        .retain(|cap| *cap != AssistantCapability::ReadConversation);
    assert_eq!(observer.validate(), Err(UiaProtocolError::Capabilities));
    observer.unread_count = None;
    assert_eq!(observer.validate(), Ok(()));
    let mut oversized = serde_json::to_value(observer).map_err(ctx("encode presentation"))?;
    oversized["capabilities"] =
        serde_json::json!(vec![AssistantCapability::Discover; MAX_CAPABILITIES + 1]);
    assert!(serde_json::from_value::<AssistantPresentationSnapshot>(oversized).is_err());
    Ok(())
}

#[test]
fn discovery_page_requires_progress_with_unique_bounded_rows() -> TestResult {
    let cursor = DiscoveryCursor::try_from("existing".to_owned()).map_err(ctx("cursor"))?;
    let request = DiscoveryRequest {
        cursor: Some(cursor.clone()),
        limit: DiscoveryLimit::try_from(1).map_err(ctx("limit"))?,
    };
    let entry = presentation()?;
    let mut page = DiscoveryPage {
        entries: vec![entry.clone()],
        next: Some(cursor),
    };
    assert_eq!(page.validate_for(&request), Err(UiaProtocolError::Page));
    page.next = Some(DiscoveryCursor::try_from("next".to_owned()).map_err(ctx("next cursor"))?);
    assert_eq!(page.validate_for(&request), Ok(()));
    page.entries.clear();
    assert_eq!(page.validate_for(&request), Err(UiaProtocolError::Page));

    page.entries = vec![entry.clone(), entry.clone()];
    assert_eq!(page.validate(), Err(UiaProtocolError::Page));
    page.entries[1].instance.key.instance_id =
        AssistantInstanceId::parse("different-uia").map_err(ctx("second instance"))?;
    assert_eq!(page.validate(), Ok(()));
    assert_eq!(page.validate_for(&request), Err(UiaProtocolError::Page));
    let oversized = serde_json::json!({
        "entries": vec![entry; usize::from(MAX_DISCOVERY_LIMIT) + 1],
    });
    assert!(serde_json::from_value::<DiscoveryPage>(oversized).is_err());
    Ok(())
}

#[test]
fn history_part_counts_visible_utf8_bytes_and_cannot_carry_authority() -> TestResult {
    use harw_types::ItemId;

    let first = presentation()?;
    let request = AssistantHistoryPartRequest {
        instance_id: first.instance.key.instance_id.clone(),
        config_revision: first.config_revision,
        item_id: ItemId::from_str("reply-7"),
        role: AssistantHistoryRole::Assistant,
        offset: 16_381,
    };
    request.validate().map_err(ctx("UTF-8 offset"))?;
    let mut part = AssistantHistoryPart {
        instance: first.instance,
        config_revision: request.config_revision,
        item_id: request.item_id.clone(),
        role: request.role,
        offset: request.offset,
        text: "🌊".repeat(MAX_ASSISTANT_HISTORY_TEXT_BYTES / 4),
        has_more: true,
    };
    part.validate().map_err(ctx("full part"))?;
    assert!(part.matches(&request));
    let mut selector = request.clone();
    selector.offset += 1;
    assert!(!part.matches(&selector));
    selector = request.clone();
    selector.role = AssistantHistoryRole::User;
    assert!(!part.matches(&selector));
    for field in ["user_id", "session_id", "sequence", "grant_revision"] {
        let mut wire = serde_json::to_value(&request).map_err(ctx("request"))?;
        wire[field] = serde_json::json!(1);
        assert!(serde_json::from_value::<AssistantHistoryPartRequest>(wire).is_err());
    }
    let mut wire = serde_json::to_value(&part).map_err(ctx("part"))?;
    wire["submit_proof"] = serde_json::Value::Null;
    assert!(serde_json::from_value::<AssistantHistoryPart>(wire).is_err());
    part.text.push('!');
    assert!(part.validate().is_err());
    part.text = "Ende".to_owned();
    assert!(part.validate().is_err());
    part.has_more = false;
    part.validate().map_err(ctx("last fragment"))?;
    part.text.clear();
    assert!(part.validate().is_err());
    for invalid in [0, 16_380, 16 * 1024 * 1024, u32::MAX] {
        selector.offset = invalid;
        assert!(selector.validate().is_err());
    }
    Ok(())
}

#[test]
fn activity_targets_are_work_keys_even_when_the_trigger_has_a_display_name() -> TestResult {
    use harw_types::WorkId;
    let selected = presentation()?;
    let mut triggered = AssistantJobStatusRequest {
        instance: selected.instance.clone(),
        config_revision: selected.config_revision,
        trigger_id: WorkId::from_str("Weekly check"),
        work_id: WorkId::from_str("trigger-01"),
    };
    let mut driver = AssistantWorkDriverStatusRequest {
        version: AssistantWorkDriverStatusRequest::VERSION,
        instance: selected.instance,
        config_revision: selected.config_revision,
        work_id: WorkId::from_str("work-driver-02"),
        admission: ContentDigest::of(b"admission"),
    };
    assert!(triggered.validate().is_ok());
    assert!(driver.validate().is_ok());
    for id in [
        "wrong / work",
        "two words",
        "../work",
        r"a\b",
        ".",
        "..",
        "a\u{202e}b",
    ] {
        triggered.work_id = WorkId::from_str(id);
        driver.work_id = WorkId::from_str(id);
        assert!(triggered.validate().is_err());
        assert!(driver.validate().is_err());
    }
    Ok(())
}

#[test]
fn cycle_preview_binds_the_original_turn_and_the_full_approval_on_a_dedicated_carrier() -> TestResult
{
    use crate::{channel::ClientChannel, methods::*};
    use harw_types::{ItemId, WorkId};
    use std::num::NonZeroU32;
    let selected = presentation()?;
    let source = AssistantOwnerWorkReference {
        version: AssistantOwnerWorkReference::VERSION,
        instance: selected.instance.clone(),
        config_revision: selected.config_revision,
        client_request_id: ItemId::from_str("request-42"),
        user_message: ItemId::from_str("user-42"),
        assistant_message: ItemId::from_str("assistant-42"),
        text_digest: ContentDigest::of(b"original objective"),
    };
    let offer = AssistantCycleOffer {
        source: source.clone(),
        activity: AssistantJobStatusRequest {
            instance: selected.instance,
            config_revision: selected.config_revision,
            trigger_id: WorkId::from_str("weekly-review"),
            work_id: WorkId::from_str("trigger-01"),
        },
        approval_digest: ContentDigest::of(b"reviewed"),
        due_at: jiff::Timestamp::UNIX_EPOCH,
        expires_at: jiff::Timestamp::MAX,
        token_budget: NonZeroU64::MIN,
        read_targets: NonZeroU32::MIN,
        checks: NonZeroU32::MIN,
    };
    offer.validate_for(&source).map_err(ctx("source"))?;
    let preview = AssistantCyclePreview {
        offer: offer.clone(),
        proof: ContentDigest::of(b"challenge"),
    };
    let mut reply = AssistantCycleStartReply {
        offer,
        state: AssistantCycleStartState::Admitted,
    };
    reply.validate_for(&preview).map_err(ctx("admission"))?;
    let mut altered = source;
    altered.text_digest = ContentDigest::of(b"another objective");
    assert!(reply.offer.validate_for(&altered).is_err());
    reply.offer.approval_digest = ContentDigest::of(b"changed");
    assert!(reply.validate_for(&preview).is_err());
    reply.offer.expires_at = reply.offer.due_at;
    assert!(reply.offer.validate().is_err());
    let mut wire = serde_json::to_value(&preview).map_err(ctx("preview"))?;
    wire["offer"]["workspace"] = serde_json::json!("/untrusted");
    assert!(serde_json::from_value::<AssistantCyclePreview>(wire).is_err());
    for name in [METHOD_ASSISTANT_CYCLE_PREVIEW, METHOD_ASSISTANT_CYCLE_START] {
        assert!(ClientChannel::Assistant.session_method_allowed(name));
        for other in [
            ClientChannel::Session,
            ClientChannel::Files,
            ClientChannel::Dod,
        ] {
            assert!(!other.session_method_allowed(name));
        }
    }
    Ok(())
}

fn persona_read() -> TestResult<(
    AssistantPersonaRevisionRequest,
    AssistantPersonaRevisionReply,
)> {
    let selected = presentation()?;
    let request = AssistantPersonaRevisionRequest {
        instance: selected.instance.clone(),
        config_revision: selected.config_revision,
        definition: selected.definition.clone(),
    };
    let reply = AssistantPersonaRevisionReply {
        instance: selected.instance,
        config_revision: selected.config_revision,
        definition: selected.definition,
        display_name: selected.display_name,
        persona_revision: 0,
    };
    Ok((request, reply))
}

#[test]
fn persona_revision_wire_carries_only_the_exact_selection_name_and_revision() -> TestResult {
    use crate::channel::MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES;
    use serde_json::json;

    let (request, mut reply) = persona_read()?;
    let query = serde_json::to_value(&request).map_err(ctx("encode persona request"))?;
    assert_eq!(
        query,
        json!({
            "instance": request.instance,
            "config_revision": request.config_revision,
            "definition": request.definition,
        })
    );
    let decoded: AssistantPersonaRevisionRequest =
        serde_json::from_value(query.clone()).map_err(ctx("decode persona request"))?;
    assert!(decoded == request);
    assert_eq!(decoded.validate(), Ok(()));
    for field in ["version", "display_name", "persona_revision", "owner"] {
        let mut extra = query.clone();
        extra[field] = json!(1);
        assert!(serde_json::from_value::<AssistantPersonaRevisionRequest>(extra).is_err());
    }
    let mut invalid = query.clone();
    invalid["config_revision"] = json!(0);
    assert!(serde_json::from_value::<AssistantPersonaRevisionRequest>(invalid).is_err());

    for revision in [0, 7, u64::MAX] {
        reply.persona_revision = revision;
        let mut expected = query.clone();
        expected["display_name"] = json!("Míra");
        expected["persona_revision"] = json!(revision);
        let wire = serde_json::to_value(&reply).map_err(ctx("encode persona reply"))?;
        assert_eq!(wire, expected);
        let decoded: AssistantPersonaRevisionReply =
            serde_json::from_value(wire).map_err(ctx("decode persona reply"))?;
        assert!(decoded == reply);
        assert_eq!(decoded.validate_for(&request), Ok(()));
        expected["instructions"] = json!("private");
        assert!(serde_json::from_value::<AssistantPersonaRevisionReply>(expected).is_err());
    }
    reply.display_name = "🦊".repeat(MAX_DISPLAY_NAME_CHARS);
    assert_eq!(reply.validate_for(&request), Ok(()));
    let bytes = serde_json::to_vec(&reply).map_err(ctx("encode bounded persona reply"))?;
    assert!(bytes.len() <= MAX_ASSISTANT_PRESENTATION_MESSAGE_BYTES);
    Ok(())
}

#[test]
fn persona_revision_rejects_rebinding_and_unsafe_names() -> TestResult {
    use crate::test_support::missing;
    use serde_json::json;

    let (mut request, mut reply) = persona_read()?;
    for (field, replacement) in [
        ("/instance/key/instance_id", json!("uia_76")),
        ("/instance/key/scope/user_id", json!("other")),
        ("/instance/key/scope/tenant", json!("other-tenant")),
        (
            "/instance/key/scope/issuer_key_fingerprint",
            json!(vec![3; 32]),
        ),
        ("/instance/coordinator/epoch", json!(2)),
        ("/instance/coordinator/key_fingerprint", json!(vec![4; 32])),
        ("/config_revision", json!(2)),
        ("/definition/id", json!("other")),
        ("/definition/revision", json!(2)),
        ("/definition/digest", json!(ContentDigest::of(b"changed"))),
        ("/display_name", json!("\u{200d}")),
        ("/display_name", json!("Míra\u{202e}")),
        (
            "/display_name",
            json!("界".repeat(MAX_DISPLAY_NAME_CHARS + 1)),
        ),
    ] {
        let mut wire = serde_json::to_value(&reply).map_err(ctx("encode persona reply"))?;
        *wire.pointer_mut(field).ok_or_else(missing(field))? = replacement;
        let changed: AssistantPersonaRevisionReply =
            serde_json::from_value(wire).map_err(ctx("decode changed persona reply"))?;
        assert!(changed.validate_for(&request).is_err(), "{field}");
    }

    // Equality alone cannot validate a malformed request echoed by the peer.
    request.instance.coordinator.key_fingerprint = [0; 32];
    reply.instance = request.instance.clone();
    assert_eq!(
        reply.validate_for(&request),
        Err(UiaProtocolError::Coordinator)
    );
    request.instance = presentation()?.instance;
    request.definition.id.clear();
    assert_eq!(request.validate(), Err(UiaProtocolError::Presentation));
    Ok(())
}

#[test]
fn persona_revision_is_a_separate_grant_from_presentation() -> TestResult {
    use serde_json::json;

    let capability = AssistantCapability::ReadPersonaRevision;
    assert_eq!(
        serde_json::to_value(capability).map_err(ctx("encode persona permission"))?,
        json!("read_persona_revision")
    );
    let selected = presentation()?;
    let wire = serde_json::to_value(&selected).map_err(ctx("encode legacy presentation"))?;
    assert_eq!(
        wire["capabilities"],
        json!(["discover", "read_conversation"])
    );
    assert!(wire.get("persona_revision").is_none());
    let restored: AssistantPresentationSnapshot =
        serde_json::from_value(wire).map_err(ctx("decode legacy presentation"))?;
    assert!(!restored.capabilities.contains(&capability));
    assert_eq!(restored.validate(), Ok(()));
    Ok(())
}
