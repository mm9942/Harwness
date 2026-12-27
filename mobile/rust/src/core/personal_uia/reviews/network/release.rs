//! One listed server entry for one message of a chat that runs on this phone.
//!
//! The owner picks a row of the memory page. Its text is asked for only when
//! the message is sent, once and for exactly the model of that chat, and goes
//! straight into a ticket that Kotlin cannot read. A refusal, a changed entry
//! or a lost connection all end in the same way: the source is unavailable.

use super::{Authority, Binding, memory::Bound, valid_interval};
use crate::{
    core::personal_uia::{MobilePersonalUiaOwnerReview, PersonalUiaLane, PersonalUiaReader},
    device_memory::{
        DeviceMemoryStore, HostedFact, HostedFactTicket, MobileDeviceMemoryError, turn::Resolved,
    },
};
use harw_protocol::uia::{
    AssistantMemoryAction, AssistantMemoryReleaseAction as Release,
    AssistantMemoryReleaseOffer as Offer, AssistantMemoryReleaseProcessor as Processor,
    AssistantMemoryReleaseResult as Released, AssistantMemoryReply, AssistantMemoryRequest,
    AssistantMemoryResult, AssistantMemoryRow, AssistantPermissionsRequest, DefinitionRef,
};
use harw_session_remote::AssistantMemoryExtensions as Extensions;
use std::{
    num::NonZeroU64,
    sync::Arc,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

/// What one exchange may take, with the time to connect.
const EXCHANGE: Duration = Duration::from_secs(45);

/// What the picker shows of a picked entry. No `Debug`: it holds names.
#[derive(Clone, uniffi::Record)]
pub struct MobileHostedFact {
    pub space: String,
    pub fact: String,
    pub revision: u64,
    pub updated: String,
}

/// One picked entry. It outlives the page and its visit, but not the
/// connection of the page.
#[derive(uniffi::Object)]
pub struct MobileHostedFactPick {
    row: AssistantMemoryRow,
    revisions: Revisions,
    definition: DefinitionRef,
    config_revision: NonZeroU64,
    reader: Arc<PersonalUiaReader>,
}

/// The rights a request refers to, for as long as the host confirmed them.
#[derive(Clone, Copy)]
struct Revisions {
    grant: NonZeroU64,
    sharing: NonZeroU64,
    until: Instant,
}

impl Revisions {
    /// Whether they still hold when an exchange that starts now is over.
    fn outlast_exchange(&self, now: Instant) -> bool {
        self.until.saturating_duration_since(now) > EXCHANGE
    }
}

impl Authority {
    /// A row of the current list. The host decides about its use; the page
    /// only has to come from one that knows this function and shows texts.
    fn offered(&self, index: u32, now: Instant) -> Option<(AssistantMemoryRow, Revisions)> {
        let Binding::Memory(Bound::Rows {
            access,
            rows,
            text: None,
            ..
        }) = &self.state
        else {
            return None;
        };
        if now >= self.until || !access.release || !access.view {
            return None;
        }
        let revisions = Revisions {
            grant: self.grant,
            sharing: self.sharing?,
            until: self.until,
        };
        Some((rows.get(index as usize)?.clone(), revisions))
    }
}

#[uniffi::export]
impl MobilePersonalUiaOwnerReview {
    /// Keeps one listed entry for the next message of a chat on this phone.
    /// The server is not contacted and the page stays usable.
    pub fn hosted_fact(&self, index: u32) -> Option<Arc<MobileHostedFactPick>> {
        let reader = self.reader.upgrade().filter(|reader| reader.current())?;
        let (row, revisions) = self
            .page
            .lock()
            .ok()?
            .as_ref()?
            .offered(index, Instant::now())?;
        Some(Arc::new(MobileHostedFactPick {
            row,
            revisions,
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            // Closing the page retires its visit, never the picked entry.
            reader: Arc::new(PersonalUiaReader {
                shared: Arc::clone(&reader.shared),
                link: Arc::clone(&reader.link),
                profile: reader.profile.clone(),
                route: reader.route.clone(),
                local: reader.local.clone(),
                expected: reader.expected.clone(),
                runtime: reader.runtime.clone(),
                stop: reader.link.stop.child_token(),
            }),
        }))
    }
}

#[uniffi::export]
impl MobileHostedFactPick {
    pub fn shown(&self) -> MobileHostedFact {
        MobileHostedFact {
            space: self.row.space.clone(),
            fact: self.row.fact.clone(),
            revision: self.row.revision,
            updated: self.row.updated.to_string(),
        }
    }

    /// Asks the host once for the text, for exactly the approved model of this
    /// chat. Only the name of the entry and that model leave the phone, never
    /// a part of the chat.
    pub async fn release(
        &self,
        store: Arc<DeviceMemoryStore>,
        session_id: String,
        approved_destination: String,
    ) -> Result<Arc<HostedFactTicket>, MobileDeviceMemoryError> {
        let target = self
            .reader
            .runtime
            .spawn_blocking(move || store.release_target(&session_id, &approved_destination))
            .await
            .map_err(|_| MobileDeviceMemoryError::Storage)??;
        self.take(target)
            .await
            .map(HostedFactTicket::new)
            .ok_or(MobileDeviceMemoryError::SourceUnavailable)
    }
}

impl MobileHostedFactPick {
    async fn take(&self, target: Resolved) -> Option<HostedFact> {
        let offer = Offer {
            space: self.row.space.clone(),
            fact: self.row.fact.clone(),
            expected: self.row.revision,
            processor: processor(&target)?,
        };
        let revisions = self.current_revisions().await?;
        let action = AssistantMemoryAction::Release {
            action: Release::Take { offer },
        };
        let started = Instant::now();
        let (reply, known) = self
            .exchange(
                revisions.grant,
                Some(revisions.sharing),
                revisions.until,
                action,
            )
            .await?;
        let (text, until) = released(reply, known.release, &self.row, started)?;
        Some(HostedFact {
            space: self.row.space.clone(),
            fact: self.row.fact.clone(),
            revision: self.row.revision,
            updated: self.row.updated.to_string(),
            assistant: self.reader.expected.key.instance_id.as_str().to_owned(),
            text,
            until,
            destination: target.digest,
            live: self.live(),
        })
    }

    /// The owner may write for longer than a page is valid. Without enough time
    /// left for the request the rights are read again; the picked revision of the entry stays the same.
    async fn current_revisions(&self) -> Option<Revisions> {
        let started = Instant::now();
        if self.revisions.outlast_exchange(started) {
            return Some(self.revisions);
        }
        let request = AssistantPermissionsRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
        };
        let permissions = self
            .reader
            .exchange_permissions(request, false, PersonalUiaLane::Activity)
            .await
            .ok()?;
        let until = started + lifetime(permissions.checked_at, permissions.expires_at);
        let asked = Instant::now();
        let (reply, known) = self
            .exchange(
                permissions.grant_revision,
                None,
                until,
                AssistantMemoryAction::Overview,
            )
            .await?;
        (known.release && reply.access.view).then(|| Revisions {
            grant: reply.grant_revision,
            sharing: reply.sharing_revision,
            until: until.min(asked + lifetime(reply.checked_at, reply.expires_at)),
        })
    }

    async fn exchange(
        &self,
        grant_revision: NonZeroU64,
        sharing_revision: Option<NonZeroU64>,
        until: Instant,
        action: AssistantMemoryAction,
    ) -> Option<(AssistantMemoryReply, Extensions)> {
        let request = AssistantMemoryRequest {
            instance: self.reader.expected.clone(),
            definition: self.definition.clone(),
            config_revision: self.config_revision,
            grant_revision,
            sharing_revision,
            action,
        };
        request.validate().ok()?;
        self.reader
            .exchange_memory(request, (false, Some(until)), PersonalUiaLane::Activity)
            .await
            .ok()
    }

    /// The conditions of `PersonalUiaReader::current`, without keeping the
    /// connection or this pick alive.
    fn live(&self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        let shared = Arc::downgrade(&self.reader.shared);
        let link = Arc::downgrade(&self.reader.link);
        let lifetime = self.reader.route.lifetime.clone();
        let profile = self.reader.profile.profile.clone();
        let epoch = self.reader.expected.coordinator.epoch.get();
        Arc::new(move || {
            let (Some(shared), Some(link)) = (shared.upgrade(), link.upgrade()) else {
                return false;
            };
            if lifetime.is_retired() || link.backend.host_epoch() != epoch {
                return false;
            }
            let state = shared.state();
            state.phase == crate::ConnectionPhase::Connected
                && state.same_link(&link)
                && state.route == Some(crate::ConnectionRoute::Onion)
                && state
                    .profile
                    .as_ref()
                    .is_some_and(|active| active.profile == profile)
        })
    }
}

