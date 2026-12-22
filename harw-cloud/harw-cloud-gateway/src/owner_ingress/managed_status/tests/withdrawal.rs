//! Exercise the real report and signed pair dispatchers over pinned, in-memory
//! NodeTransport streams. Pause only the handoff of the Hub's proof channel.

use std::{
    future::Future,
    pin::Pin,
    sync::{Mutex, atomic::AtomicUsize},
};

use harw_node_transport::{full_body, node_key_fingerprint};
use harw_protocol::onion_rollover::hub_observer::genesis_status::{
    GENESIS_OWNER_STATUS_PAIR_PATH, GenesisStatusPairRequest, MAX_GENESIS_STATUS_PAIR_BYTES,
};
use http::{StatusCode, header};
use tokio::sync::Notify;

use super::*;
use crate::{
    owner_direct_link::OwnerDirectLinks,
    owner_placement::tests::{RequestCounter, node, test_channel},
    owner_placement_listener::serve_test_placements,
    owner_process_proof::managed_status::signed_status_for_keys,
    owner_proof_exchange::{json_request, test_proof_link},
    owner_session_grants::{
        DirectObserveMembership, DirectObserveMembershipSource, ExplicitDirectObserveGrants,
    },
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Phone(Digest);

impl DirectObserveMembershipSource for Phone {
    fn resolve_current(
        &self,
        caller: &AuthenticatedPeer,
        key: Digest,
    ) -> Option<DirectObserveMembership> {
        (caller.node_id.as_str() == "phone" && key == self.0).then(|| DirectObserveMembership {
            tenant: "tenant".into(),
            device: "device".into(),
            authenticated_node: "phone".into(),
            key_fingerprint: self.0,
            issued_revision: NonZeroU64::MIN,
        })
    }
}

fn grants(dir: &PrivateTestDir, phone: Digest) -> TestResult<ExplicitDirectObserveGrants> {
    let policy = serde_json::to_vec(&serde_json::json!({
        "schema": "harw.hub.owner-observe-grants", "version": 1, "revision": 1,
        "grants": [{
            "tenant": "tenant", "session": "session", "device": "device", "node": "phone",
            "key_fingerprint": phone, "membership_revision": 1
        }]
    }))?;
    harw_fsutil::write_atomic(
        &dir.0.join("owner-observe-grants-v1.json"),
        &policy,
        harw_fsutil::AtomicWriteOptions::private(),
    )?;
    let hash = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &policy);
    Ok(ExplicitDirectObserveGrants::open(
        &dir.0,
        NonZeroU64::MIN,
        hash.as_ref().try_into()?,
        Arc::new(Phone(phone)),
    )?)
}

struct Floor {
    evidence: ManagedStatusEvidence,
    withdrawn: AtomicBool,
    reads: AtomicUsize,
    refusals: AtomicUsize,
}

impl ManagedStatusSource for Floor {
    fn current(&self) -> Result<ManagedStatusEvidence, HubIngressError> {
        if self.withdrawn.load(Ordering::Acquire) {
            self.refusals.fetch_add(1, Ordering::AcqRel);
            return Err(HubIngressError::Forbidden);
        }
        self.reads.fetch_add(1, Ordering::AcqRel);
        let floor = &self.evidence;
        Ok(ManagedStatusEvidence {
            scope: floor.scope.clone(),
            client_scope: floor.client_scope.clone(),
            client_authority: floor.client_authority,
            checkpoint: floor.checkpoint.clone(),
            checkpoint_id: floor.checkpoint_id,
            observer_key: floor.observer_key.clone(),
            observer_signature: floor.observer_signature.clone(),
        })
    }
}

struct PendingOpen {
    link: Mutex<Option<Box<dyn OwnerPlacementProofLink>>>,
    opens: AtomicUsize,
    entered: Notify,
    resume: Notify,
}

type ProofOpen<'a> = Pin<
    Box<dyn Future<Output = Result<Box<dyn OwnerPlacementProofLink>, HubIngressError>> + Send + 'a>,
