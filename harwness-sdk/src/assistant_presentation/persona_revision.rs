//! An independently authorized read for one selected personal assistant.

use std::time::Duration;

use harw_protocol::uia::AssistantPersonaRevisionRequest;
use harw_session_remote::ConnectCancellation;

use super::AssistantPresentationClient;
use crate::{
    AssistantPersonaRevisionReply, AssistantPresentationSnapshot, PersonalUiaSelection,
    RemoteCallErrorKind, RemoteConnectError, SdkError,
};

impl AssistantPresentationClient {
    /// Read the effective Persona name and revision on a dedicated visit.
    /// The coordinator must grant both Discover and ReadPersonaRevision to
    /// this device. Revision zero identifies the installed Persona.
    ///
    /// This read leaves the current selection unchanged. On
    /// [`RemoteCallErrorKind::AssistantNameChanged`], fetch a fresh authorized
    /// presentation and explicitly select it before requesting the revision again.
    ///
    /// # Errors
    /// Refuses missing or stale selections, changed pins or epochs, unsupported
    /// peers, missing authorization and replies for a different presentation.
    pub async fn persona_revision(
        &self,
        selection: &PersonalUiaSelection,
    ) -> crate::Result<AssistantPersonaRevisionReply> {
        let selected = selection
            .presentation()
            .ok_or_else(|| SdkError::invalid("assistant", "no selected Assistant"))?;
        self.validate_target(&selected.instance)?;
        let cancellation = ConnectCancellation::new();
        let _stop = cancellation.clone().drop_guard();
        let channel = match &self.managed {
            Some(owner) => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(240);
                Box::pin(owner.connect_assistant_persona_revision(deadline, &cancellation))
                    .await
                    .map_err(SdkError::from_rollover)?
            }
            None => {
                let connector = self.context.onion_connector().await?;
                Box::pin(
                    connector.connect_assistant_persona_revision(&self.profile.0, &cancellation),
                )
                .await
                .map_err(RemoteConnectError::from_remote)?
            }
        };
        let request = revision_request(selected, channel.coordinator_epoch())?;
        let reply = channel
            .persona_revision(request.clone(), &cancellation)
            .await
            .map_err(|error| SdkError::RemoteCall(RemoteCallErrorKind::from_port(error)))?;
        checked_reply(&request, &selected.display_name, reply)
    }
}

fn revision_request(
    selected: &AssistantPresentationSnapshot,
    epoch: u64,
) -> crate::Result<AssistantPersonaRevisionRequest> {
    if selected.instance.coordinator.epoch.get() != epoch {
        return Err(SdkError::RemoteCall(
            RemoteCallErrorKind::AssistantCoordinatorChanged,
        ));
    }
    Ok(AssistantPersonaRevisionRequest {
        instance: selected.instance.clone(),
        config_revision: selected.config_revision,
        definition: selected.definition.clone(),
    })
}

