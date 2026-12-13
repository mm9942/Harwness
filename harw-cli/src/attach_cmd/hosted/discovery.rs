//! Read the personal UIA directory for one existing, pinned attach alias.

use std::sync::Arc;

use harw_node_transport::AuthHubSign as _;
use harw_tui::hosted::HostedConnector as _;
use harwness_sdk::{
    AssistantAvailability, AssistantPresentationClient, AssistantPresentationSnapshot,
    ConnectionProfile, DiscoveryLimit, DiscoveryPage, DiscoveryRequest, NodeContext,
    NodeCredentials, NodeSigner, SigningError,
};
use serde::Serialize;

use super::{NodeRoute, PinnedSource, Route, Target, rollover};
use crate::{cli::GlobalArgs, output::Printer};

const UNAVAILABLE: &str =
    "Die persönliche UIA-Liste ist für dieses Gerät am gewählten Onion-Host nicht verfügbar.";
const CHANGED: &str = "Profil, Gerät oder Host haben sich geändert. Rufe die UIA-Liste erneut ab.";
const INVALID: &str = "Die persönliche UIA-Liste ist unvollständig oder widersprüchlich.";
// The mounted host directory contains at most eight instances. Never follow
// an unbounded chain of cursors or print a partial answer.
const MAX_INSTANCES: u16 = 8;

pub(crate) fn run(global: &GlobalArgs, alias: &str) -> Result<(), String> {
    let target = crate::attach_cmd::resolve_alias(alias)?;
    require_onion(&target)?;
    let home = crate::home::resolve_home(global.home.clone())?;
    let profile = harw_home::active_profile_name(&home);
    if global.profile.as_ref().is_some_and(|name| name != &profile) {
        return Err(CHANGED.into());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|_| UNAVAILABLE)?;
    let rows = runtime.block_on(async {
        let source = Arc::new(PinnedSource::load(home, target).await?);
        if source.enrollment.profile != profile {
            return Err(CHANGED.to_owned());
        }
        let client = client(&source).await?;
        collect(
            async || verify(&source).await,
            async |request: DiscoveryRequest| {
                client
                    .discover(&request)
                    .await
                    .map_err(|_| UNAVAILABLE.to_owned())
            },
        )
        .await
    })?;
    Printer::new(global.output()).value(&text(&rows), json_report(&rows))
}

fn require_onion(target: &Target) -> Result<(), String> {
    if matches!(
        target,
        Target::Node {
            route: NodeRoute::OnionOnly,
            ..
        }
    ) {
        Ok(())
    } else {
        Err("Wähle mit --host einen eingerichteten Onion-Alias.".into())
    }
}

async fn verify(source: &PinnedSource) -> Result<(), String> {
    source.verify_caller().await.map_err(|_| CHANGED)?;
    source.verify().map_err(|_| CHANGED.into())
}

// The SDK wraps its own handshake transcript and verifies the signature.
// Only the enrolled AuthHub may sign for this device.
struct Custodian(Arc<PinnedSource>);

impl NodeSigner for Custodian {
    fn sign<'a>(
        &'a self,
        key_id: &'a str,
        message: &'a [u8],
    ) -> harwness_sdk::BoxFuture<'a, Result<Vec<u8>, SigningError>> {
        Box::pin(async move {
            self.0.verify().map_err(|_| SigningError)?;
            let custody = &self.0.enrollment.custody;
            if key_id != custody.node.as_str() {
                return Err(SigningError);
            }
            crate::session_listener::HubSign(custody.authhub().map_err(|_| SigningError)?)
                .sign_with_key(
                    crate::session_listener::NODE_IDENTITY_NAMESPACE,
                    key_id,
                    message.to_vec(),
                )
                .await
                .map_err(|_| SigningError)
        })
    }
}

