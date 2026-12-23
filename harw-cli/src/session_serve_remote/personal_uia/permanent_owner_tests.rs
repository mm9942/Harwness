//! A grant until revocation follows the Owner tier of its enrolled device.

use std::{
    fs::{self, DirBuilder, OpenOptions, Permissions},
    io::Write as _,
    os::unix::fs::{DirBuilderExt as _, PermissionsExt as _},
};

use harw_node_listener::{DeviceRecord, RegistryIdentityMapper};
use harw_protocol::uia::AssistantInstanceKey;
use harw_session_host::uia_grants::{AssistantMembershipGate, UNTIL_REVOKED};
use harw_types::{DeviceId, PermissionTier, TenantId};
use jiff::SignedDuration;

use super::*;
use crate::{session_listener::PEERS_FILE, session_serve_remote::tests::fixture_key};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const CAPABILITIES: [AssistantCapability; 5] = [
    AssistantCapability::Discover,
    AssistantCapability::ReadConversation,
    AssistantCapability::SendMessage,
    AssistantCapability::ObserveActivity,
    AssistantCapability::ReadPersonaRevision,
];
/// One send, one delivery for each capability and one notebook delivery.
const ATTEMPTS: usize = CAPABILITIES.len() + 2;

/// Reaches the tier check where the real authority would refuse earlier.
struct Admitted;

impl AssistantMembershipGate for Admitted {
    fn with_current_member(
        &self,
        _member: &VerifiedUserMembership,
        operation: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        operation()
    }
}

struct Fixture {
    root: tempfile::TempDir,
    devices: DeviceRegistry,
    members: Arc<Registry>,
    member: VerifiedUserMembership,
    instance: AssistantInstanceRef,
}

impl Fixture {
    /// One enrolled Owner device with a pinned key and an issued membership.
    fn new() -> TestResult<Self> {
        let root = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir()?;
        let key = [7; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
        let fingerprint = node_key_fingerprint(&key).ok_or("fingerprint")?;
        let pins = format!("endpoint|{}\n", data_encoding::HEXLOWER.encode(&key));
        fixture_key(&root.path().join(PEERS_FILE), pins.as_bytes())?;
        fixture_key(&root.path().join("user-device-membership-v1.lock"), b"")?;
        let bindings = serde_json::json!({"version":1,"revision":1,"bindings":[{
            "user":"u_10000000000000000000000000000000",
            "device":{"node":"endpoint","device":"phone","tenant":"tenant","fingerprint":fingerprint},
            "issued_revision":1,"revoked_revision":null
        }]});
        fixture_key(
            &root.path().join("user-device-membership-v1.json"),
            &serde_json::to_vec(&bindings)?,
        )?;
        let device = DeviceId::try_from_str("phone")?;
        let devices = DeviceRegistry::new(root.path());
        devices.enroll(&DeviceRecord {
            node_id: NodeId::try_from_str("endpoint")?,
            device: device.clone(),
            tenant: TenantId::try_from_str("tenant")?,
            tier: PermissionTier::Owner,
            revoked: false,
            label: "fixture".into(),
            approve_optin: false,
        })?;
        let members = Arc::new(Registry::open(root.path().to_path_buf())?);
        let member = members.owner_provisioning_membership(&device)?;
        let node = NodeId::try_from_str("gateway")?;
        let instance = AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: member.tenant.clone(),
                    user_id: member.user_id.clone(),
                },
                instance_id: AssistantInstanceId::parse("uia-example")?,
            },
            coordinator: CoordinatorRef {
                node,
                key_fingerprint: [2; 32],
                epoch: NonZeroU64::MIN,
            },
        };
        Ok(Self {
            root,
            devices,
            members,
            member,
            instance,
        })
    }

    /// The mounted fleet with one grant for the enrolled device.
    fn fleet(
        &self,
        gate: Arc<dyn AssistantMembershipGate>,
        expires_at: Timestamp,
    ) -> TestResult<(FleetGrants, NonZeroU64)> {
        let directory = self.root.path().join("grants");
        DirBuilder::new().mode(0o700).create(&directory)?;
        let store = PersonalUiaGrantStore::open(&directory, self.instance.clone(), gate)?;
        let revision = store.grant(&self.member, None, expires_at, &CAPABILITIES)?;
        let fleet = FleetGrants {
            stores: HashMap::from([(self.instance.clone(), store)]),
            remote: self.root.path().to_path_buf(),
        };
        Ok((fleet, revision))
    }

    /// Try every guarded operation under the carrier's shared policy guard.
    /// The guard ends here, so the caller can change the registry afterwards.
    fn attempts(
        &self,
        fleet: &FleetGrants,
        revision: NonZeroU64,
        expires_at: Timestamp,
    ) -> TestResult<(Vec<Result<(), HostError>>, usize)> {
        let _policy = RegistryIdentityMapper::new(self.root.path())
            .try_lock_human_policy()
            .map_err(|_| "policy")?;
        let (instance, member) = (&self.instance, &self.member);
        let mut effects = 0;
        let mut effect = || -> Result<(), HostError> {
            effects += 1;
            Ok(())
        };
        let mut results =
            vec![fleet.with_current_send(instance, member, revision, expires_at, &mut effect)];
        for capability in CAPABILITIES {
            results.push(fleet.with_current_delivery(
                instance,
                member,
                revision,
                expires_at,
                capability,
                &mut effect,
            ));
        }
        results.push(fleet.with_current_notebook_delivery(
            instance,
            member,
            revision,
            expires_at,
            &mut effect,
        ));
        Ok((results, effects))
    }

    fn assert_works(
        &self,
        fleet: &FleetGrants,
        revision: NonZeroU64,
        expires_at: Timestamp,
    ) -> TestResult {
        let grant = fleet
            .current_grant(&self.instance, &self.member)?
            .ok_or("missing grant")?;
        assert_eq!((grant.revision, grant.expires_at), (revision, expires_at));
        let (results, effects) = self.attempts(fleet, revision, expires_at)?;
        assert_eq!(results.len(), ATTEMPTS);
        assert!(results.iter().all(Result::is_ok));
        assert_eq!(effects, ATTEMPTS);
        Ok(())
    }

    /// The device has no grant and no attempt reaches its effect.
    fn assert_revoked(
        &self,
        fleet: &FleetGrants,
        revision: NonZeroU64,
        expires_at: Timestamp,
    ) -> TestResult {
        assert!(fleet.current_grant(&self.instance, &self.member)?.is_none());
        let (results, effects) = self.attempts(fleet, revision, expires_at)?;
        assert_eq!(results.len(), ATTEMPTS);
        assert!(
            results
                .iter()
                .all(|result| matches!(result, Err(HostError::Revoked)))
        );
        assert_eq!(effects, 0);
        Ok(())
    }

    /// The registry is unavailable, which is not reported as a missing grant.
    fn assert_unavailable(&self, fleet: &FleetGrants, revision: NonZeroU64) -> TestResult {
        assert!(matches!(
            fleet.current_grant(&self.instance, &self.member),
            Err(HostError::Storage(_))
        ));
        let (results, effects) = self.attempts(fleet, revision, UNTIL_REVOKED)?;
        assert_eq!(results.len(), ATTEMPTS);
        assert!(
            results
                .iter()
                .all(|result| matches!(result, Err(HostError::Storage(_))))
        );
        assert_eq!(effects, 0);
        Ok(())
    }

    fn append_malformed_line(&self) -> TestResult {
        OpenOptions::new()
            .append(true)
            .open(self.devices.path())?
            .write_all(b"malformed\n")?;
        Ok(())
    }
}

