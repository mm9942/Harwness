use super::*;
use crate::{
    plan_status::{Grant, Selection},
    session_listener::PEERS_FILE,
    session_serve::private_dir,
    session_serve_remote::tests::fixture_key,
};
use harw_node_listener::identity::REGISTRY_FILE;
use harw_plan::{FilePlanStore, PlanId, PlanStore};
use harw_session_host::{ConnectionId, caps_for_tier, gateway_caps_for_tier};
use harw_types::{
    ApprovalActor, AuthStrength, DeviceId, IngressSurface, Principal, PrincipalKind, SessionId,
    TenantId, TrustZone,
};
use jiff::{SignedDuration, Timestamp};
use std::fs;

type Test = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn grant(root: &Path) -> Result<lease::Lease, Box<dyn std::error::Error + Send + Sync>> {
    let issued = Timestamp::now();
    Ok(lease::Lease {
        grant: Grant {
            session_id: SessionId::new(),
            workspace: root.to_owned(),
            selection: Selection {
                goal: Some("selected".into()),
                plan: None,
                board: None,
            },
            digest: ContentDigest::of(b"selected rows").to_string(),
            alias_key: [4; 32],
            host_epoch: 7,
            expires_at: issued.checked_add(SignedDuration::from_secs(60))?,
        },
        recipient: ContentDigest::of(b"recipient"),
        generation: 1,
        created: issued,
        issued,
    })
}

#[test]
fn finite_lease_excludes_replacement_and_stale_bytes() -> Test {
    let root = tempfile::tempdir()?;
    let dir = File::open(root.path())?;
    let mut row = grant(root.path())?;
    assert!(lease::Read::open(&dir).is_err());
    let held = lease::publish(&dir, &row)?;
    let read = lease::Read::open(&dir)?;
    assert_eq!(read.lease.recipient, row.recipient);
    assert!(lease::publish(&dir, &row).is_err());
    drop(read);
    drop(held);
    fs::write(
        root.path().join(".plan-status-v1.json"),
        serde_json::to_vec(&row)?,
    )?;
    assert!(lease::Read::open(&dir).is_err());
    assert!(row.live(row.grant.expires_at).is_err());
    assert!(
        row.live(row.issued.checked_sub(SignedDuration::from_secs(1))?)
            .is_err()
    );
    row.grant.selection.board = Some("unscoped".into());
    assert!(row.live(row.issued).is_err());
    row.grant.selection.board = None;
    row.grant.host_epoch = 0;
    assert!(row.live(row.issued).is_err());
    Ok(())
}