fn checked_reply(
    request: &AssistantPersonaRevisionRequest,
    selected_name: &str,
    reply: AssistantPersonaRevisionReply,
) -> crate::Result<AssistantPersonaRevisionReply> {
    reply
        .validate_for(request)
        .map_err(|_| SdkError::RemoteCall(RemoteCallErrorKind::Protocol))?;
    if reply.display_name != selected_name {
        return Err(SdkError::RemoteCall(
            RemoteCallErrorKind::AssistantNameChanged,
        ));
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use serde_json::json;

    use super::*;
    use crate::{AssistantInstanceId, PersonalUiaUpdate};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn presentation() -> TestResult<AssistantPresentationSnapshot> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {
                        "issuer": "issuer",
                        "issuer_key_fingerprint": vec![1u8; 32],
                        "tenant": "tenant",
                        "user_id": "owner",
                    },
                    "instance_id": "assistant-a",
                },
                "coordinator": {
                    "node": "coordinator",
                    "key_fingerprint": vec![2u8; 32],
                    "epoch": 1,
                },
            },
            "display_name": "Ari",
            "definition": {"id": "assistant", "revision": 3, "digest": "ab".repeat(32)},
            "config_revision": 7,
            "availability": "available",
            "last_verified_unix": 1,
            "capabilities": ["discover"],
        }))?)
    }

    fn reply(
        selected: &AssistantPresentationSnapshot,
        persona_revision: u64,
    ) -> AssistantPersonaRevisionReply {
        AssistantPersonaRevisionReply {
            instance: selected.instance.clone(),
            config_revision: selected.config_revision,
            definition: selected.definition.clone(),
            display_name: selected.display_name.clone(),
            persona_revision,
        }
    }

    #[test]
    fn rename_and_restore_require_fresh_selection_at_the_same_configuration() -> TestResult {
        let mut selection = PersonalUiaSelection::default();
        let base = presentation()?;
        selection.select(base.clone())?;
        let request = revision_request(&base, 1)?;
        let installed = checked_reply(&request, &base.display_name, reply(&base, 0))?;
        assert_eq!(installed.persona_revision, 0);

        let mut renamed = base.clone();
        renamed.display_name = "Lin".into();
        let changed = reply(&renamed, 1);
        assert!(matches!(
            checked_reply(&request, &base.display_name, changed.clone()),
            Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantNameChanged
            ))
        ));
        let ticket = selection.begin_refresh().ok_or("refresh")?;
        assert_eq!(
            selection.refresh(ticket, renamed.clone())?,
            PersonalUiaUpdate::ConflictingRevision
        );
        assert!(selection.presentation() == Some(&base));
        selection.select(renamed.clone())?;
        let selected = selection.presentation().ok_or("renamed")?;
        let read = checked_reply(
            &revision_request(selected, 1)?,
            &selected.display_name,
            changed,
        )?;
        assert_eq!(read.persona_revision, 1);
        assert!(matches!(
            revision_request(selected, 2),
            Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantCoordinatorChanged
            ))
        ));

        renamed.instance.coordinator.epoch = NonZeroU64::new(2).ok_or("epoch")?;
        let ticket = selection.begin_refresh().ok_or("reauthorization")?;
        assert_eq!(
            selection.apply_reauthorization(ticket, renamed.clone())?,
            PersonalUiaUpdate::Applied
        );
        let selected = selection.presentation().ok_or("restarted")?;
        let request = revision_request(selected, 2)?;
        let current = checked_reply(&request, &selected.display_name, reply(selected, 1))?;
        assert_eq!(current.persona_revision, 1);
        let mut restored = renamed;
        restored.display_name = base.display_name;
        assert!(matches!(
            checked_reply(&request, &selected.display_name, reply(&restored, 2)),
            Err(SdkError::RemoteCall(
                RemoteCallErrorKind::AssistantNameChanged
            ))
        ));
        selection.select(restored)?;
        let selected = selection.presentation().ok_or("restored")?;
        let request = revision_request(selected, 2)?;
        for revision in [2, 3] {
            let current =
                checked_reply(&request, &selected.display_name, reply(selected, revision))?;
            assert_eq!(current.persona_revision, revision);
            assert_eq!(current.config_revision.get(), 7);
            assert_eq!(current.definition.revision.get(), 3);
        }
        Ok(())
    }

    #[test]
    fn same_display_name_cannot_substitute_another_binding() -> TestResult {
        let selected = presentation()?;
        let request = revision_request(&selected, 1)?;
        let mut other = reply(&selected, 1);
        other.instance.key.instance_id = AssistantInstanceId::parse("assistant-b")?;
        let mut stale = reply(&selected, 1);
        stale.config_revision = NonZeroU64::MIN;
        let mut replaced = reply(&selected, 1);
        replaced.definition.digest = harw_types::ContentDigest::of(b"other definition");
        let mut restarted = reply(&selected, 1);
        restarted.instance.coordinator.epoch = NonZeroU64::new(2).ok_or("epoch")?;
        for invalid in [other, stale, replaced, restarted] {
            assert!(matches!(
                checked_reply(&request, &selected.display_name, invalid),
                Err(SdkError::RemoteCall(RemoteCallErrorKind::Protocol))
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn read_requires_selection_and_pin_and_leaves_refresh_pending() -> TestResult {
        struct OfflineSigner;
        impl crate::NodeSigner for OfflineSigner {
            fn sign<'a>(
                &'a self,
                _: &'a str,
                _: &'a [u8],
            ) -> crate::BoxFuture<'a, Result<Vec<u8>, crate::SigningError>> {
                Box::pin(async { Err(crate::SigningError) })
            }
        }

        let profile = crate::ConnectionProfile::from_json(
            &json!({
                "version": 1, "label": "fixture", "server_node_id": "coordinator",
                "server_public_key_hex": "11".repeat(1952),
                "onion": "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443",
            })
            .to_string(),
        )?;
        let context = crate::NodeContext::new(
            crate::NodeCredentials::new("device", vec![3; 1952], OfflineSigner)?,
            std::slice::from_ref(&profile),
        )?;
        let client = context.assistant_presentation(&profile)?;
        let mut selection = PersonalUiaSelection::default();
        assert!(matches!(
            client.persona_revision(&selection).await,
            Err(SdkError::InvalidInput {
                field: "assistant",
                ..
            })
        ));
        let mut selected = presentation()?;
        selection.select(selected.clone())?;
        assert!(matches!(
            client.persona_revision(&selection).await,
            Err(SdkError::RemoteCall(RemoteCallErrorKind::AuthorityDenied))
        ));
        assert!(selection.presentation() == Some(&selected));

        // No Onion storage is configured, so the valid pin cannot cause a dial.
        selected.instance.coordinator.key_fingerprint =
            harw_node_transport::node_key_fingerprint(&[0x11; 1952]).ok_or("pin")?;
        selection.select(selected.clone())?;
        let ticket = selection.begin_refresh().ok_or("refresh")?;
        assert!(matches!(
            client.persona_revision(&selection).await,
            Err(SdkError::RemoteConnect(error))
                if error.kind() == crate::RemoteConnectErrorKind::MissingOnionStorage
        ));
        assert_eq!(
            selection.refresh(ticket, selected)?,
            PersonalUiaUpdate::Applied
        );
        Ok(())
    }
}