>;

impl OwnerPlacementProofExchange for PendingOpen {
    fn open<'a>(&'a self, plan: &'a DirectOwnerStatusPlan) -> ProofOpen<'a> {
        Box::pin(async move {
            self.opens.fetch_add(1, Ordering::AcqRel);
            let link = self
                .link
                .lock()
                .map_err(|_| HubIngressError::Unavailable)?
                .take()
                .ok_or(HubIngressError::Unavailable)?;
            let channel = link.channel();
            assert!(channel.is_dialer());
            assert_eq!(channel.peer().node_id.as_str(), plan.owner_node());
            assert_eq!(
                channel.verified_peer_key_fingerprint(),
                node_key_fingerprint(plan.public_node_key())
            );
            self.entered.notify_one();
            self.resume.notified().await;
            assert!(link.channel().is_live());
            Ok(link)
        })
    }
}

#[tokio::test]
async fn withdrawal_during_proof_open_refuses_the_pending_managed_pair() -> TestResult {
    let dir = PrivateTestDir::create()?;
    let owner = node("owner", 1)?;
    let hub = node("hub", 2)?;
    let phone = node("phone", 3)?;
    let phone_key = node_key_fingerprint(&phone.identity.public_key).ok_or("phone key")?;
    let signed = signed_status_for_keys(
        owner.identity.public_key.as_slice().try_into()?,
        node_key_fingerprint(&hub.identity.public_key).ok_or("hub key")?,
        phone_key,
    )?;
    let link = ConfiguredOwnerDirectLink::new_onion(
        signed.checkpoint.owner_route.locator.parse()?,
        owner.identity.clone(),
    )?;
    let evidence = ManagedStatusEvidence {
        client_authority: signed.scope.client_authority_key,
        checkpoint_id: signed
            .checkpoint
            .commitment(&signed.scope)
            .map_err(|_| "checkpoint")?,
        scope: signed.scope,
        client_scope: signed.client_scope,
        checkpoint: signed.checkpoint,
        observer_key: signed.observer_public.into(),
        observer_signature: signed.observer_signature,
    };
    let requested = evidence.verify(&signed.pin)?.stamp().client();
    let floor = Arc::new(Floor {
        evidence,
        withdrawn: AtomicBool::new(false),
        reads: AtomicUsize::new(0),
        refusals: AtomicUsize::new(0),
    });
    let directory = OwnerDirectory::provision(&dir.0.join("owners"))?;
    let fence = directory.assign_initial(InitialOwner {
        tenant: "tenant",
        session_id: "session",
        node_id: "owner",
        host_instance: "instance",
        owner_epoch: 1,
    })?;
    let routes = HubOwnerRoutes::new(directory, |id: &str| {
        (id == "owner").then_some(NonZeroU64::MIN)
    });
    let source: Arc<dyn ManagedStatusSource> = floor.clone();
    let ingress = Arc::new(
        HubTransportIngress::new(routes, grants(&dir, phone_key)?)
            .with_owner_process_trust(OwnerProcessTrustSet::new(vec![signed.pin])?)
            .with_owner_direct_links(OwnerDirectLinks::new(vec![link])?)
            .with_managed_status_sources(BTreeMap::from([(fence.node_id.clone(), source)])),
    );

    let proof_requests = RequestCounter::default();
    let counter = proof_requests.clone();
    let proof = test_channel(&hub, &owner, |server, io| async move {
        server
            .serve_io(io, counter, owner_report::BODY_TIMEOUT)
            .await
    })
    .await?;
    let exchange = Arc::new(PendingOpen {
        link: Mutex::new(Some(test_proof_link(proof)?)),
        opens: AtomicUsize::new(0),
        entered: Notify::new(),
        resume: Notify::new(),
    });
    let serve = |server, io| serve_test_placements(server, io, ingress.clone(), exchange.clone());
    let mut reporter = test_channel(&owner, &hub, serve).await?;
    let mut device = test_channel(&phone, &hub, serve).await?;
    let bytes = owner_report::encode(&fence)?;
    let report = Request::post(owner_report::OWNER_REPORT_PATH)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, bytes.len().to_string())
        .body(full_body(bytes))?;
    assert_eq!(
        tokio::time::timeout(owner_report::BODY_TIMEOUT, reporter.send_request(report))
            .await??
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(floor.reads.load(Ordering::Acquire), 1);

    let reservation = OwnerObservationReservationId::from_bytes([13; 32]).ok_or("reservation")?;
    let pair = ManagedStatusPairRequest::new(
        serde_json::from_value(serde_json::json!(fence.session_id))?,
        &reservation,
        requested,
    )
    .ok_or("managed pair")?;
    let request = json_request(
        MANAGED_OWNER_STATUS_PAIR_PATH,
        &pair,
        MAX_MANAGED_STATUS_PAIR_BYTES,
    )?;
    let mut visit = std::pin::pin!(tokio::time::timeout(
        crate::owner_ingress::OBSERVATION_PREFLIGHT,
        device.send_request(request),
    ));
    tokio::select! {
        () = exchange.entered.notified() => {},
        early = &mut visit => {
            let code = early??.status();
            return Err(format!("managed pair returned {code} before opening the proof channel").into());
        }
    }
    // The report and this visit each passed the signed floor independently.
    assert_eq!(floor.reads.load(Ordering::Acquire), 2);
    assert_eq!(floor.refusals.load(Ordering::Acquire), 0);
    floor.withdrawn.store(true, Ordering::Release);
    exchange.resume.notify_one();

    let response = visit.await??;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(response.into_body().collect().await?.to_bytes().is_empty());
    assert_eq!(floor.refusals.load(Ordering::Acquire), 1);
    assert_eq!(exchange.opens.load(Ordering::Acquire), 1);
    assert_eq!(proof_requests.count(), 0);
    assert!(
        ingress
            .presign
            .try_lock()
            .map_err(|_| "presign lock")?
            .is_empty()
    );
    assert!(
        ingress
            .placement_lookups
            .try_lock()
            .map_err(|_| "lookup lock")?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn first_commit_during_proof_open_refuses_the_pending_genesis_pair() -> TestResult {
    let dir = PrivateTestDir::create()?;
    let owner = node("owner", 1)?;
    let hub = node("hub", 2)?;
    let phone = node("phone", 3)?;
    let owner_key: [u8; ML_DSA_65_PUBLIC_KEY_LEN] =
        owner.identity.public_key.as_slice().try_into()?;
    let hub_key = node_key_fingerprint(&hub.identity.public_key).ok_or("hub key")?;
    let phone_key = node_key_fingerprint(&phone.identity.public_key).ok_or("phone key")?;
    let signed = signed_genesis_for_keys(owner_key, hub_key, phone_key)?;
    let later = signed_status_for_keys(owner_key, hub_key, phone_key)?;
    let managed = ManagedStatusStamp::from_checkpoint(&later.scope, &later.checkpoint)
        .map_err(|_| "managed stamp")?
        .client();
    let link = ConfiguredOwnerDirectLink::new_onion(
        signed.proof.genesis_route.locator.parse()?,
        owner.identity.clone(),
    )?;
    let (floor, pin) = GenesisFloor::new(signed)?;
    let requested = floor.stamp()?.client();
    let floor = Arc::new(floor);
    let directory = OwnerDirectory::provision(&dir.0.join("owners"))?;
    let fence = directory.assign_initial(InitialOwner {
        tenant: "tenant",
        session_id: "session",
        node_id: "owner",
        host_instance: "instance",
        owner_epoch: 1,
    })?;
    let routes = HubOwnerRoutes::new(directory, |id: &str| {
        (id == "owner").then_some(NonZeroU64::MIN)
    });
    let source: Arc<dyn ManagedStatusSource> = floor.clone();
    let ingress = Arc::new(
        HubTransportIngress::new(routes, grants(&dir, phone_key)?)
            .with_owner_process_trust(OwnerProcessTrustSet::new(vec![pin])?)
            .with_owner_direct_links(OwnerDirectLinks::new(vec![link])?)
            .with_managed_status_sources(BTreeMap::from([(fence.node_id.clone(), source)])),
    );

    let proof_requests = RequestCounter::default();
    let counter = proof_requests.clone();
    let proof = test_channel(&hub, &owner, |server, io| async move {
        server
            .serve_io(io, counter, owner_report::BODY_TIMEOUT)
            .await
    })
    .await?;
    let exchange = Arc::new(PendingOpen {
        link: Mutex::new(Some(test_proof_link(proof)?)),
        opens: AtomicUsize::new(0),
        entered: Notify::new(),
        resume: Notify::new(),
    });
    let serve = |server, io| serve_test_placements(server, io, ingress.clone(), exchange.clone());
    let mut reporter = test_channel(&owner, &hub, serve).await?;
    let bytes = owner_report::encode(&fence)?;
    let report = Request::post(owner_report::OWNER_REPORT_PATH)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, bytes.len().to_string())
        .body(full_body(bytes))?;
    assert_eq!(
        tokio::time::timeout(owner_report::BODY_TIMEOUT, reporter.send_request(report))
            .await??
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(floor.reads.load(Ordering::Acquire), 1);

    // The managed route of the same Owner stays closed and opens nothing.
    let reservation = OwnerObservationReservationId::from_bytes([13; 32]).ok_or("reservation")?;
    let pair = ManagedStatusPairRequest::new(
        serde_json::from_value(serde_json::json!(fence.session_id))?,
        &reservation,
        managed,
    )
    .ok_or("managed pair")?;
    let request = json_request(
        MANAGED_OWNER_STATUS_PAIR_PATH,
        &pair,
        MAX_MANAGED_STATUS_PAIR_BYTES,
    )?;
    let mut device = test_channel(&phone, &hub, serve).await?;
    let refused = tokio::time::timeout(
        crate::owner_ingress::OBSERVATION_PREFLIGHT,
        device.send_request(request),
    )
    .await??;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(exchange.opens.load(Ordering::Acquire), 0);
    assert_eq!(floor.reads.load(Ordering::Acquire), 1);

    let pair = GenesisStatusPairRequest::new(
        serde_json::from_value(serde_json::json!(fence.session_id))?,
        &reservation,
        requested,
    )
    .ok_or("genesis pair")?;
    let request = json_request(
        GENESIS_OWNER_STATUS_PAIR_PATH,
        &pair,
        MAX_GENESIS_STATUS_PAIR_BYTES,
    )?;
    let mut device = test_channel(&phone, &hub, serve).await?;
    let mut visit = std::pin::pin!(tokio::time::timeout(
        crate::owner_ingress::OBSERVATION_PREFLIGHT,
        device.send_request(request),
    ));
    tokio::select! {
        () = exchange.entered.notified() => {},
        early = &mut visit => {
            let code = early??.status();
            return Err(format!("genesis pair returned {code} before opening the proof channel").into());
        }
    }
    assert_eq!(floor.reads.load(Ordering::Acquire), 2);
    assert_eq!(floor.refusals.load(Ordering::Acquire), 0);
    floor.withdrawn.store(true, Ordering::Release);
    exchange.resume.notify_one();

    let response = visit.await??;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(response.into_body().collect().await?.to_bytes().is_empty());
    assert_eq!(floor.refusals.load(Ordering::Acquire), 1);
    assert_eq!(exchange.opens.load(Ordering::Acquire), 1);
    assert_eq!(proof_requests.count(), 0);
    assert!(
        ingress
            .presign
            .try_lock()
            .map_err(|_| "presign lock")?
            .is_empty()
    );
    assert!(
        ingress
            .placement_lookups
            .try_lock()
            .map_err(|_| "lookup lock")?
            .is_empty()
    );
    Ok(())
}
