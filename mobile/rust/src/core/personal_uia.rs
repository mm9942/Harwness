//! One explicit presentation read over the current authenticated Onion profile.

use crate::{MobileCore, MobileError, ServerProfile};

#[derive(Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MobilePersonalUiaAvailability {
    Available,
    Connecting,
    Offline,
}

#[derive(Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobilePersonalUiaPresentation {
    pub display_name: String,
    pub availability: MobilePersonalUiaAvailability,
}

#[cfg(any(test, feature = "onion"))]
const MAX_SELECTION_BYTES: usize = 4096;

#[uniffi::export]
impl MobileCore {
    /// A selection document pins an expected identity. Actual presentation and
    /// permission come only from the dedicated authenticated coordinator.
    pub async fn read_personal_uia_presentation(
        &self,
        expected_profile: ServerProfile,
        selection: Vec<u8>,
    ) -> Result<MobilePersonalUiaPresentation, MobileError> {
        #[cfg(feature = "onion")]
        {
            use std::{sync::Arc, time::Duration};
            use harw_protocol::uia::AssistantAvailability;

            let expected = parse_selection(&selection)?;
            let (link, profile) = {
                let state = self.shared.state();
                let link = state.active()?;
                let profile = state.profile.as_ref().filter(|profile| profile.profile == expected_profile)
                    .ok_or(MobileError::Disconnected)?;
                if state.route != Some(crate::ConnectionRoute::Onion) || profile.onion.is_none() {
                    return Err(unavailable());
                }
                (link, profile.clone())
            };
            let fingerprint = super::route::profile_key(&profile).map_err(|_| unavailable())?;
            if expected.coordinator.node != profile.expected_node
                || expected.coordinator.key_fingerprint != fingerprint
            {
                return Err(MobileError::InvalidProfile {
                    detail: "Personal UIA selection does not match the current pinned server".into(),
                });
            }

            let slot = Arc::clone(self.shared.personal_uia_reader.get_or_init(|| {
                Arc::new(tokio::sync::Semaphore::new(1))
            })).try_acquire_owned().map_err(|_| MobileError::Busy {
                detail: "A personal UIA check is already running".into(),
            })?;
            let route = self.shared.dialer.auxiliary_onion_route(&profile).map_err(|_| unavailable())?;
            let shared = Arc::clone(&self.shared);
            let local = self.local.clone();
            let runtime = self.runtime.as_ref().ok_or_else(unavailable)?;
            let task = runtime.spawn(async move {
                let _slot = slot;
                let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
                let cancellation = link.stop.child_token();
                let _cancel_on_drop = cancellation.clone().drop_guard();
                let current = || {
                    let state = shared.state();
                    state.phase == crate::ConnectionPhase::Connected
                        && state.same_link(&link)
                        && state.route == Some(crate::ConnectionRoute::Onion)
                        && state.profile.as_ref().is_some_and(|active| active.profile == profile.profile)
                        && !route.lifetime.is_retired()
                };
                if !current() {
                    return Err(MobileError::Disconnected);
                }
                let read = async {
                    let connection = shared.dialer.connect_assistant_presentation(
                        &route, &profile, &local, deadline, &cancellation,
                    ).await.map_err(|_| unavailable())?;
                    if !current() {
                        return Err(MobileError::Disconnected);
                    }
                    let snapshot = connection.presentation(&expected, &cancellation)
                        .await.map_err(|_| unavailable())?;
                    if !current() || snapshot.instance != expected {
                        return Err(MobileError::Disconnected);
                    }
                    let availability = match snapshot.availability {
                        AssistantAvailability::Available => MobilePersonalUiaAvailability::Available,
                        AssistantAvailability::Connecting => MobilePersonalUiaAvailability::Connecting,
                        AssistantAvailability::Offline => MobilePersonalUiaAvailability::Offline,
                    };
                    Ok(MobilePersonalUiaPresentation { display_name: snapshot.display_name, availability })
                };
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => Err(MobileError::Disconnected),
                    () = route.lifetime.retired() => Err(MobileError::Disconnected),
                    () = tokio::time::sleep_until(deadline) => Err(unavailable()),
                    result = read => result,
                }
            });
            tokio_util::task::AbortOnDropHandle::new(task).await.map_err(|_| unavailable())?
        }
        #[cfg(not(feature = "onion"))]
        {
            let _ = (expected_profile, selection);
            Err(unavailable())
        }
    }
}

#[cfg(any(test, feature = "onion"))]
fn parse_selection(bytes: &[u8]) -> Result<harw_protocol::uia::AssistantInstanceRef, MobileError> {
    let invalid = || MobileError::InvalidProfile {
        detail: "Invalid personal UIA selection document".into(),
    };
    if bytes.is_empty() || bytes.len() > MAX_SELECTION_BYTES {
        return Err(invalid());
    }
    let selection: harw_protocol::uia::AssistantInstanceRef =
        serde_json::from_slice(bytes).map_err(|_| invalid())?;
    selection.validate().map_err(|_| invalid())?;
    Ok(selection)
}

fn unavailable() -> MobileError {
    MobileError::Denied { detail: "Personal UIA presentation unavailable".into() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_selection_accepts_exact_reference_only() -> Result<(), Box<dyn std::error::Error>> {
        let mut wire = serde_json::json!({
            "key": { "scope": {
                "issuer": "issuer", "issuer_key_fingerprint": vec![1; 32],
                "tenant": "tenant", "user_id": "owner"
            }, "instance_id": "personal-uia" },
            "coordinator": { "node": "coordinator", "key_fingerprint": vec![2; 32], "epoch": 1 }
        });
        let parsed = parse_selection(&serde_json::to_vec(&wire)?)?;
        assert_eq!(parsed.key.instance_id.as_str(), "personal-uia");
        assert!(parse_selection(&vec![b' '; MAX_SELECTION_BYTES + 1]).is_err());
        wire["display_name"] = serde_json::Value::String("unverified".into());
        assert!(parse_selection(&serde_json::to_vec(&wire)?).is_err());
        wire.as_object_mut().ok_or("test selection must be a JSON object")?.remove("display_name");
        wire["coordinator"]["key_fingerprint"] = serde_json::to_value(vec![0; 32])?;
        assert!(parse_selection(&serde_json::to_vec(&wire)?).is_err());
        Ok(())
    }
}
