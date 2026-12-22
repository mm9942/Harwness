//! Discovery exercises the same disk-backed device grants as exact open.

use std::{
    collections::HashMap,
    fs::DirBuilder,
    num::NonZeroU64,
    os::unix::fs::DirBuilderExt as _,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use harw_protocol::uia::{
    AssistantAvailability,
    AssistantCapability::{Discover, ReadConversation, SendMessage},
    AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef, AssistantPresentationSnapshot,
    AssistantScope, CoordinatorRef, DefinitionRef, DiscoveryCursor, DiscoveryPage,
    DiscoveryRequest,
};
use harw_types::{
    AuthStrength, ContentDigest, DeviceId, IngressSurface, NodeId, PermissionTier, Principal,
    PrincipalKind, TenantId, TrustZone,
};
use jiff::Timestamp;

use super::{TestResult, connect, fixture, scoped};
use crate::{
    AssistantDeviceGrant, AssistantGrantAuthority, AssistantPresentationProvider, AssistantTrust,
    ClientIdentity, HostConnection, HostError, SessionHost,
    membership::{UserMembershipResolver, VerifiedUserMembership},
    uia_grants::{AssistantMembershipGate, PersonalUiaGrantStore},
};

pub(super) struct Roster(pub(super) Vec<VerifiedUserMembership>);

impl UserMembershipResolver for Roster {
    fn resolve_current(
        &self,
        identity: &ClientIdentity,
    ) -> Result<Option<VerifiedUserMembership>, HostError> {
        Ok(self.0.iter().find(|row| row.matches(identity)).cloned())
    }
}

impl AssistantMembershipGate for Roster {
    fn with_current_member(
        &self,
        member: &VerifiedUserMembership,
        operation: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        if !self.0.contains(member) {
            return Err(HostError::Revoked);
        }
        operation()
    }
}

type Catalog = HashMap<AssistantInstanceRef, AssistantPresentationSnapshot>;

struct Directory {
    catalog: Mutex<Catalog>,
    stores: Vec<(AssistantInstanceRef, PersonalUiaGrantStore)>,
    reads: AtomicUsize,
    unread_reads: AtomicUsize,
    revoke_first: AtomicBool,
}

impl Directory {
    fn catalog(&self) -> Result<MutexGuard<'_, Catalog>, HostError> {
        self.catalog.lock().map_err(|_| HostError::Revoked)
    }
}

impl AssistantGrantAuthority for Directory {
    fn mounted_instances(&self) -> Option<Vec<AssistantInstanceRef>> {
        Some(
            self.stores
                .iter()
                .rev()
                .map(|(key, _)| key.clone())
                .collect(),
        )
    }

    fn current_grant(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
    ) -> Result<Option<AssistantDeviceGrant>, HostError> {
        let (_, store) = self
            .stores
            .iter()
            .find(|(key, _)| key == instance)
            .ok_or(HostError::Revoked)?;
        store.current_grant(instance, member)
    }
}

impl AssistantPresentationProvider for Directory {
    fn read_presentation(
        &self,
        instance: &AssistantInstanceRef,
        viewer: &VerifiedUserMembership,
        include_unread: bool,
    ) -> Result<Option<AssistantPresentationSnapshot>, HostError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if include_unread {
            self.unread_reads.fetch_add(1, Ordering::SeqCst);
        }
        let id = instance.key.instance_id.as_str();
        if id == "delta" && self.revoke_first.swap(false, Ordering::SeqCst) {
            self.stores[0].1.revoke(&viewer.device, NonZeroU64::MIN)?;
        }
        Ok(self.catalog()?.get(instance).cloned())
    }
}

pub(super) fn member(
    name: &str,
    user: &str,
    tenant: &str,
    pin: u8,
) -> TestResult<VerifiedUserMembership> {
    Ok(VerifiedUserMembership {
        user_id: user.into(),
        tenant: TenantId::try_from_str(tenant)?,
        device: DeviceId::try_from_str(name)?,
        node: NodeId::try_from_str(&format!("{name}-node"))?,
        key_fingerprint: [pin; 32],
        issued_revision: 3,
    })
}

pub(super) fn phone_identity(member: &VerifiedUserMembership, number: u32) -> ClientIdentity {
    let mut identity = scoped(number, PermissionTier::Owner, &member.tenant);
    identity.principal = Principal::trusted_ingress(
        PrincipalKind::Human,
        format!("device:{}", member.device),
        IngressSurface::Gateway,
        PermissionTier::Owner,
    );
    identity.zone = TrustZone::Remote;
    identity.strength = AuthStrength::MutualTls;
    identity.device = Some(member.device.clone());
    identity.authenticated_node = Some(member.node.clone());
    identity.authenticated_key_fingerprint = Some(member.key_fingerprint);
    identity
}