async fn client(source: &Arc<PinnedSource>) -> Result<AssistantPresentationClient, String> {
    let Route::Onion(locator) = &source.route else {
        return Err(UNAVAILABLE.into());
    };
    verify(source).await?;
    let profile = ConnectionProfile::from_json(
        &serde_json::json!({
            "version": 1,
            "label": &source.alias,
            "server_node_id": source.node(),
            "server_public_key_hex": &source.pin,
            "onion": locator.to_string(),
        })
        .to_string(),
    )
    .map_err(|_| UNAVAILABLE)?;
    let local = &source.enrollment.local.identity;
    let credentials = NodeCredentials::new(
        local.node_id.as_str(),
        local.public_key.clone(),
        Custodian(Arc::clone(source)),
    )
    .map_err(|_| UNAVAILABLE)?;
    let context =
        NodeContext::new(credentials, std::slice::from_ref(&profile)).map_err(|_| UNAVAILABLE)?;
    // Only an existing managed enrollment may be used. Failure to mount it
    // must not lead to a connection to its original static locator.
    match source
        .mount_rollover(rollover::Mount::Preflight)
        .await
        .map_err(|_| UNAVAILABLE)?
    {
        Some(owner) => context
            .assistant_presentation(&profile)
            .and_then(|client| client.with_managed_rollover(Arc::clone(owner)))
            .map_err(|_| UNAVAILABLE.into()),
        None => {
            let (state, cache) = source.enrollment.onion_storage().map_err(|_| UNAVAILABLE)?;
            context
                .with_onion_storage(state, cache)
                .assistant_presentation(&profile)
                .map_err(|_| UNAVAILABLE.into())
        }
    }
}

#[derive(Serialize)]
struct Row {
    instance_id: String,
    display_name: String,
    availability: AssistantAvailability,
}

async fn collect(
    current: impl AsyncFn() -> Result<(), String>,
    mut fetch: impl AsyncFnMut(DiscoveryRequest) -> Result<DiscoveryPage, String>,
) -> Result<Vec<Row>, String> {
    let mut request = DiscoveryRequest {
        cursor: None,
        limit: DiscoveryLimit::try_from(MAX_INSTANCES).map_err(|_| INVALID)?,
    };
    let mut seen = Vec::new();
    let mut rows: Vec<AssistantPresentationSnapshot> = Vec::new();
    loop {
        current().await?;
        let page = fetch(request.clone()).await?;
        current().await?;
        page.validate_for(&request).map_err(|_| INVALID)?;
        if (request.cursor.is_some() && page.entries.is_empty())
            || rows.len() + page.entries.len() > usize::from(MAX_INSTANCES)
        {
            return Err(INVALID.into());
        }
        // The SDK opens a dedicated visit per page. Bind all visits to one
        // directory and epoch before releasing any names to the terminal.
        for entry in page.entries {
            if rows.iter().any(|old| {
                old.instance.key.scope != entry.instance.key.scope
                    || old.instance.coordinator != entry.instance.coordinator
                    || old.instance.key.instance_id == entry.instance.key.instance_id
            }) {
                return Err(INVALID.into());
            }
            rows.push(entry);
        }
        let Some(next) = page.next else { break };
        if rows.len() == usize::from(MAX_INSTANCES) || seen.contains(&next) {
            return Err(INVALID.into());
        }
        seen.push(next.clone());
        request.cursor = Some(next);
    }
    Ok(rows
        .into_iter()
        .map(|row| Row {
            instance_id: row.instance.key.instance_id.as_str().to_owned(),
            display_name: row.display_name,
            availability: row.availability,
        })
        .collect())
}

fn json_report(rows: &[Row]) -> serde_json::Value {
    serde_json::json!({"version": 1, "scope": "personal_remote", "assistants": rows})
}

fn text(rows: &[Row]) -> String {
    if rows.is_empty() {
        return "Für dieses Gerät ist keine persönliche UIA sichtbar.".into();
    }
    let mut output = "Persönliche UIAs am gewählten Onion-Host".to_owned();
    for row in rows {
        let status = match row.availability {
            AssistantAvailability::Available => "verfügbar",
            AssistantAvailability::Connecting => "Verbindung wird aufgebaut",
            AssistantAvailability::Offline => "offline",
        };
        output.push_str(&format!(
            "\n{}  ({})  {status}",
            row.display_name, row.instance_id
        ));
    }
    output
}

#[cfg(test)]
mod tests;