fn lifetime(checked: jiff::Timestamp, expires: jiff::Timestamp) -> Duration {
    Duration::from_millis(valid_interval(checked, expires).min(90_000))
}

/// The one processor the host is asked for.
fn processor(target: &Resolved) -> Option<Processor> {
    let processor = if target.on_device {
        Processor::OnDevice
    } else {
        Processor::Remote {
            provider: target.provider.clone(),
            model: target.model.clone(),
            origin: target.origin.clone(),
            binding: target.digest.parse().ok()?,
        }
    };
    processor.valid().then_some(processor)
}

/// The text of exactly the picked revision with its end, measured from before
/// the request.
fn released(
    reply: AssistantMemoryReply,
    share: bool,
    row: &AssistantMemoryRow,
    started: Instant,
) -> Option<(Zeroizing<String>, Instant)> {
    let AssistantMemoryResult::Release { result } = reply.result else {
        return None;
    };
    let Released::Released {
        row: found,
        text,
        expires_at,
        ..
    } = *result
    else {
        return None;
    };
    let text = Zeroizing::new(text);
    let same = found.space == row.space && found.fact == row.fact && found.revision == row.revision;
    let left = valid_interval(reply.checked_at, expires_at.min(reply.expires_at));
    (share && same && !text.trim().is_empty() && left > 0)
        .then(|| (text, started + Duration::from_millis(left)))
}