async fn phone(
    host: &SessionHost,
    member: &VerifiedUserMembership,
    number: u32,
) -> TestResult<HostConnection> {
    let mut client = connect(host, phone_identity(member, number)).await?;
    client.bind_transport_admission(Arc::new(|| true));
    client.persistent_uia_client = Some(Arc::new(|| true));
    Ok(client)
}

fn mount(
    host: &SessionHost,
    root: &Path,
    members: Vec<VerifiedUserMembership>,
    keys: &[(&str, usize)],
) -> TestResult<Arc<Directory>> {
    let roster = Arc::new(Roster(members));
    let trust = AssistantTrust {
        issuer: NodeId::try_from_str("issuer")?,
        issuer_key_fingerprint: [155; 32],
        coordinator: NodeId::try_from_str("coordinator")?,
        coordinator_key_fingerprint: [177; 32],
    };
    let mut stores = Vec::new();
    let mut catalog = Catalog::new();
    for &(id, owner) in keys {
        let member = &roster.0[owner];
        let instance = AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: trust.issuer.clone(),
                    issuer_key_fingerprint: trust.issuer_key_fingerprint,
                    tenant: member.tenant.clone(),
                    user_id: member.user_id.clone(),
                },
                instance_id: AssistantInstanceId::parse(id)?,
            },
            coordinator: CoordinatorRef {
                node: trust.coordinator.clone(),
                key_fingerprint: trust.coordinator_key_fingerprint,
                epoch: NonZeroU64::new(host.epoch()).ok_or("host epoch")?,
            },
        };
        let dir = root.join(id);
        DirBuilder::new().mode(0o700).create(&dir)?;
        let store = PersonalUiaGrantStore::open(&dir, instance.clone(), roster.clone())?;
        let snapshot = AssistantPresentationSnapshot {
            instance: instance.clone(),
            display_name: format!("{}-{id}", "🌿".repeat(60)),
            description: Some("private description".into()),
            avatar: None,
            definition: DefinitionRef {
                id: "d".repeat(192),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"fixture"),
            },
            config_revision: NonZeroU64::MIN,
            availability: AssistantAvailability::Available,
            last_verified_unix: NonZeroU64::MIN,
            capabilities: vec![Discover, ReadConversation, SendMessage],
            unread_count: Some(11),
        };
        catalog.insert(instance.clone(), snapshot);
        stores.push((instance, store));
    }
    let directory = Arc::new(Directory {
        catalog: Mutex::new(catalog),
        stores,
        reads: AtomicUsize::new(0),
        unread_reads: AtomicUsize::new(0),
        revoke_first: AtomicBool::new(false),
    });
    host.install_user_memberships(roster)?;
    host.install_persistent_uia_admission(trust, directory.clone())?;
    assert!(!host.persistent_uia_discovery_available());
    host.install_persistent_uia_presentation(directory.clone())?;
    assert!(host.persistent_uia_discovery_available());
    Ok(directory)
}

fn ids(page: &DiscoveryPage) -> Vec<&str> {
    page.entries
        .iter()
        .map(|row| row.instance.key.instance_id.as_str())
        .collect()
}

