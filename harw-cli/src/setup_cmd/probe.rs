//! Optional single-attempt probes. Local config cannot attest to a remote
//! connection. No login, hidden OAuth, provider fallback, model generation,
//! redirected request, proxy, shell discovery or log harvesting.

use std::{
    fs::File,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::unix::fs::{FileTypeExt as _, MetadataExt as _},
    path::PathBuf,
    time::Duration,
};

use harw_config::{ProviderToml, SecretRef};
use harw_protocol::session_wire::ClientCaps;
use harw_provider_http::{
    ExactRequestAdmission, SecretResolver, resolve_provider_credential, url_guard,
};
use harw_session_remote::{ConnectOptions, connect_unix};
use reqwest::{Client, Url, header};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::json;
use zeroize::Zeroizing;

use super::{
    flow::{Change, Evidence, PlanArgs, Review, exact},
    local::{CHANGED, INVALID, Identity, STORAGE, Site, digest, private},
};

pub(super) const BODY_LIMIT: usize = 1024 * 1024;
pub(super) const TIMEOUT: u64 = 10;
const ENDPOINT: &str = "Provider-Endpunkt für die direkte Verbindungsprüfung ungeeignet.";

pub(super) struct Destination {
    pub(super) url: Url,
    pub(super) local: bool,
}

pub(super) fn destination(provider: &ProviderToml) -> Result<Destination, String> {
    let base = ExactRequestAdmission::effective_endpoint(provider).map_err(|_| ENDPOINT)?;
    let address = match provider.api.as_str() {
        "openai-chat" | "openai-responses" => format!("{base}/models"),
        "ollama" | "anthropic-messages" => {
            format!("{}/v1/models", base.strip_suffix("/v1").unwrap_or(&base))
        }
        _ => return Err(ENDPOINT.into()),
    };
    let url = Url::parse(&address).map_err(|_| ENDPOINT)?;
    let host = url.host_str().ok_or(ENDPOINT)?;
    let local = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !local {
        url_guard::check_remote_url_syntax(&address).map_err(|_| ENDPOINT)?;
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.as_str() != address
    {
        return Err(ENDPOINT.into());
    }
    Ok(Destination { url, local })
}

pub(super) fn check_transport(provider: &ProviderToml) -> Result<(), String> {
    let header = provider.auth_header.as_deref();
    if !provider.headers.is_empty()
        || provider.gateway_identity_headers
        || !provider.origin_allowlist.agents.is_empty()
        || !provider.origin_allowlist.channels.is_empty()
        || !matches!(
            header,
            None | Some("bearer" | "x-api-key" | "api-key" | "none")
        )
        || (header == Some("none") && provider.auth.is_some())
        || (matches!(header, Some("bearer" | "x-api-key" | "api-key")) && provider.auth.is_none())
        || matches!(provider.auth, Some(SecretRef::FileJson { .. }))
    {
        return Err("Diese Anbieterroute benötigt die native Anbieterprüfung.".into());
    }
    Ok(())
}

async fn client(endpoint: &Destination) -> Result<Client, Evidence> {
    if endpoint.local {
        let mut builder = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(TIMEOUT));
        if endpoint.url.host_str() == Some("localhost") {
            let port = endpoint
                .url
                .port_or_known_default()
                .ok_or(Evidence::EndpointUnavailable)?;
            builder = builder.resolve(
                "localhost",
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            );
        }
        return builder.build().map_err(|_| Evidence::EndpointUnavailable);
    }
    let pinned = url_guard::guard_remote_url(endpoint.url.as_str())
        .await
        .map_err(|_| Evidence::EndpointUnavailable)?;
    if !pinned.admits(endpoint.url.as_str()) {
        return Err(Evidence::EndpointUnavailable);
    }
    pinned.client().map_err(|_| Evidence::EndpointUnavailable)
}

