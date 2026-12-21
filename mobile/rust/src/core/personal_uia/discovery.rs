//! One bounded, read-only directory visit. No cursor crosses the native boundary.

use std::sync::Weak;

use harw_protocol::uia::{
    AssistantCapability, AssistantPresentationSnapshot, CoordinatorRef, DiscoveryCursor,
    DiscoveryLimit, DiscoveryPage, DiscoveryRequest, MAX_PROFILE_ASSISTANTS,
};
use harw_types::ContentDigest;

use super::{
    Arc, Duration, Link, MobileCore, MobileError, MobilePersonalUiaChoice,
    MobilePersonalUiaSelection, NonZeroU64, PersonalUiaLane, ServerProfile, recovery, unavailable,
};

// Preserve the original small discovery frames on older gateways. The
// profile limit applies to the complete set of pages, never to a frame.
const PAGE_SIZE: u16 = 8;

pub(super) async fn read(
    core: &MobileCore,
    profile: ServerProfile,
) -> Result<Vec<MobilePersonalUiaChoice>, MobileError> {
    let reader = core.personal_uia_reader_for(profile, |node, key_fingerprint, epoch| {
        Ok(CoordinatorRef {
            node: node.clone(),
            key_fingerprint,
            epoch: NonZeroU64::new(epoch).ok_or_else(unavailable)?,
        })
    })?;
    reader
        .run_on(
            PersonalUiaLane::Activity,
            Duration::from_secs(45),
            |reader, deadline, cancellation| async move {
                let connection = reader
                    .carrier(reader.shared.dialer.connect_assistant_presentation(
                        &reader.route,
                        &reader.profile,
                        &reader.local,
                        deadline,
                        &cancellation,
                    ))
                    .await?;
                let mut pages = Pages::default();
                let mut request = DiscoveryRequest {
                    limit: DiscoveryLimit::try_from(PAGE_SIZE).map_err(|_| unavailable())?,
                    cursor: None,
                };
                loop {
                    if !reader.current()
                        || connection.coordinator_epoch() != reader.expected.epoch.get()
                        || reader.link.backend.host_epoch() != reader.expected.epoch.get()
                    {
                        return Err(MobileError::Disconnected);
                    }
                    let page = connection
                        .discover(&request, &cancellation)
                        .await
                        .map_err(|_| unavailable())?;
                    let Some(next) = pages.push(&reader.expected, &request, page)? else {
                        break;
                    };
                    request.cursor = Some(next);
                }
                let scope = connection
                    .receipt_recovery_scope()
                    .map_err(|_| unavailable())?;
                Ok(pages.choices(
                    &reader.profile.profile,
                    scope.binding_digest(),
                    recovery::device_digest(&reader.local),
                    Arc::downgrade(&reader.link),
                ))
            },
        )
        .await
}

#[derive(Default)]
struct Pages {
    rows: Vec<AssistantPresentationSnapshot>,
    cursors: Vec<DiscoveryCursor>,
}

impl Pages {
    fn push(
        &mut self,
        coordinator: &CoordinatorRef,
        request: &DiscoveryRequest,
        page: DiscoveryPage,
    ) -> Result<Option<DiscoveryCursor>, MobileError> {
        // Every continuing page must contribute a new instance, bounding
        // both the number of reads and the total size of the picker.
        page.validate_for(request).map_err(|_| unavailable())?;
        let count = self.rows.len() + page.entries.len();
        if request.cursor.as_ref() != self.cursors.last()
            || (request.cursor.is_some() && page.entries.is_empty())
            || count > MAX_PROFILE_ASSISTANTS
            || page
                .next
                .as_ref()
                .is_some_and(|next| count == MAX_PROFILE_ASSISTANTS || self.cursors.contains(next))
        {
            return Err(unavailable());
        }
        for row in page.entries {
            let key = &row.instance.key;
            if &row.instance.coordinator != coordinator
                || key.scope.issuer != coordinator.node
                || key.scope.issuer_key_fingerprint != coordinator.key_fingerprint
                || row.capabilities.as_slice() != [AssistantCapability::Discover]
                || row.description.is_some()
                || row.unread_count.is_some()
                || row.avatar.is_some()
                || self.rows.iter().any(|prior| {
                    let seen = &prior.instance.key;
                    seen.scope != key.scope || seen.instance_id == key.instance_id
                })
            {
                return Err(unavailable());
            }
            self.rows.push(row);
        }
        if let Some(next) = &page.next {
            self.cursors.push(next.clone());
        }
        Ok(page.next)
    }