#[tokio::test]
async fn discovery_is_scoped_to_live_device_grants_and_rechecks_prior_rows() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let a = member("phone-a", "alice", "one", 1)?;
    let b = member("phone-b", "alice", "one", 2)?;
    let other = member("phone-c", "carol", "one", 3)?;
    let foreign = member("phone-d", "alice", "two", 4)?;
    let directory = mount(
        &fx.host,
        root.path(),
        vec![a.clone(), b.clone(), other.clone(), foreign.clone()],
        &[
            ("alpha", 0),
            ("bravo", 0),
            ("charlie", 0),
            ("delta", 0),
            ("expired", 0),
            ("revoked", 0),
            ("other", 2),
            ("foreign", 3),
        ],
    )?;
    let grant = |index: usize| &directory.stores[index].1;
    for viewer in [&a, &b] {
        for index in [0, 3] {
            grant(index).grant(viewer, None, Timestamp::MAX, &[Discover, ReadConversation])?;
        }
    }
    grant(2).grant(&a, None, Timestamp::MAX, &[ReadConversation])?;
    grant(4).grant(&a, None, Timestamp::MAX, &[Discover])?;
    // Backdate only this fixture's durable grant without a wall-clock sleep.
    let expired = std::fs::read_dir(root.path().join("expired"))?
        .filter_map(Result::ok)
        .find(|entry| entry.file_name().to_string_lossy().starts_with("grant-"))
        .ok_or("fixture grant missing")?
        .path();
    let mut row: serde_json::Value = serde_json::from_slice(&std::fs::read(&expired)?)?;
    row["expires_at"] = serde_json::to_value(Timestamp::UNIX_EPOCH)?;
    std::fs::write(expired, serde_json::to_vec(&row)?)?;
    let revision = grant(5).grant(&a, None, Timestamp::MAX, &[Discover])?;
    grant(5).revoke(&a.device, revision)?;
    grant(7).grant(&foreign, None, Timestamp::MAX, &[Discover])?;

    let first = phone(&fx.host, &a, 901).await?;
    let second = phone(&fx.host, &b, 902).await?;
    let other_owner = phone(&fx.host, &other, 903).await?;
    let another_tenant = phone(&fx.host, &foreign, 904).await?;
    let page = first.discover_persistent_uias(Default::default()).await?;
    assert_eq!(ids(&page), ["alpha", "delta"]);
    assert!(page.next.is_none());
    assert_eq!(directory.reads.load(Ordering::SeqCst), 2);
    assert_eq!(directory.unread_reads.load(Ordering::SeqCst), 0);
    for row in &page.entries {
        assert_eq!(row.capabilities, [Discover]);
        assert!(row.description.is_none() && row.unread_count.is_none() && row.avatar.is_none());
        assert!(
            row.display_name
                .ends_with(row.instance.key.instance_id.as_str())
        );
    }
    let exact = first
        .read_persistent_uia_presentation(AssistantInstanceId::parse("alpha")?)
        .await?;
    assert_eq!(exact.description.as_deref(), Some("private description"));
    assert_eq!(exact.unread_count, Some(11));
    assert_eq!(exact.capabilities, [Discover, ReadConversation]);
    let empty = other_owner
        .discover_persistent_uias(Default::default())
        .await?;
    assert!(empty.entries.is_empty() && empty.next.is_none());
    let foreign_page = another_tenant
        .discover_persistent_uias(Default::default())
        .await?;
    assert_eq!(ids(&foreign_page), ["foreign"]);

    let mut request = DiscoveryRequest {
        cursor: None,
        limit: 1u16.try_into()?,
    };
    let one = first.discover_persistent_uias(request.clone()).await?;
    assert_eq!(ids(&one), ["alpha"]);
    assert!(one.next.is_some());
    request.cursor = one.next.clone();
    // Both devices see the same IDs. A cursor is still scoped to its viewer.
    assert!(matches!(
        second.discover_persistent_uias(request.clone()).await,
        Err(HostError::Revoked)
    ));
    grant(1).grant(&b, None, Timestamp::MAX, &[Discover])?;
    assert_eq!(
        ids(&second.discover_persistent_uias(Default::default()).await?),
        ["alpha", "bravo", "delta"]
    );
    let reconnected = phone(&fx.host, &a, 905).await?;
    let next = reconnected
        .discover_persistent_uias(request.clone())
        .await?;
    assert_eq!(ids(&next), ["delta"]);
    assert!(next.next.is_none());
    assert!(matches!(
        first
            .discover_persistent_uias(DiscoveryRequest {
                cursor: Some(DiscoveryCursor::try_from("unknown".to_owned())?),
                ..Default::default()
            })
            .await,
        Err(HostError::Revoked)
    ));

    directory.revoke_first.store(true, Ordering::SeqCst);
    assert!(matches!(
        first.discover_persistent_uias(Default::default()).await,
        Err(HostError::Revoked)
    ));
    assert!(matches!(
        first.discover_persistent_uias(request).await,
        Err(HostError::Revoked)
    ));
    assert_eq!(
        ids(&first.discover_persistent_uias(Default::default()).await?),
        ["delta"]
    );
    Ok(())
}