fn in_ten_minutes() -> TestResult<Timestamp> {
    Ok(Timestamp::now().checked_add(SignedDuration::from_secs(600))?)
}

#[test]
fn permanent_grant_follows_the_owner_tier_of_its_device() -> TestResult {
    let fixture = Fixture::new()?;
    let device = &fixture.member.device;
    let (fleet, revision) = fixture.fleet(fixture.members.clone(), UNTIL_REVOKED)?;
    fixture.assert_works(&fleet, revision, UNTIL_REVOKED)?;

    fixture
        .devices
        .set_tier(device, PermissionTier::Maintainer)?;
    fixture.assert_revoked(&fleet, revision, UNTIL_REVOKED)?;

    fixture.devices.set_tier(device, PermissionTier::Owner)?;
    fixture.assert_works(&fleet, revision, UNTIL_REVOKED)?;

    assert_eq!(fixture.devices.mark_revoked(device)?, 1);
    fixture.assert_revoked(&fleet, revision, UNTIL_REVOKED)
}

#[test]
fn timed_grant_is_unaffected_by_a_downgrade() -> TestResult {
    let fixture = Fixture::new()?;
    let device = &fixture.member.device;
    let timed = in_ten_minutes()?;
    let (fleet, revision) = fixture.fleet(fixture.members.clone(), timed)?;
    fixture.assert_works(&fleet, revision, timed)?;

    fixture
        .devices
        .set_tier(device, PermissionTier::Maintainer)?;
    fixture.assert_works(&fleet, revision, timed)?;

    assert_eq!(fixture.devices.mark_revoked(device)?, 1);
    fixture.assert_revoked(&fleet, revision, timed)
}

#[test]
fn unreadable_registry_fails_closed_and_is_not_a_missing_grant() -> TestResult {
    let fixture = Fixture::new()?;
    let (fleet, revision) = fixture.fleet(Arc::new(Admitted), UNTIL_REVOKED)?;
    fixture.assert_works(&fleet, revision, UNTIL_REVOKED)?;
    fixture.append_malformed_line()?;
    fixture.assert_unavailable(&fleet, revision)?;
    fs::remove_file(fixture.devices.path())?;
    fs::create_dir(fixture.devices.path())?;
    fixture.assert_unavailable(&fleet, revision)?;

    // A timed grant never reads the registry for its tier.
    let timed = in_ten_minutes()?;
    let replaced = fleet.stores[&fixture.instance].grant(
        &fixture.member,
        Some(revision),
        timed,
        &CAPABILITIES,
    )?;
    fixture.assert_works(&fleet, replaced, timed)?;

    // The real membership authority refuses an unreadable registry earlier.
    let fixture = Fixture::new()?;
    let (fleet, revision) = fixture.fleet(fixture.members.clone(), UNTIL_REVOKED)?;
    fixture.assert_works(&fleet, revision, UNTIL_REVOKED)?;
    fixture.append_malformed_line()?;
    fixture.assert_revoked(&fleet, revision, UNTIL_REVOKED)
}