    fn choices(
        self,
        profile: &ServerProfile,
        recovery_source: ContentDigest,
        recovery_device: ContentDigest,
        link: Weak<Link>,
    ) -> Vec<MobilePersonalUiaChoice> {
        self.rows
            .into_iter()
            .map(|row| MobilePersonalUiaChoice {
                display_name: row.display_name,
                instance_id: row.instance.key.instance_id.as_str().to_owned(),
                availability: row.availability.into(),
                selection: Arc::new(MobilePersonalUiaSelection {
                    profile: profile.clone(),
                    expected: row.instance,
                    config_revision: row.config_revision,
                    definition: row.definition,
                    recovery_source,
                    recovery_device,
                    discovery_link: Some(link.clone()),
                }),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MobilePersonalUiaAvailability;
    use harw_protocol::uia::{
        AssistantAvailability, AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef,
        AssistantScope, DefinitionRef,
    };
    use harw_types::{NodeId, TenantId};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn profile() -> TestResult<ServerProfile> {
        Ok(serde_json::from_value(serde_json::json!({
            "version": 1, "label": "fixture",
            "server_node_id": "gateway", "server_public_key_hex": "fixture-pin"
        }))?)
    }

    fn snapshot(id: &str) -> TestResult<AssistantPresentationSnapshot> {
        let node = NodeId::try_from_str("gateway")?;
        Ok(AssistantPresentationSnapshot {
            instance: AssistantInstanceRef {
                key: AssistantInstanceKey {
                    scope: AssistantScope {
                        issuer: node.clone(),
                        issuer_key_fingerprint: [1; 32],
                        tenant: TenantId::from_str("tenant"),
                        user_id: "owner".into(),
                    },
                    instance_id: AssistantInstanceId::parse(id)?,
                },
                coordinator: CoordinatorRef {
                    node,
                    key_fingerprint: [1; 32],
                    epoch: NonZeroU64::MIN,
                },
            },
            definition: DefinitionRef {
                id: "fixture".into(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"fixture"),
            },
            config_revision: NonZeroU64::MIN,
            availability: AssistantAvailability::Available,
            display_name: "Same name".into(),
            description: None,
            avatar: None,
            unread_count: None,
            last_verified_unix: NonZeroU64::MIN,
            capabilities: vec![AssistantCapability::Discover],
        })
    }

    fn page(id: &str, next: Option<&str>) -> TestResult<DiscoveryPage> {
        Ok(DiscoveryPage {
            entries: vec![snapshot(id)?],
            next: next
                .map(|cursor| DiscoveryCursor::try_from(cursor.to_owned()))
                .transpose()?,
        })
    }

    #[test]
    fn equal_names_preserve_exact_selection_across_pages() -> TestResult {
        let mut pages = Pages::default();
        let mut request = DiscoveryRequest::default();
        let first = page("alpha", Some("next"))?;
        let pin = first.entries[0].instance.coordinator.clone();
        let expected = first.entries[0].clone();
        request.cursor = pages.push(&pin, &request, first)?;
        let mut second = page("beta", None)?;
        second.entries[0].availability = AssistantAvailability::Offline;
        assert!(pages.push(&pin, &request, second)?.is_none());

        let profile = profile()?;
        let source = ContentDigest::of(b"source");
        let device = ContentDigest::of(b"device");
        let choices = pages.choices(&profile, source, device, Weak::new());
        let [a, b] = choices.as_slice() else {
            return Err("expected two choices".into());
        };
        assert_eq!(a.display_name, b.display_name);
        assert_eq!(a.instance_id, "alpha");
        assert_eq!(b.instance_id, "beta");
        assert!(b.availability == MobilePersonalUiaAvailability::Offline);
        assert!(a.selection.profile == profile);
        assert!(a.selection.expected == expected.instance);
        assert!(a.selection.definition == expected.definition);
        assert_eq!(a.selection.config_revision, expected.config_revision);
        assert!(a.selection.recovery_source == source && a.selection.recovery_device == device);
        assert!(!a.selection.same_instance(Arc::clone(&b.selection)));
        Ok(())
    }

    #[test]
    fn reject_repeated_cursors_rows_and_changed_authority() -> TestResult {
        let mut pages = Pages::default();
        let mut request = DiscoveryRequest::default();
        let pin = snapshot("first")?.instance.coordinator;
        request.cursor = pages.push(&pin, &request, page("first", Some("c1"))?)?;
        request.cursor = pages.push(&pin, &request, page("second", Some("c2"))?)?;
        assert!(
            pages
                .push(&pin, &request, page("third", Some("c1"))?)
                .is_err()
        );
        assert!(pages.push(&pin, &request, page("first", None)?).is_err());
        for mutation in 0..6 {
            let mut changed = page("third", None)?;
            let row = &mut changed.entries[0];
            match mutation {
                0 => row.instance.key.scope.user_id = "another-owner".into(),
                1 => {
                    row.instance.coordinator.epoch =
                        NonZeroU64::MIN.checked_add(1).ok_or("epoch")?
                }
                2 => row.instance.coordinator.key_fingerprint = [2; 32],
                3 => row.instance.key.scope.issuer_key_fingerprint = [2; 32],
                4 => row.capabilities.push(AssistantCapability::ReadConversation),
                _ => row.description = Some("unrequested".into()),
            }
            assert!(pages.push(&pin, &request, changed).is_err());
        }
        Ok(())
    }

    #[test]
    fn opaque_digest_ids_and_cursors_survive_distinct_pages() -> TestResult {
        let first = ContentDigest::of(b"instance-a").to_string();
        let second = ContentDigest::of(b"instance-b").to_string();
        let third = ContentDigest::of(b"instance-c").to_string();
        let cursor = ContentDigest::of(b"visible membership").to_string();
        let pin = snapshot(&first)?.instance.coordinator;
        let mut pages = Pages::default();
        let mut request = DiscoveryRequest {
            cursor: None,
            limit: 2u16.try_into()?,
        };
        let mut initial = page(&first, Some(&cursor))?;
        initial.entries.push(snapshot(&second)?);
        let mut last = page(&third, None)?;
        let mut expected = Vec::new();
        let rows = initial.entries.iter_mut().chain(&mut last.entries);
        for (revision, row) in (1u64..).zip(rows) {
            let id = format!("fixture.agent.variant-{revision}@1");
            row.definition.digest = ContentDigest::of(id.as_bytes());
            row.definition.id = id;
            row.config_revision = NonZeroU64::new(revision).ok_or("revision")?;
            expected.push(row.clone());
        }
        request.cursor = pages.push(&pin, &request, initial)?;
        assert_eq!(
            request.cursor.as_ref().map(DiscoveryCursor::as_str),
            Some(cursor.as_str())
        );
        assert!(pages.push(&pin, &request, last)?.is_none());
        let choices = pages.choices(
            &profile()?,
            ContentDigest::of(b"source"),
            ContentDigest::of(b"device"),
            Weak::new(),
        );
        assert_eq!(choices.len(), 3);
        for (choice, row) in choices.iter().zip(expected) {
            assert_eq!(choice.instance_id, row.instance.key.instance_id.as_str());
            assert_eq!(choice.display_name, "Same name");
            assert!(choice.availability == MobilePersonalUiaAvailability::Available);
            assert!(choice.selection.expected == row.instance);
            assert!(choice.selection.definition == row.definition);
            assert_eq!(choice.selection.config_revision, row.config_revision);
        }
        Ok(())
    }

    #[test]
    fn full_directory_walk_keeps_the_last_same_named_choice_and_rejects_late_duplicates()
    -> TestResult {
        let pin = snapshot("first")?.instance.coordinator;
        let mut pages = Pages::default();
        let mut request = DiscoveryRequest {
            cursor: None,
            limit: DiscoveryLimit::try_from(PAGE_SIZE)?,
        };
        let mut offset = 0usize;
        while offset < MAX_PROFILE_ASSISTANTS {
            let end = (offset + usize::from(PAGE_SIZE)).min(MAX_PROFILE_ASSISTANTS);
            let rows = (offset..end)
                .map(|index| snapshot(&format!("entry-{index}")))
                .collect::<TestResult<Vec<_>>>()?;
            let next = if end == MAX_PROFILE_ASSISTANTS {
                let prior = snapshot("entry-0")?;
                let duplicate = DiscoveryPage {
                    entries: vec![prior],
                    next: None,
                };
                assert!(pages.push(&pin, &request, duplicate).is_err());
                None
            } else {
                Some(DiscoveryCursor::try_from(format!("cursor-{end}"))?)
            };
            let page = DiscoveryPage {
                entries: rows,
                next,
            };
            request.cursor = pages.push(&pin, &request, page)?;
            assert_eq!(request.cursor.is_some(), end < MAX_PROFILE_ASSISTANTS);
            offset = end;
        }
        let choices = pages.choices(
            &profile()?,
            ContentDigest::of(b"source"),
            ContentDigest::of(b"device"),
            Weak::new(),
        );
        assert_eq!(choices.len(), MAX_PROFILE_ASSISTANTS);
        assert_eq!(
            choices.last().ok_or("last choice")?.instance_id,
            format!("entry-{}", MAX_PROFILE_ASSISTANTS - 1)
        );
        Ok(())
    }

    #[test]
    fn refuse_partial_results_beyond_the_gateway_bound() -> TestResult {
        let mut pages = Pages::default();
        let mut request = DiscoveryRequest::default();
        let pin = snapshot("first")?.instance.coordinator;
        for i in 1..MAX_PROFILE_ASSISTANTS {
            let next = format!("next-{i}");
            let part = page(&format!("instance-{i}"), Some(&next))?;
            request.cursor = pages.push(&pin, &request, part)?;
        }
        assert!(
            pages
                .push(&pin, &request, page("last", Some("more"))?)
                .is_err()
        );
        assert!(pages.push(&pin, &request, page("last", None)?)?.is_none());
        assert_eq!(pages.rows.len(), MAX_PROFILE_ASSISTANTS);
        Ok(())
    }

    #[tokio::test]
    async fn stale_profile_or_device_cannot_reopen_a_choice() -> TestResult {
        let local = crate::generate_identity("Fixture".into())?;
        let core = MobileCore::new(local.private_key, "Fixture".into())?;
        let active = profile()?;
        assert!(matches!(
            core.discover_personal_uias(active.clone()).await,
            Err(MobileError::Disconnected)
        ));
        let row = snapshot("alpha")?;
        let listing = Pages {
            rows: vec![row.clone()],
            ..Pages::default()
        };
        let choices = listing.choices(
            &active,
            ContentDigest::of(b"source"),
            recovery::device_digest(&core.local),
            Weak::new(),
        );
        let choice = &choices[0].selection;
        assert!(
            core.encode_personal_uia_recovery(active.clone(), Arc::clone(choice), None)
                .is_err()
        );
        assert!(matches!(
            core.reopen_personal_uia_visit(active.clone(), Arc::clone(choice))
                .await,
            Err(MobileError::Denied { .. })
        ));
        let mut other = active.clone();
        other.label = "another-profile".into();
        for (profile, device) in [
            (other, recovery::device_digest(&core.local)),
            (active.clone(), ContentDigest::of(b"another-device")),
        ] {
            let pages = Pages {
                rows: vec![row.clone()],
                ..Pages::default()
            };
            let selected =
                pages.choices(&active, ContentDigest::of(b"source"), device, Weak::new());
            assert!(matches!(
                core.open_discovered_personal_uia_visit(
                    profile,
                    Arc::clone(&selected[0].selection)
                )
                .await,
                Err(MobileError::Denied { .. })
            ));
        }
        Ok(())
    }
}
