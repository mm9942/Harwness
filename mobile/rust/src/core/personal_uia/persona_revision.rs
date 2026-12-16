//! A foreground Persona read has its own authorization and never takes the chat carrier.

use harw_protocol::uia::{AssistantPersonaRevisionReply, AssistantPersonaRevisionRequest};

use super::{Duration, MobileError, MobilePersonalUiaVisit, PersonalUiaLane, unavailable};

pub(super) async fn read(visit: &MobilePersonalUiaVisit) -> Result<u64, MobileError> {
    let selected = AssistantPersonaRevisionRequest {
        instance: visit.reader.expected.clone(),
        config_revision: visit.config_revision,
        definition: visit.definition.clone(),
    };
    let request = selected.clone();
    let (reply, _slot) = visit
        .reader
        .run_exclusive(
            PersonalUiaLane::Activity,
            Duration::from_secs(45),
            move |reader, deadline, cancellation| async move {
                let connection = reader
                    .carrier(reader.shared.dialer.connect_assistant_persona_revision(
                        &reader.route,
                        &reader.profile,
                        &reader.local,
                        reader.link.backend.managed_rollover(),
                        deadline,
                        &cancellation,
                    ))
                    .await?;
                let expected_epoch = request.instance.coordinator.epoch.get();
                if !reader.current() || reader.link.backend.host_epoch() != expected_epoch {
                    return Err(MobileError::Disconnected);
                }
                if connection.coordinator_epoch() != expected_epoch {
                    return Err(unavailable());
                }
                connection
                    .persona_revision(request, &cancellation)
                    .await
                    .map_err(|_| unavailable())
            },
        )
        .await?;

    // The visit can be retired between the runtime's reply and UniFFI taking
    // delivery. Its immutable selection also includes the name shown to the user.
    if !visit.reader.current()
        || visit.reader.link.backend.host_epoch() != selected.instance.coordinator.epoch.get()
    {
        return Err(MobileError::Disconnected);
    }
    checked_revision(&selected, &visit.presentation.display_name, &reply)
}

fn checked_revision(
    selected: &AssistantPersonaRevisionRequest,
    displayed_name: &str,
    reply: &AssistantPersonaRevisionReply,
) -> Result<u64, MobileError> {
    reply.validate_for(selected).map_err(|_| unavailable())?;
    if reply.display_name != displayed_name {
        return Err(unavailable());
    }
    Ok(reply.persona_revision)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use harw_protocol::uia::AssistantInstanceId;
    use harw_types::ContentDigest;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn selected() -> TestResult<AssistantPersonaRevisionRequest> {
        Ok(serde_json::from_value(serde_json::json!({
            "instance": {
                "key": {
                    "scope": {
                        "issuer": "gateway", "issuer_key_fingerprint": vec![1; 32],
                        "tenant": "tenant", "user_id": "owner"
                    },
                    "instance_id": "alpha"
                },
                "coordinator": { "node": "gateway", "key_fingerprint": vec![1; 32], "epoch": 5 }
            },
            "config_revision": 7,
            "definition": { "id": "fixture", "revision": 3, "digest": "ab".repeat(32) }
        }))?)
    }

    fn reply(selected: &AssistantPersonaRevisionRequest) -> AssistantPersonaRevisionReply {
        AssistantPersonaRevisionReply {
            instance: selected.instance.clone(),
            config_revision: selected.config_revision,
            definition: selected.definition.clone(),
            display_name: "Ari".into(),
            persona_revision: 0,
        }
    }

    #[test]
    fn only_the_displayed_name_can_return_the_exact_unsigned_revision() -> TestResult {
        let selection = selected()?;
        let mut current = reply(&selection);
        assert_eq!(checked_revision(&selection, "Ari", &current)?, 0);
        current.display_name = "Lin".into();
        current.persona_revision = 1;
        assert!(matches!(
            checked_revision(&selection, "Ari", &current),
            Err(MobileError::Denied { .. })
        ));
        assert_eq!(checked_revision(&selection, "Lin", &current)?, 1);
        current.display_name = "Ari".into();
        current.persona_revision = u64::MAX;
        assert!(checked_revision(&selection, "Lin", &current).is_err());
        assert_eq!(checked_revision(&selection, "Ari", &current)?, u64::MAX);
        Ok(())
    }

    #[test]
    fn equal_names_cannot_substitute_another_visit_binding() -> TestResult {
        let selection = selected()?;
        let mut sibling = reply(&selection);
        sibling.instance.key.instance_id = AssistantInstanceId::parse("beta")?;
        let mut foreign = reply(&selection);
        foreign.instance.key.scope.user_id = "other".into();
        let mut repinned = reply(&selection);
        repinned.instance.coordinator.key_fingerprint = [2; 32];
        let mut restarted = reply(&selection);
        restarted.instance.coordinator.epoch = NonZeroU64::new(6).ok_or("epoch")?;
        let mut replaced = reply(&selection);
        replaced.definition.digest = ContentDigest::of(b"other definition");
        let mut stale = reply(&selection);
        stale.config_revision = NonZeroU64::MIN;
        for invalid in [sibling, foreign, repinned, restarted, replaced, stale] {
            assert!(matches!(
                checked_revision(&selection, "Ari", &invalid),
                Err(MobileError::Denied { .. })
            ));
        }
        Ok(())
    }
}