#[tokio::test]
async fn discovery_cursors_bind_config_and_definition_across_all_visible_pages() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let a = member("phone", "alice", "one", 1)?;
    let directory = mount(
        &fx.host,
        root.path(),
        vec![a.clone()],
        &[("alpha", 0), ("delta", 0)],
    )?;
    for (_, store) in &directory.stores {
        store.grant(&a, None, Timestamp::MAX, &[Discover])?;
    }
    let client = phone(&fx.host, &a, 907).await?;
    let first = DiscoveryRequest {
        cursor: None,
        limit: 1u16.try_into()?,
    };
    let page = client.discover_persistent_uias(first.clone()).await?;
    assert_eq!(ids(&page), ["alpha"]);
    assert_eq!(page.entries[0].config_revision, NonZeroU64::MIN);
    let alpha = &page.entries[0].instance;
    let mut more = DiscoveryRequest {
        cursor: Some(page.next.ok_or("missing first cursor")?),
        ..first.clone()
    };

    // The device grants and exact instances stay unchanged throughout.
    let revision = NonZeroU64::new(2).ok_or("revision")?;
    directory
        .catalog()?
        .get_mut(alpha)
        .ok_or("alpha")?
        .config_revision = revision;
    assert!(matches!(
        client.discover_persistent_uias(more.clone()).await,
        Err(HostError::Revoked)
    ));
    let fresh = client.discover_persistent_uias(first.clone()).await?;
    assert_eq!(ids(&fresh), ["alpha"]);
    assert!(&fresh.entries[0].instance == alpha);
    assert_eq!(fresh.entries[0].config_revision, revision);
    more.cursor = Some(fresh.next.ok_or("missing refreshed cursor")?);

    // Re-verification alone must still allow the next page.
    directory
        .catalog()?
        .get_mut(alpha)
        .ok_or("alpha")?
        .last_verified_unix = revision;
    let tail = client.discover_persistent_uias(more.clone()).await?;
    assert_eq!(ids(&tail), ["delta"]);
    assert!(tail.next.is_none());
    let delta = &tail.entries[0].instance;
    let digest = ContentDigest::of(b"changed definition");
    assert_ne!(tail.entries[0].definition.digest, digest);
    directory
        .catalog()?
        .get_mut(delta)
        .ok_or("delta")?
        .definition
        .digest = digest;
    assert!(matches!(
        client.discover_persistent_uias(more.clone()).await,
        Err(HostError::Revoked)
    ));
    let current = client.discover_persistent_uias(first.clone()).await?;
    assert_eq!(ids(&current), ["alpha"]);
    assert_eq!(current.entries[0].config_revision, revision);
    more.cursor = Some(current.next.ok_or("missing current cursor")?);
    let tail = client.discover_persistent_uias(more.clone()).await?;
    assert_eq!(ids(&tail), ["delta"]);
    assert_eq!(tail.entries[0].definition.digest, digest);
    assert!(tail.next.is_none());

    // A mounted, granted instance without a current presentation disappears.
    directory.catalog()?.remove(alpha).ok_or("alpha")?;
    assert!(matches!(
        client.discover_persistent_uias(more).await,
        Err(HostError::Revoked)
    ));
    let remaining = client.discover_persistent_uias(first).await?;
    assert_eq!(ids(&remaining), ["delta"]);
    assert!(remaining.next.is_none());
    assert!(matches!(
        client
            .read_persistent_uia_presentation(alpha.key.instance_id.clone())
            .await,
        Err(HostError::NotFound)
    ));
    Ok(())
}

#[tokio::test]
async fn discovery_pages_fit_the_frame_and_include_each_visible_id_once() -> TestResult {
    let fx = fixture()?;
    let root = tempfile::tempdir()?;
    let a = member("phone", "alice", "one", 1)?;
    let names = (0..harw_protocol::uia::MAX_PROFILE_ASSISTANTS)
        .map(|index| format!("uia-{index:02}"))
        .collect::<Vec<_>>();
    let keys = names
        .iter()
        .rev()
        .map(|name| (name.as_str(), 0))
        .collect::<Vec<_>>();
    let directory = mount(&fx.host, root.path(), vec![a.clone()], &keys)?;
    for (_, store) in &directory.stores {
        store.grant(&a, None, Timestamp::MAX, &[Discover])?;
    }
    let client = phone(&fx.host, &a, 906).await?;
    let mut request = DiscoveryRequest::default();
    let mut seen = Vec::new();
    for _ in 0..keys.len() {
        let page = client.discover_persistent_uias(request.clone()).await?;
        page.validate_for(&request)?;
        assert!(serde_json::to_vec(&page)?.len() <= 6_800);
        assert!(page.entries.len() < keys.len());
        seen.extend(ids(&page).into_iter().map(str::to_owned));
        request.cursor = page.next;
        if request.cursor.is_none() {
            break;
        }
    }
    assert!(request.cursor.is_none());
    assert_eq!(seen, names);
    Ok(())
}
