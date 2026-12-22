//! Check the configuration of the admin page and its local listener. There
//! is no switch to enable, so the step names the command which serves it.

use std::{fs::File, net::SocketAddr, time::Duration};

use harw_types::ContentDigest;
use serde_json::json;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
};

use crate::{
    admin::enroll::{WebReadiness, readiness},
    setup_cmd::{
        flow::{
            Change, Effect, Evidence, NO_IDENTIFIERS, PlanArgs, StepAdapter, exact, private_home,
            unchanged,
        },
        journal::{Journal, Phase, Receipt},
        local::{Site, digest},
    },
};

const TIMEOUT: Duration = Duration::from_secs(3);
const LIMIT: usize = 8 * 1024;
const CONFIGURE: &str =
    "Fernzugriff nicht vollständig konfiguriert. Mit harw admin status prüfen und ergänzen.";
const IDENTITY: &str =
    "Onion-Identität für den Gerätezugang fehlt. Zuerst harw setup plan --step onion-identity.";

pub(in crate::setup_cmd) struct WebAccessStep;

fn ready(site: &Site, root: &File) -> Result<(WebReadiness, ContentDigest), String> {
    let document = site.document(root)?;
    let config = site.resolve(&document)?;
    let ready = readiness(&site.home, &config).map_err(|_| CONFIGURE)?;
    Ok((ready, site.revision(root, &document)?))
}

#[cfg(all(unix, feature = "onion"))]
fn has_locator(file: &std::path::Path) -> bool {
    file.parent().is_some_and(|dir| {
        crate::onion_identity::public_locator(dir).is_ok_and(|locator| locator.is_some())
    })
}

#[cfg(not(all(unix, feature = "onion")))]
fn has_locator(_: &std::path::Path) -> bool {
    false
}

impl StepAdapter for WebAccessStep {
    fn validate(&self, args: &PlanArgs) -> Result<(), String> {
        NO_IDENTIFIERS.check(args)
    }

    fn prepare(
        &self,
        site: &Site,
        root: Option<&File>,
        _args: &PlanArgs,
        _issued: i64,
    ) -> Result<Change, String> {
        let (ready, revision) = ready(site, private_home(root)?)?;
        if !ready
            .base
            .as_deref()
            .is_some_and(|base| base.starts_with("https://"))
        {
            return Err(CONFIGURE.into());
        }
        if ready
            .onion_file
            .as_deref()
            .is_some_and(|file| !has_locator(file))
        {
            return Err(IDENTITY.into());
        }
        let onion = ready.onion_file.is_some();
        let configuration = digest(&(
            "harw.setup.web-access/v1",
            ready.addr,
            &ready.base,
            &ready.node_id,
            &ready.endpoint,
            ready
                .onion_file
                .as_ref()
                .map(|file| ContentDigest::of(file.as_os_str().as_encoded_bytes())),
        ))?;
        Ok(Change::check(
            digest(&(revision, configuration, onion))?,
            json!({
                "operation":"check_admin_page", "configuration":configuration,
                "loopback_only":true, "public_origin":"https",
                "tls_checked":"configuration_only",
                "pairing_route":if onion {"onion"} else {"direct"},
                "sends_login":false, "starts_service":false,
                "timeout_seconds":TIMEOUT.as_secs(), "native_command":"harw admin serve",
            }),
        ))
    }

    fn execute<'a>(
        &'a self,
        site: &'a Site,
        args: &'a PlanArgs,
        _journal: &'a Journal<'a>,
        receipt: &'a mut Receipt,
        deadline: i64,
    ) -> Effect<'a> {
        Box::pin(probe(site, args, receipt, deadline))
    }

    fn accepts(&self, phase: Phase, evidence: Evidence) -> bool {
        matches!(
            (phase, evidence),
            (Phase::Verified, Evidence::WebAccessReady)
                | (
                    Phase::Blocked,
                    Evidence::EndpointUnavailable | Evidence::InvalidResponse
                )
        )
    }

    fn probes(&self) -> bool {
        true
    }

    fn repeatable(&self) -> bool {
        true
    }

    fn still_current(&self, site: &Site, _root: &File, args: &PlanArgs, receipt: &Receipt) -> bool {
        unchanged(site, args, &receipt.review)
    }
}

async fn probe(
    site: &Site,
    args: &PlanArgs,
    receipt: &Receipt,
    deadline: i64,
) -> Result<Evidence, String> {
    let (ready, _) = ready(site, &site.require_root()?)?;
    exact(site, args, &receipt.review, deadline)?;
    let outcome = answer(ready.addr).await;
    exact(site, args, &receipt.review, deadline)?;
    Ok(outcome)
}

/// One request for the public login page, without a cookie or token.
async fn answer(addr: SocketAddr) -> Evidence {
    let Ok(Ok(mut stream)) = tokio::time::timeout(TIMEOUT, TcpStream::connect(addr)).await else {
        return Evidence::EndpointUnavailable;
    };
    let exchange = async {
        let request = format!("GET / HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut response = [0; LIMIT];
        let mut used = 0;
        while used < LIMIT && !response[..used].contains(&b'\n') {
            match stream.read(&mut response[used..]).await.ok()? {
                0 => break,
                read => used += read,
            }
        }
        status_line(&response[..used]).then_some(Evidence::WebAccessReady)
    };
    tokio::time::timeout(TIMEOUT, exchange)
        .await
        .ok()
        .flatten()
        .unwrap_or(Evidence::InvalidResponse)
}

fn status_line(response: &[u8]) -> bool {
    let line = response.split(|byte| *byte == b'\n').next();
    response.contains(&b'\n')
        && line
            .and_then(|line| line.strip_prefix(b"HTTP/1.1 "))
            .is_some_and(|rest| {
                rest.len() >= 3
                    && rest[..3].iter().all(u8::is_ascii_digit)
                    && matches!(rest.get(3), None | Some(b' ' | b'\r'))
            })
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    #[tokio::test]
    async fn only_an_http_answer_of_the_local_listener_counts() -> TestResult {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        for (body, expected) in [
            (&b"HTTP/1.1 200 OK\r\n\r\n"[..], Evidence::WebAccessReady),
            (
                &b"HTTP/1.1 303 See Other\r\n\r\n"[..],
                Evidence::WebAccessReady,
            ),
            (&b"SSH-2.0-other\r\n"[..], Evidence::InvalidResponse),
            (&b"HTTP/1.1 2"[..], Evidence::InvalidResponse),
            (&b""[..], Evidence::InvalidResponse),
        ] {
            let server = async {
                let (mut stream, _) = listener.accept().await?;
                let mut request = [0; 256];
                let read = stream.read(&mut request).await?;
                let text = std::str::from_utf8(&request[..read])?;
                assert!(text.starts_with(&format!("GET / HTTP/1.1\r\nHost: {addr}\r\n")));
                for secret in ["cookie", "authorization"] {
                    assert!(!text.to_ascii_lowercase().contains(secret));
                }
                stream.write_all(body).await?;
                TestResult::Ok(())
            };
            let (server, evidence) = tokio::join!(server, answer(addr));
            server?;
            assert!(evidence == expected);
        }
        drop(listener);
        assert!(answer(addr).await == Evidence::EndpointUnavailable);
        Ok(())
    }
}