fn credential(
    site: &Site,
    config: &harw_config::ResolvedConfig,
    provider: &ProviderToml,
) -> Result<Option<SecretString>, Evidence> {
    let store = if matches!(provider.auth, Some(SecretRef::Secrets(_))) {
        crate::secret_store::open_configured_secret_resolver(&site.home, config)
            .map_err(|_| Evidence::CredentialUnavailable)?
    } else {
        None
    };
    let key = resolve_provider_credential(
        provider,
        &config.env_layer,
        Some(&site.home),
        store.as_ref().map(|s| s as &dyn SecretResolver),
    )
    .map_err(|_| Evidence::CredentialUnavailable)?;
    if provider.auth.is_some()
        && key
            .as_ref()
            .is_none_or(|k| k.expose_secret().trim().is_empty())
    {
        return Err(Evidence::CredentialUnavailable);
    }
    Ok(key)
}

fn request(
    client: &Client,
    url: &Url,
    provider: &ProviderToml,
    key: Option<&SecretString>,
) -> Result<reqwest::Request, Evidence> {
    let anthropic = provider.api == "anthropic-messages";
    let mut request = client
        .get(url.clone())
        .header(header::ACCEPT, "application/json")
        .header(header::ACCEPT_ENCODING, "identity")
        .timeout(Duration::from_secs(TIMEOUT));
    if anthropic {
        request = request.header("anthropic-version", "2023-06-01");
    }
    if let Some(key) = key {
        let secret = key.expose_secret();
        let fallback = if anthropic && !secret.starts_with("sk-ant-oat") {
            "x-api-key"
        } else {
            "bearer"
        };
        let name = provider.auth_header.as_deref().unwrap_or(fallback);
        let value = Zeroizing::new(if name == "bearer" {
            format!("Bearer {secret}")
        } else {
            secret.to_owned()
        });
        let mut header =
            header::HeaderValue::from_str(&value).map_err(|_| Evidence::CredentialUnavailable)?;
        header.set_sensitive(true);
        request = request.header(
            if name == "bearer" {
                "authorization"
            } else {
                name
            },
            header,
        );
    }
    request.build().map_err(|_| Evidence::EndpointUnavailable)
}

#[derive(Deserialize)]
struct Catalog {
    data: Vec<Model>,
    #[serde(default)]
    has_more: bool,
}

#[derive(Deserialize)]
struct Model {
    id: String,
}

async fn read_catalog(mut response: reqwest::Response, target: &Url, model: &str) -> Evidence {
    if response.url() != target {
        return Evidence::InvalidResponse;
    }
    if matches!(response.status().as_u16(), 401 | 403) {
        return Evidence::CredentialRejected;
    }
    if !response.status().is_success() {
        return Evidence::EndpointUnavailable;
    }
    let mut body = Zeroizing::new(Vec::new());
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if body.len().saturating_add(chunk.len()) <= BODY_LIMIT => {
                body.extend_from_slice(&chunk)
            }
            Ok(None) => break,
            _ => return Evidence::InvalidResponse,
        }
    }
    let Ok(result) = serde_json::from_slice::<Catalog>(&body) else {
        return Evidence::InvalidResponse;
    };
    if result.data.iter().any(|entry| entry.id == model) {
        Evidence::ModelListed
    } else if result.has_more {
        Evidence::CatalogIncomplete
    } else {
        Evidence::ModelMissing
    }
}

