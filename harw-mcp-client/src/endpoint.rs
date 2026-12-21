//! Validate the destination before looking up credentials. Resolve once per
//! authenticated session and use only that client for every request and DELETE.

use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use harw_provider_http::url_guard::{check_remote_url_syntax, guard_remote_url};
use url::{Host, Url};

use crate::{McpError, McpResult};

fn denied() -> McpError {
    McpError::InvalidEndpoint(
        "expected public HTTPS or explicit loopback development endpoint".into(),
    )
}

pub(super) fn loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

pub(super) fn parse(endpoint: &str) -> McpResult<Url> {
    if endpoint.len() > 4096
        || endpoint.contains(['@', '\\', '?', '#'])
        || endpoint
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(denied());
    }
    let url = Url::parse(endpoint).map_err(|_| denied())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.port_or_known_default().is_none_or(|port| port == 0)
        || url.host_str().is_none_or(|host| host.ends_with('.'))
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(denied());
    }
    if !loopback(&url) {
        check_remote_url_syntax(url.as_str()).map_err(|_| denied())?;
    }
    Ok(url)
}

/// Normalized policy host. This check is side-effect free, including DNS.
pub fn endpoint_host(endpoint: &str, with_credentials: bool) -> McpResult<String> {
    let url = parse(endpoint)?;
    if with_credentials && loopback(&url) {
        return Err(denied());
    }
    Ok(url
        .host_str()
        .ok_or_else(denied)?
        .trim_matches(['[', ']'])
        .to_owned())
}

pub(super) async fn client(url: &Url) -> McpResult<reqwest::Client> {
    if !loopback(url) {
        let pinned = guard_remote_url(url.as_str()).await.map_err(|_| denied())?;
        if !pinned.admits(url.as_str()) {
            return Err(denied());
        }
        return pinned.client().map_err(|_| denied());
    }
    let mut builder = reqwest::Client::builder()
        .https_only(url.scheme() == "https")
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30));
    if let Some(host) = url.domain() {
        // Never consult NSS, mDNS or a search domain for a development exception.
        let port = url.port_or_known_default().ok_or_else(denied)?;
        builder = builder.resolve_to_addrs(
            host,
            &[
                SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
            ],
        );
    }
    builder.build().map_err(super::http_error)
}
