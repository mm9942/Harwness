//! Transportregel für OAuth-Endpunkte, die Zugangsdaten empfangen.
//!
//! Codes, Verifier, Device-Codes und Refresh-Tokens gehen nur an `https` oder
//! an `http` auf dieser Maschine. Die Regel gilt für jeden Endpunkt, auch für
//! Overrides per Env-Variable. Redirects werden nie verfolgt: eine 307/308-
//! Antwort würde sonst den Request-Body samt Zugangsdaten an ein ungeprüftes
//! Ziel wiederholen.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::error::{OAuthError, OAuthResult};

/// Ob `url` auf ein literales Loopback-Ziel oder `localhost` zeigt.
fn is_loopback(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        let literal = host
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .unwrap_or(host);
        host == "localhost"
            || literal
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    })
}

/// Prüft `endpoint` und liefert den Builder des Clients für genau diesen
/// Endpunkt: ohne Redirects und ohne automatische Wiederholung.
///
/// Der Client entsteht hier und nicht beim Aufrufer, weil sich die Redirect-
/// Policy eines fertigen `reqwest::Client` nicht prüfen lässt.
///
/// # Errors
/// [`OAuthError::InsecureEndpoint`], wenn `endpoint` keine gültige URL ist
/// oder weder `https` noch `http` zu einem Loopback-Host verwendet.
pub(crate) fn credential_client(endpoint: &str) -> OAuthResult<reqwest::ClientBuilder> {
    let url = reqwest::Url::parse(endpoint).map_err(|_| OAuthError::InsecureEndpoint)?;
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never());
    match url.scheme() {
        "https" => Ok(builder),
        // Klartext bleibt auf dieser Maschine: kein Proxy, und `localhost`
        // wird nicht per DNS aufgelöst. Port 0 übernimmt den Port der URL.
        "http" if is_loopback(&url) => Ok(builder.no_proxy().resolve_to_addrs(
            "localhost",
            &[
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
            ],
        )),
        _ => Err(OAuthError::InsecureEndpoint),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_credential_client_accepts_https_and_loopback_http() {
        for endpoint in [
            "https://auth.example.test/oauth/token",
            "http://127.0.0.1:8080/token",
            "http://127.8.9.10/token",
            "http://[::1]:8080/token",
            "http://localhost:8080/token",
            "http://LOCALHOST/token",
        ] {
            assert!(credential_client(endpoint).is_ok(), "{endpoint}");
        }
    }

    #[test]
    fn test_credential_client_rejects_remote_plaintext_and_lookalikes() {
        for endpoint in [
            "http://auth.example.test/oauth/token",
            "http://192.168.1.10/token",
            "http://0.0.0.0/token",
            "http://[2001:db8::1]/token",
            "http://localhost.example.test/token",
            "http://127.0.0.1.example.test/token",
            "http://localhost@auth.example.test/token",
            "ftp://127.0.0.1/token",
            "localhost:8080/token",
            "/oauth/token",
            "",
        ] {
            let outcome = credential_client(endpoint);
            assert!(
                matches!(outcome, Err(OAuthError::InsecureEndpoint)),
                "{endpoint}"
            );
        }
    }
}
