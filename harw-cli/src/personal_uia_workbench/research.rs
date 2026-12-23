//! Single-use researcher-web executor for an exact, previously approved
//! public URL. No browser, discovery, cookies, proxy, redirects, process cache
//! or model context. The search term stays local.
//!
//! The helpers for released records belong only to the model request which
//! writes the findings of a topic research. No search, address or other web
//! request ever sees such a record.

use std::{
    future::{Future, ready},
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, Waker},
    time::Duration,
};

use harw_egress::{EgressPolicy, EgressUrl, build_client};
use harw_memory::{
    facts::redact,
    routing::federation::{RecordSelector, WorkRecordRef},
};
use harw_ops::workbench::agenda::{
    Gap, MAX_PASSAGE_BYTES, MAX_WEB_BYTES, Measurement, Observation, WEB_TIMEOUT_SECS, measure,
    passages,
};
use harw_session_host::HostError;
use harw_tool_web::fetch::{OutputFormat, check_content_type, render};
use harw_types::ContentDigest;
use jiff::Timestamp;
use reqwest::{Response, StatusCode, header};

use super::Owner;
use crate::personal_uia_memory::{
    WorkAuthority, review_work_records, with_background_records, work_records_stand,
};

/// Research of one topic over several sources.
pub(super) mod pipeline;

/// All records of one research as its model reads them, next to the texts of
/// the sources.
pub(super) const MAX_SURVEY_RECORD_BYTES: usize = 4 * 1024;

fn work_authority<'a>(owner: &'a Owner<'_>) -> WorkAuthority<'a> {
    WorkAuthority {
        home: owner.home,
        target: owner.target,
        directory: owner.dir,
        catalog: owner.record,
        send: (owner.grant.revision, owner.grant.expires_at),
    }
}

/// The exact records for the review of a research. None selected means none.
pub(super) fn review_records(
    owner: &Owner<'_>,
    selected: &[RecordSelector],
) -> Result<Vec<WorkRecordRef>, HostError> {
    if selected.is_empty() {
        return Ok(Vec::new());
    }
    review_work_records(&work_authority(owner), selected, MAX_SURVEY_RECORD_BYTES)
}

/// False only after a lasting refusal. A busy or unreadable store proves no
/// withdrawal and stays an error.
pub(super) fn records_stand(
    owner: &Owner<'_>,
    records: &[WorkRecordRef],
) -> Result<bool, HostError> {
    if records.is_empty() {
        return Ok(true);
    }
    standing(work_records_stand(&work_authority(owner), records).map(drop))
}