#[test]
fn owner_device_membership_workspace_epoch_and_pins_are_independent() -> Test {
    let root = tempfile::tempdir()?;
    let home = root.path().canonicalize()?.join("home");
    let remote = remote_state_dir(&home)?;
    let cwd = home.join("project");
    private_dir(&remote)?;
    private_dir(&cwd)?;
    let directory = open_private(&remote)?;
    let key = [7; harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN];
    let fingerprint = harw_node_transport::node_key_fingerprint(&key).ok_or("fingerprint")?;
    let pins = format!("endpoint|{}\n", data_encoding::HEXLOWER.encode(&key));
    let mut config = RemoteServeConfig::new(remote.parent().ok_or("state")?, &home, &cwd);
    config.peer_pins_digest = Some(*blake3::hash(pins.as_bytes()).as_bytes());
    fixture_key(&remote.join(PEERS_FILE), pins.as_bytes())?;
    fixture_key(
        &remote.join(REGISTRY_FILE),
        b"endpoint|phone|tenant|owner|active|Test\n",
    )?;
    fixture_key(&remote.join("user-device-membership-v1.lock"), b"")?;
    let members = serde_json::json!({"version":1,"revision":1,"bindings":[{
        "user":"u_10000000000000000000000000000000",
        "device":{"node":"endpoint","device":"phone","tenant":"tenant","fingerprint":fingerprint},
        "issued_revision":1,"revoked_revision":null
    }]});
    fixture_key(
        &remote.join("user-device-membership-v1.json"),
        &serde_json::to_vec(&members)?,
    )?;
    let members = Arc::new(Registry::open(remote.clone())?);
    let device = DeviceId::try_from_str("phone")?;
    let member = members.owner_provisioning_membership(&device)?;
    let owner = Owner {
        node: NodeId::try_from_str("gateway")?,
        key: [9; 32],
        profile: harw_home::active_profile_name(&home),
    };
    let mut row = grant(&cwd)?;
    row.recipient = owner.recipient(&home, &directory, &member, &cwd)?;
    let mut altered = member.clone();
    altered.issued_revision += 1;
    assert_ne!(
        row.recipient,
        owner.recipient(&home, &directory, &altered, &cwd)?
    );
    let source = Source {
        pins: Arc::new(PeerPolicyGate::open(&config)?),
        owner,
        directory,
        home,
        members,
        cwd: cwd.clone(),
        share: SharePlan::off(),
    };
    let mut caps =
        caps_for_tier(PermissionTier::Owner).with(gateway_caps_for_tier(PermissionTier::Owner));
    caps.approve = false;
    let identity = ClientIdentity {
        principal: Principal::trusted_ingress(
            PrincipalKind::Human,
            "device:phone".to_owned(),
            IngressSurface::Gateway,
            PermissionTier::Owner,
        ),
        tenant: Some(member.tenant.clone()),
        device: Some(device),
        caps,
        authenticated_node: Some(member.node.clone()),
        authenticated_key_fingerprint: Some(fingerprint),
        actor: ApprovalActor::Operator {
            id: "device:phone".into(),
        },
        label: "Test".into(),
        zone: TrustZone::Remote,
        strength: AuthStrength::MutualTls,
        connection: ConnectionId::next(),
        agent: None,
    };
    let select = |row: &mut lease::Lease| -> Test {
        fs::create_dir_all(cwd.join(".harw"))?;
        fs::write(
            cwd.join(".harw/config.toml"),
            "[tools.plan]\nenabled = true\npersist = true\n",
        )?;
        let plans = FilePlanStore::new(cwd.join(".harw/plans/default"))?;
        plans.create_for_tenant(
            PlanId::new("selected"),
            "Fixture".into(),
            Some(member.tenant.clone()),
            "human:fixture",
        )?;
        harw_home::trust_project(&source.home, &cwd)?;
        row.grant.selection = Selection {
            goal: None,
            plan: Some("selected".into()),
            board: None,
        };
        row.grant.digest = with_selection(
            &source.home,
            &source.owner.profile,
            &cwd,
            Some(&member.tenant),
            &row.grant.selection,
            &row.grant.alias_key,
            |rows| Ok(rows.digest),
        )?;
        Ok(())
    };
    select(&mut row)?;
    assert!(!source.admitted(&identity, 7));
    let held = lease::publish(&source.directory, &row)?;
    assert!(source.admitted(&identity, 7));
    assert!(!source.admitted(&identity, 8));
    let mut wrong = identity.clone();
    wrong.tenant = Some(TenantId::try_from_str("foreign")?);
    assert!(!source.admitted(&wrong, 7));
    wrong = identity.clone();
    wrong.authenticated_key_fingerprint = Some([8; 32]);
    assert!(!source.admitted(&wrong, 7));
    let moved = cwd.with_file_name("previous");
    fs::rename(&cwd, &moved)?;
    private_dir(&cwd)?;
    assert!(!source.admitted(&identity, 7));
    drop(held);
    row.recipient = source
        .owner
        .recipient(&source.home, &source.directory, &member, &cwd)?;
    let old_digest = row.grant.digest.clone();
    select(&mut row)?;
    let current_digest = std::mem::replace(&mut row.grant.digest, old_digest);
    let stale = lease::publish(&source.directory, &row)?;
    assert!(!source.admitted(&identity, 7));
    drop(stale);
    row.grant.digest = current_digest;
    let _next = lease::publish(&source.directory, &row)?;
    assert!(source.admitted(&identity, 7));
    let replacement = remote.join("rotated");
    fixture_key(&replacement, pins.as_bytes())?;
    fs::rename(replacement, remote.join(PEERS_FILE))?;
    assert!(!source.admitted(&identity, 7));
    Ok(())
}