pub(super) async fn provider(
    site: &Site,
    args: &PlanArgs,
    review: &Review,
    deadline: i64,
) -> Result<Evidence, String> {
    let (provider_id, model) = args.model_ids()?;
    let root = site.require_root()?;
    let document = site.document(&root)?;
    let config = site.resolve(&document)?;
    let provider = config.providers.get(provider_id).ok_or(INVALID)?;
    check_transport(provider)?;
    let target = destination(provider)?;
    // Verify this exact in-memory descriptor against the approval too. A
    // transiently substituted provider must never get the approved secret.
    if super::selection::loaded_revision(site, &root, args, &config, &document)? != review.before {
        return Err(CHANGED.into());
    }
    exact(site, args, review, deadline)?;
    let key = match credential(site, &config, provider) {
        Ok(value) => value,
        Err(evidence) => return Ok(evidence),
    };
    let attempt = async {
        exact(site, args, review, deadline)?;
        let client = match client(&target).await {
            Ok(client) => client,
            Err(evidence) => return Ok(evidence),
        };
        let request = match request(&client, &target.url, provider, key.as_ref()) {
            Ok(request) => request,
            Err(evidence) => return Ok(evidence),
        };
        if request.url() != &target.url {
            return Err(CHANGED.into());
        }
        // DNS and secure-store work can block. Fence again immediately
        // before the only credential-bearing request.
        exact(site, args, review, deadline)?;
        let outcome = match client.execute(request).await {
            Ok(response) => read_catalog(response, &target.url, model).await,
            Err(_) => Evidence::EndpointUnavailable,
        };
        exact(site, args, review, deadline)?;
        Ok(outcome)
    };
    tokio::time::timeout(Duration::from_secs(TIMEOUT), attempt)
        .await
        .unwrap_or(Ok(Evidence::EndpointUnavailable))
}

fn socket(site: &Site) -> PathBuf {
    crate::session_serve::SessionServeConfig::for_profile(
        &site.home,
        &site.home,
        &site.profile,
        None,
        std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
    )
    .socket
}

fn socket_identity(path: &std::path::Path) -> Result<Option<(Identity, u64, u64)>, String> {
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(STORAGE.into()),
    };
    let parent = path.parent().ok_or(STORAGE)?;
    if !path.is_absolute()
        || parent.canonicalize().map_err(|_| STORAGE)? != parent
        || !metadata.file_type().is_socket()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(STORAGE.into());
    }
    let dir = File::from(harw_fsutil::open_dir_nofollow(parent).map_err(|_| STORAGE)?);
    private(&dir)?;
    Ok(Some((
        Identity::read(&dir)?,
        metadata.dev(),
        metadata.ino(),
    )))
}

pub(super) fn gateway_plan(site: &Site, root: &File) -> Result<Change, String> {
    let path = socket(site);
    let identity = socket_identity(&path)?;
    let endpoint = digest(&(path.as_os_str().as_encoded_bytes(), identity))?;
    let revision = site.revision(root, &site.document(root)?)?;
    Ok(Change::check(
        digest(&(revision, endpoint))?,
        json!({
            "operation":"session_hello","endpoint":endpoint,"socket_present":identity.is_some(),
            "scope":if path.starts_with(&site.profile) {"active_profile_socket"} else {"local_runtime_socket"},
            "requested_caps":"none","session_data":false,"remote_readiness":false,
            "starts_gateway":false,"timeout_seconds":3,
        }),
    ))
}

pub(super) async fn gateway(
    site: &Site,
    args: &PlanArgs,
    review: &Review,
    deadline: i64,
) -> Result<Evidence, String> {
    let path = socket(site);
    exact(site, args, review, deadline)?;
    if socket_identity(&path)?.is_none() {
        return Ok(Evidence::EndpointUnavailable);
    }
    exact(site, args, review, deadline)?;
    let result = hello(path).await;
    exact(site, args, review, deadline)?;
    Ok(result)
}

async fn hello(path: PathBuf) -> Evidence {
    let mut options = ConnectOptions::new("harw setup");
    options.requested_caps = Some(ClientCaps::NONE);
    match tokio::time::timeout(Duration::from_secs(3), connect_unix(path, options)).await {
        Ok(Ok(connection)) if connection.hello_ack().granted == ClientCaps::NONE => {
            Evidence::LocalSessionHello
        }
        Ok(Ok(_)) => Evidence::InvalidResponse,
        _ => Evidence::EndpointUnavailable,
    }
}

#[cfg(test)]
mod tests;