fn standing(checked: Result<(), HostError>) -> Result<bool, HostError> {
    match checked {
        Ok(()) => Ok(true),
        Err(error) if lasting(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether the check of a record failed for good. Only valid for an error
/// about the record itself, never for one about the owner.
fn lasting(error: &HostError) -> bool {
    matches!(
        error,
        HostError::Denied(_) | HostError::Revoked | HostError::NotFound
    )
}

/// The labelled text for the one request that writes the findings. None if
/// the research names no record. A withdrawn one is an error, never None.
pub(super) fn open_records(
    owner: &Owner<'_>,
    records: &[WorkRecordRef],
) -> Result<Option<String>, HostError> {
    if records.is_empty() {
        return Ok(None);
    }
    with_background_records(
        &work_authority(owner),
        records,
        MAX_SURVEY_RECORD_BYTES,
        |text, _| Ok(Some(text.to_owned())),
    )
}

fn approved_url(role: &EgressPolicy, raw: &str) -> Result<EgressUrl, Gap> {
    let checked = role.check_url(raw).map_err(|_| Gap::Refused)?;
    let url = checked.as_url();
    if !checked.is_https()
        || checked.port() != 443
        || !harw_authority::is_public_dns_name(&checked.host_str())
        || raw.len() > 2048
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || raw.contains('\\')
        || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        || (url.as_str() != raw && url.as_str().strip_suffix('/') != Some(raw))
        || redact(raw) != raw
    {
        return Err(Gap::Refused);
    }
    Ok(checked)
}

/// Trusted profile layers only.
fn trusted_config(home: &Path, profile_name: &str) -> Result<harw_config::ResolvedConfig, Gap> {
    let profile = harw_home::profile_dir(home, profile_name).map_err(|_| Gap::Refused)?;
    harw_config::discover_config(&[home.to_path_buf(), profile]).map_err(|_| Gap::Refused)
}

/// Trusted profile layers only. Never infer unattended egress from a general
/// allow-list, a model approval mode, session approvals or user note contents.
pub(crate) fn authorize(home: &Path, profile_name: &str, raw: &str) -> Result<EgressUrl, Gap> {
    let config = trusted_config(home, profile_name)?;
    let role =
        harw_registry_defaults::researcher_web_policy(&config.network).map_err(|_| Gap::Refused)?;
    approved_url(&role, raw)
}

type ResponseFuture = Pin<Box<dyn Future<Output = reqwest::Result<Response>> + Send>>;

pub(super) struct Started {
    response: ResponseFuture,
    url: String,
    host: String,
    term: String,
}

/// Admit exactly one request under the live owner, source and JobStore lease
/// fences. Poll once here so dispatch is inside the guards. The caller drops
/// them before awaiting DNS/TLS/response work and rechecks at publication.
pub(super) fn begin(home: &Path, profile: &str, url: &str, term: &str) -> Result<Started, Gap> {
    let approved = authorize(home, profile, url)?;
    if approved.as_url().as_str() != url {
        return Err(Gap::Refused);
    }
    let host = approved.host_str();
    let policy = Arc::new(EgressPolicy::new(vec![host.clone()], false).map_err(|_| Gap::Refused)?);
    let target = policy.check_url(url).map_err(|_| Gap::Refused)?;
    let client = build_client(policy).map_err(|_| Gap::Unreachable)?;
    let mut response: ResponseFuture = Box::pin(
        client
            .get(target.as_url().clone())
            .header(header::CACHE_CONTROL, "no-cache, no-store")
            .header(header::PRAGMA, "no-cache")
            .header(header::ACCEPT_ENCODING, "identity")
            .header(
                header::ACCEPT,
                "text/html, text/plain, text/markdown, application/json",
            )
            .timeout(Duration::from_secs(WEB_TIMEOUT_SECS))
            .send(),
    );
    if let Poll::Ready(result) = response
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        response = Box::pin(ready(result));
    }
    Ok(Started {
        response,
        url: url.to_owned(),
        host,
        term: term.to_owned(),
    })
}

impl Started {
    pub(super) async fn observe(self) -> Observation {
        match self.bounded(false).await {
            Ok((evidence, _)) => Observation::Measured(evidence),
            Err(reason) => Observation::Unavailable(reason),
        }
    }

    /// The same measurement, and the untrusted sentences around its matches
    /// for the synthesis of a topic research.
    async fn observe_with_passages(self) -> Result<(Measurement, Vec<String>), Gap> {
        self.bounded(true).await
    }

    async fn bounded(self, quote: bool) -> Result<(Measurement, Vec<String>), Gap> {
        tokio::time::timeout(Duration::from_secs(WEB_TIMEOUT_SECS), self.read(quote))
            .await
            .map_err(|_| Gap::Timeout)?
    }

    async fn read(self, quote: bool) -> Result<(Measurement, Vec<String>), Gap> {
        let mut response = self.response.await.map_err(request_error)?;
        if response.url().as_str() != self.url {
            return Err(Gap::Redirect);
        }
        let media = check_response(response.status(), response.headers(), &self.host)?;
        let last_modified = response
            .headers()
            .get(header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(request_error)? {
            if bytes.len().saturating_add(chunk.len()) > MAX_WEB_BYTES {
                return Err(Gap::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        let observed_at = Timestamp::now();
        tokio::task::spawn_blocking(move || {
            let text = std::str::from_utf8(&bytes).map_err(|_| Gap::Unsupported)?;
            // Markdown keeps heading and paragraph boundaries for matching.
            // Neither the links nor any text in the result are executed.
            let rendered =
                render(text, &media, OutputFormat::Markdown).map_err(|_| Gap::Unsupported)?;
            let evidence = measure(
                &self.url,
                &self.term,
                observed_at,
                &media,
                last_modified.as_deref(),
                ContentDigest::of(&bytes),
                &rendered,
            )?;
            let quoted = if quote {
                passages(&self.term, &rendered, MAX_PASSAGE_BYTES)
            } else {
                Vec::new()
            };
            Ok((evidence, quoted))
        })
        .await
        .map_err(|_| Gap::Interrupted)?
    }
}

fn request_error(error: reqwest::Error) -> Gap {
    if error.is_timeout() {
        Gap::Timeout
    } else {
        Gap::Unreachable
    }
}

pub(crate) fn check_response(
    status: StatusCode,
    headers: &header::HeaderMap,
    host: &str,
) -> Result<String, Gap> {
    match status {
        StatusCode::OK => {}
        StatusCode::NOT_MODIFIED => return Err(Gap::Stale),
        StatusCode::NOT_FOUND | StatusCode::GONE => return Err(Gap::Gone),
        status if status.is_redirection() => return Err(Gap::Redirect),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(Gap::Refused),
        _ => return Err(Gap::Unreachable),
    }
    if headers.get("age").is_some_and(|age| age.as_bytes() != b"0")
        || headers.contains_key("warning")
    {
        return Err(Gap::Stale);
    }
    if headers
        .get(header::CONTENT_ENCODING)
        .is_some_and(|v| v.as_bytes() != b"identity")
        || headers.contains_key(header::CONTENT_DISPOSITION)
    {
        return Err(Gap::Unsupported);
    }
    if headers.get(header::CONTENT_LENGTH).is_some_and(|len| {
        len.to_str()
            .ok()
            .and_then(|len| len.parse::<usize>().ok())
            .is_none_or(|len| len > MAX_WEB_BYTES)
    }) {
        return Err(Gap::TooLarge);
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .ok_or(Gap::Unsupported)?;
    let media = check_content_type(content_type, host).map_err(|_| Gap::Unsupported)?;
    if !matches!(
        media.as_str(),
        "text/html" | "application/xhtml+xml" | "text/plain" | "text/markdown" | "application/json"
    ) {
        return Err(Gap::Unsupported);
    }
    Ok(media)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};

    #[test]
    fn only_a_lasting_refusal_counts_as_a_withdrawn_record() {
        assert_eq!(standing(Ok(())), Ok(true));
        for lasting in [
            HostError::Denied("record".into()),
            HostError::Revoked,
            HostError::NotFound,
        ] {
            assert!(super::lasting(&lasting));
            assert_eq!(standing(Err(lasting)), Ok(false));
        }
        for other in [
            HostError::Busy("store".into()),
            HostError::Storage("store".into()),
        ] {
            assert!(!lasting(&other));
            assert_eq!(standing(Err(other.clone())), Err(other));
        }
    }

    #[test]
    fn exact_public_https_only_even_when_general_egress_is_open() -> TestResult {
        let restricted =
            EgressPolicy::new(vec!["docs.rs".to_owned()], false).map_err(ctx("role"))?;
        assert!(approved_url(&restricted, "https://docs.rs/example/").is_ok());
        assert!(approved_url(&restricted, "https://docs.rs.evil.com/").is_err());
        let open = restricted.with_open_public(true);
        for raw in [
            "http://docs.rs/",
            "https://localhost/",
            "https://127.0.0.1/",
            "https://[::1]/",
            "https://intranet/",
            "https://docs.rs:8443/",
            "https://u:pass@docs.rs/",
            "https://docs.rs/page?token=abc",
            "https://docs.rs/page#secret",
            "https://docs.rs/a/../b",
        ] {
            assert_eq!(approved_url(&open, raw).err(), Some(Gap::Refused));
        }
        Ok(())
    }

    #[test]
    fn redirected_oversized_and_stale_answers_are_never_evidence() {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("text/html"),
        );
        let check =
            |status, headers: &header::HeaderMap| check_response(status, headers, "docs.rs");
        assert!(check(StatusCode::OK, &headers).is_ok());
        assert_eq!(
            check(StatusCode::TEMPORARY_REDIRECT, &headers),
            Err(Gap::Redirect)
        );
        assert_eq!(
            check(StatusCode::PARTIAL_CONTENT, &headers),
            Err(Gap::Unreachable)
        );
        assert_eq!(check(StatusCode::NOT_MODIFIED, &headers), Err(Gap::Stale));
        headers.insert(
            header::CONTENT_LENGTH,
            header::HeaderValue::from_static("262145"),
        );
        assert_eq!(check(StatusCode::OK, &headers), Err(Gap::TooLarge));
        headers.insert("age", header::HeaderValue::from_static("375"));
        assert_eq!(check(StatusCode::OK, &headers), Err(Gap::Stale));
    }
}
