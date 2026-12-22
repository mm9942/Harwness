use super::*;
use harw_protocol::channel::CLIENT_DOMAINS;
use http::{HeaderValue, Version, header::SEC_WEBSOCKET_PROTOCOL};

#[test]
fn isolated_upgrade_admits_one_exact_version_without_query_or_alias()
-> Result<(), Box<dyn std::error::Error>> {
    for channel in CLIENT_DOMAINS.into_iter().chain([ClientChannel::Dod]) {
        let (path, protocol) = channel.session_wire_route().ok_or("missing route")?;
        let make = || upgrade::client_request_for("localhost", path, protocol).map(|pair| pair.0);
        let mut candidate = make()?;
        assert!(exact_client_upgrade(&candidate, protocol));
        assert!(upgrade::validate_upgrade_for(&candidate, path, protocol).is_ok());
        *candidate.version_mut() = Version::HTTP_10;
        assert!(!exact_client_upgrade(&candidate, protocol));
        let mut candidate = make()?;
        *candidate.uri_mut() = format!("{path}?version=2").parse()?;
        assert!(!exact_client_upgrade(&candidate, protocol));
        let mut candidate = make()?;
        candidate
            .headers_mut()
            .append(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(protocol));
        assert!(!exact_client_upgrade(&candidate, protocol));
        let mut candidate = make()?;
        candidate.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            format!("{protocol}, harw.session.v1").parse()?,
        );
        assert!(!exact_client_upgrade(&candidate, protocol));
        candidate.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            protocol.replace(".v1", ".v2").parse()?,
        );
        assert!(!exact_client_upgrade(&candidate, protocol));
    }
    Ok(())
}
