//! Optional native enrollment using the existing pinned SDK connection.
//! Registration stays in Rust; Kotlin receives only a reference into this index.
use super::*;
use harwness_sdk::{ConnectionProfile, NodeContext, RemoteHarwness, RemoteSource};
use std::{collections::BTreeMap, sync::RwLock};

pub enum Route { DirectOptIn, OnionOnly }

pub struct NodeEnrollment {
    client: RemoteHarwness,
    approvals: RwLock<BTreeMap<u64, Approval>>,
}

impl NodeEnrollment {
    /// Use an already-enrolled signer and previously approved profile.
    /// Never accept host locators, public keys or identities over UniFFI.
    pub async fn connect(context: &NodeContext, profile: &ConnectionProfile,
                         fingerprint: [u8; 32], route: Route) -> Option<Arc<Self>> {
        if fingerprint == [0; 32] { return None; }
        let builder = RemoteHarwness::builder();
        let client = match route {
            Route::DirectOptIn => builder.direct(context, profile),
            Route::OnionOnly => builder.onion(context, profile),
        }.connect().await.ok()?;
        let source = client.source();
        if source.is_local() || source.node_id() != Some(profile.node_id())
            || source.key_fingerprint() != Some(&fingerprint) { return None; }
        Some(Arc::new(Self { client, approvals: RwLock::new(BTreeMap::new()) }))
    }

    pub fn client(&self) -> &RemoteHarwness { &self.client }

    /// Called by the trusted registration owner with the live port, grant
    /// and source from the SAME connection. RemoteSource equality compares
    /// connection identity, not a hostname. It alone cannot attest the app.
    pub fn register(&self, source: &RemoteSource, reference: u64, approval: Approval) -> bool {
        if self.client.source() != source || reference == 0 || !approval.grant.current()
            || approval.binding == [0; 32] || approval.partition == [0; 32] { return false; }
        let Ok(mut map) = self.approvals.write() else { return false; };
        if map.len() >= 1024 || map.contains_key(&reference) { return false; }
        map.insert(reference, approval);
        true
    }
}

impl Enrollment for NodeEnrollment {
    fn resolve(&self, reference: u64, _restore: bool) -> Option<Approval> {
        let approval = self.approvals.read().ok()?.get(&reference)?.clone();
        approval.grant.current().then_some(approval)
    }
}