#[cfg(test)]
mod tests {
    use super::super::super::MobileMemoryAccess;
    use super::*;
    use jiff::{SignedDuration, Timestamp};
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn row(fact: &str, revision: u64) -> AssistantMemoryRow {
        AssistantMemoryRow {
            space: "house".into(),
            fact: fact.into(),
            project: false,
            revision,
            updated: Timestamp::UNIX_EPOCH,
            can_save: false,
            read_revision: 1,
            inference_revision: None,
            outreach_revision: None,
            inference: false,
            outreach: false,
        }
    }

    fn page(now: Instant, share: bool, text: Option<Zeroizing<String>>) -> Authority {
        let access = MobileMemoryAccess {
            view: true,
            save: false,
            forget: false,
            select: false,
            revoke: false,
            share,
            release: share,
            rescan: false,
            broad_rescan: false,
            settings: false,
        };
        Authority {
            grant: NonZeroU64::MIN,
            sharing: Some(NonZeroU64::MIN),
            until: now + Duration::from_secs(5),
            state: Binding::Memory(Bound::Rows {
                access,
                rows: vec![row("heating", 2)],
                next: None,
                text,
            }),
        }
    }

    #[test]
    fn only_a_row_of_a_current_negotiated_list_can_be_picked() {
        let now = Instant::now();
        // The host decides about the use, so no other right is asked for here.
        let end = now + Duration::from_secs(5);
        assert!(
            page(now, true, None)
                .offered(0, now)
                .is_some_and(|(row, revisions)| row.revision == 2 && revisions.until == end)
        );
        assert!(page(now, true, None).offered(1, now).is_none());
        assert!(page(now, false, None).offered(0, now).is_none());
        assert!(page(now, true, None).offered(0, end).is_none());
        let opened = Some(Zeroizing::new("Boiler in the cellar".to_owned()));
        assert!(page(now, true, opened).offered(0, now).is_none());
        let mut unshared = page(now, true, None);
        unshared.sharing = None;
        assert!(unshared.offered(0, now).is_none());
        let mut other = page(now, true, None);
        other.state = Binding::Proposals(vec!["1".repeat(64)]);
        assert!(other.offered(0, now).is_none());
    }

