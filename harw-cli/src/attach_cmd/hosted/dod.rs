//! DoD authority remains the existing authenticated pinned Onion enrollment.

use std::path::PathBuf;
use std::sync::Arc;

use harw_node_transport::{LocalNode, TranscriptWrappedVerifier};
use harw_session_remote::{ConnectionProfile, OnionClientConfig, OnionConnector};
use harw_tui::hosted_dod::{DodFuture, HostedDodConnector, HostedDodSource};
use harw_types::ContentDigest;
use harwness_sdk::{DodAnswerIntent, DodChoice, DodClient, DodQuestion, DodReceipt, DodRecovery, DodSnapshot};

use super::super::{NodeRoute, Target, load_node_identity, resolve_target};

mod journal;

pub(in super::super) struct Connector {
    home: PathBuf,
    profile_dir: PathBuf,
    target: Target,
    profile: ConnectionProfile,
    binding: journal::Binding,
}

impl Connector {
    pub(in super::super) async fn load(home: PathBuf, target: &Target) -> Result<Self, String> {
        let Target::Node { alias, endpoint, expected_node, route: NodeRoute::OnionOnly } = target else {
            return Err("DoD requires a pinned Onion worker".into());
        };
        let profile_dir = crate::session_serve_remote::remote_state_dir(&home)?;
        let pins = crate::session_serve_remote::read_private_peer_pins(&profile_dir)?;
        let pin = selected_pin(&pins, expected_node)?;
        let profile = ConnectionProfile::from_json(&serde_json::json!({
            "version": 1,
            "label": alias,
            "server_node_id": expected_node,
            "server_public_key_hex": pin,
            "onion": endpoint,
        }).to_string()).map_err(display)?;
        let local = load_node_identity(&home).await?;
        let source = Self {
            home,
            profile_dir,
            target: Target::Node {
                alias: alias.clone(), endpoint: endpoint.clone(), expected_node: expected_node.clone(),
                route: NodeRoute::OnionOnly,
            },
            binding: journal::Binding {
                alias: alias.clone(),
                node: expected_node.clone(),
                pin: ContentDigest::of(profile.public_key()).to_string(),
                route: ContentDigest::of(endpoint.as_bytes()).to_string(),
                caller: caller(&local),
            },
            profile,
        };
        source.verify_profile()?;
        Ok(source)
    }

    fn verify_profile(&self) -> Result<String, String> {
        if crate::session_serve_remote::remote_state_dir(&self.home)? != self.profile_dir {
            return Err("The active enrollment changed".into());
        }
        let current = resolve_target(&crate::cli::AttachArgs {
            session: None, socket: None, host: Some(self.binding.alias.clone()),
        })?;
        if current != self.target {
            return Err("The pinned DoD worker changed".into());
        }
        let pins = crate::session_serve_remote::read_private_peer_pins(&self.profile_dir)?;
        let key = crate::session_listener::decode_hex(selected_pin(&pins, &self.binding.node)?)
            .ok_or("The pinned DoD key is invalid")?;
        if key.as_slice() != self.profile.public_key() {
            return Err("The pinned DoD worker key changed".into());
        }
        Ok(pins)
    }

    async fn verified_caller(&self) -> Result<LocalNode, String> {
        self.verify_profile()?;
        let local = load_node_identity(&self.home).await?;
        if caller(&local) != self.binding.caller {
            return Err("The enrolled DoD caller changed".into());
        }
        self.verify_profile()?;
        Ok(local)
    }
}

fn selected_pin<'a>(pins: &'a str, node: &str) -> Result<&'a str, String> {
    let mut keys = pins.lines().filter_map(|line| {
        let (id, key) = line.trim().split_once('|')?;
        (id.trim() == node).then_some(key.trim())
    });
    let key = keys.next().ok_or("The DoD worker has no pin")?;
    if keys.next().is_some() {
        return Err("The DoD worker pin is ambiguous".into());
    }
    Ok(key)
}

fn caller(local: &LocalNode) -> journal::Caller {
    journal::Caller {
        node: local.node_id().as_str().to_owned(),
        key_fingerprint: ContentDigest::of(&local.identity.public_key).to_string(),
    }
}

impl HostedDodConnector for Connector {
    fn alias(&self) -> &str { &self.binding.alias }
    fn node(&self) -> &str { &self.binding.node }

    fn dod(self: Arc<Self>) -> DodFuture<'static, Arc<dyn HostedDodSource>> {
        Box::pin(async move {
            let local = self.verified_caller().await?;
            let (peers, _) = crate::session_listener::parse_peers(&self.verify_profile()?);
            let root = self.profile_dir.join("attach-dod-tor-client");
            let state = root.join("state");
            let cache = root.join("cache");
            for path in [&root, &state, &cache] {
                crate::session_serve::private_dir(path)?;
            }
            let connector = OnionConnector::launch(local, Arc::new(TranscriptWrappedVerifier::new(peers)),
                &OnionClientConfig::new(state, cache)).map_err(display)?;
            let client = DodClient::from_pinned_connector(self.profile.clone(), connector);
            Ok(Arc::new(Source { scope: self, client }) as Arc<dyn HostedDodSource>)
        })
    }
}

struct Source {
    scope: Arc<Connector>,
    client: DodClient,
}

impl Source {
    fn journal(&self) -> Result<journal::Journal, String> {
        journal::Journal::open(&self.scope.profile_dir).map_err(display)
    }
}

impl HostedDodSource for Source {
    fn read(&self) -> DodFuture<'_, DodSnapshot> {
        Box::pin(async move {
            self.scope.verified_caller().await?;
            let snapshot = self.client.read().await.map_err(display)?;
            self.scope.verified_caller().await?;
            Ok(snapshot)
        })
    }

    fn prepare(&self, question: &DodQuestion, choice: DodChoice) -> Result<DodAnswerIntent, String> {
        self.scope.verify_profile()?;
        self.client.prepare_answer(question, choice).map_err(display)
    }

    fn answer(&self, intent: DodAnswerIntent) -> DodFuture<'_, DodReceipt> {
        Box::pin(async move {
            self.scope.verified_caller().await?;
            let saved = intent.recovery().clone();
            let receipt = self.client.answer(intent, |recovery| async move {
                self.scope.verified_caller().await?;
                self.journal()?.reserve(&self.scope.binding, &recovery)
            }).await.map_err(display)?;
            self.scope.verified_caller().await?;
            self.journal()?.settled(&self.scope.binding, &saved)?;
            Ok(receipt)
        })
    }

    fn saved(&self) -> DodFuture<'_, Vec<DodRecovery>> {
        Box::pin(async move {
            self.scope.verified_caller().await?;
            self.journal()?.pending(&self.scope.binding)
        })
    }

    fn lookup(&self, request_id: String) -> DodFuture<'_, Option<DodReceipt>> {
        Box::pin(async move {
            self.scope.verified_caller().await?;
            let saved = self.journal()?.exact(&self.scope.binding, &request_id)?;
            let receipt = self.client.lookup(&saved).await.map_err(display)?;
            self.scope.verified_caller().await?;
            if receipt.is_some() {
                self.journal()?.settled(&self.scope.binding, &saved)?;
            }
            Ok(receipt)
        })
    }

    fn retire(&self) { self.client.retire(); }
}

fn display(error: impl std::fmt::Display) -> String { error.to_string() }