    #[test]
    fn rights_that_could_end_during_the_request_are_read_again() {
        let now = Instant::now();
        let left = |time: Duration| {
            Revisions {
                grant: NonZeroU64::MIN,
                sharing: NonZeroU64::MIN,
                until: now + time,
            }
            .outlast_exchange(now)
        };
        assert!(left(EXCHANGE + Duration::from_secs(1)));
        assert!(!left(EXCHANGE));
        assert!(!left(Duration::ZERO));
    }

    #[test]
    fn the_text_is_asked_for_exactly_the_model_of_the_chat() {
        let remote = |digest: &str, origin: &str| Resolved {
            on_device: false,
            provider: "provider".into(),
            model: "small".into(),
            origin: origin.into(),
            digest: digest.into(),
        };
        let digest = "ab".repeat(32);
        assert!(matches!(
            processor(&remote(&digest, "https://api.example")),
            Some(Processor::Remote { provider, model, origin, binding })
                if provider == "provider"
                    && model == "small"
                    && origin == "https://api.example"
                    && binding.to_string() == digest
        ));
        assert!(processor(&remote("ab", "https://api.example")).is_none());
        assert!(processor(&remote(&digest, "")).is_none());
        let phone = Resolved {
            on_device: true,
            provider: String::new(),
            model: "local".into(),
            origin: String::new(),
            digest: "on-device".into(),
        };
        assert!(matches!(processor(&phone), Some(Processor::OnDevice)));
    }

    fn reply(
        found: &AssistantMemoryRow,
        text: &str,
        seconds: i64,
    ) -> Result<AssistantMemoryReply, serde_json::Error> {
        let now = Timestamp::UNIX_EPOCH;
        let result = AssistantMemoryResult::Release {
            result: Box::new(Released::Released {
                row: found.clone(),
                grant_revision: 3,
                text: text.into(),
                expires_at: now + SignedDuration::from_secs(seconds),
            }),
        };
        serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {
                        "issuer": "host", "issuer_key_fingerprint": vec![1; 32],
                        "tenant": "home", "user_id": "owner",
                    },
                    "instance_id": "research",
                },
                "coordinator": {
                    "node": "host", "key_fingerprint": vec![2; 32], "epoch": 1,
                },
            },
            "definition": {
                "id": "research", "revision": 1,
                "digest": harw_types::ContentDigest::of(b"definition"),
            },
            "config_revision": 1,
            "grant_revision": 1,
            "sharing_revision": 1,
            "checked_at": now,
            "expires_at": now + SignedDuration::from_secs(60),
            "access": {
                "view": true, "save": false, "forget": false, "select": false, "revoke": false,
            },
            "writable": false,
            "partial": false,
            "result": result,
        }))
    }

    #[test]
    fn only_the_picked_revision_is_used_and_not_longer_than_the_host_allows() -> TestResult {
        let picked = row("heating", 2);
        let now = Instant::now();
        let text = "Boiler in the cellar";
        let (found, until) =
            released(reply(&picked, text, 30)?, true, &picked, now).ok_or("not released")?;
        assert_eq!(found.as_str(), text);
        assert!(until > now && until < now + Duration::from_secs(30));
        // The reply itself can end before the text.
        let (_, until) =
            released(reply(&picked, text, 100)?, true, &picked, now).ok_or("not released")?;
        assert!(until < now + Duration::from_secs(60));
        for (other, share, seconds) in [
            (row("heating", 3), true, 30),
            (row("garden", 2), true, 30),
            (row("heating", 2), false, 30),
            (row("heating", 2), true, 0),
        ] {
            assert!(released(reply(&other, text, seconds)?, share, &picked, now).is_none());
        }
        assert!(released(reply(&picked, " ", 30)?, true, &picked, now).is_none());
        Ok(())
    }
}
