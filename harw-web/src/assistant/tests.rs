use super::*;

fn headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(ORIGIN, HeaderValue::from_static("https://control.example"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
    headers.insert(
        "x-harw-assistant-csrf",
        HeaderValue::from_static("bootstrap"),
    );
    headers
}

fn parse(headers: &HeaderMap) -> Option<BrowserAccess> {
    BrowserAccess::parse(
        headers,
        PeerCredentials::new(1, 2000, 1000),
        "uid:2000",
        None,
    )
}

#[test]
fn exact_origin_and_anti_csrf_headers_are_required() {
    assert!(valid_origin("https://control.example:8443"));
    for origin in [
        "https://control.example/",
        "http://control.example",
        "https://control.example:443",
        "https://control.example@other",
        "https://Control.example",
        "null",
        "https://a.example:0",
        "https://a.example?path",
        "https://a.example/access",
    ] {
        assert!(!valid_origin(origin));
    }
    assert!(parse(&headers()).is_some());
    for name in [
        "origin",
        "sec-fetch-site",
        "content-type",
        "x-harw-assistant-csrf",
    ] {
        let mut h = headers();
        h.remove(name);
        assert!(parse(&h).is_none());
        let mut h = headers();
        h.append(name, HeaderValue::from_static("other"));
        assert!(parse(&h).is_none());
    }
    let mut h = headers();
    h.insert("sec-fetch-site", HeaderValue::from_static("same-site"));
    assert!(parse(&h).is_none());
}

#[test]
fn host_only_cookie_is_unique_secret_and_short_lived() -> Result<(), Box<dyn std::error::Error>> {
    let cookie = "f".repeat(64);
    let mut h = headers();
    h.insert(
        COOKIE,
        HeaderValue::from_str(&format!("{COOKIE_NAME}={cookie}"))?,
    );
    let access = parse(&h).ok_or("missing access")?;
    assert_eq!(access.session.as_ref(), Some(&cookie));
    access.issue(&cookie)?;
    assert!(access.issue(&cookie).is_err());
    let value = access.response_cookie.get().ok_or("missing cookie")?;
    assert!(value.is_sensitive());
    assert!(
        value
            .to_str()?
            .ends_with("; Path=/; Max-Age=900; Secure; HttpOnly; SameSite=Strict")
    );
    h.append(
        COOKIE,
        HeaderValue::from_str(&format!("{COOKIE_NAME}={cookie}"))?,
    );
    assert!(parse(&h).is_none());
    Ok(())
}

#[test]
fn legacy_sends_never_enable_encrypted_retention_implicitly() {
    let parse = |value| serde_json::from_value::<AssistantCommand>(value);
    assert!(matches!(
        parse(serde_json::json!({"action":"send","text":"ok","head":"x"})),
        Ok(AssistantCommand::Send { recover: false, .. })
    ));
    assert!(matches!(
        parse(serde_json::json!({"action":"send","text":"ok","head":"x","recover":true})),
        Ok(AssistantCommand::Send { recover: true, .. })
    ));
}

#[test]
fn navigation_summary_is_a_separate_command_without_arguments() {
    assert!(matches!(
        serde_json::from_value::<AssistantCommand>(serde_json::json!({"action":"summary"})),
        Ok(AssistantCommand::Summary {})
    ));
}

#[test]
fn browser_cannot_supply_an_identity_or_an_arbitrary_operation() {
    for command in [
        serde_json::json!({"action":"select","choice":"x","tenant":"other"}),
        serde_json::json!({"action":"login","host":"other"}),
        serde_json::json!({"action":"summary","instance":"other"}),
        serde_json::json!({"action":"session_context","session":"foreign"}),
        serde_json::json!({"action":"session_context","grant_revision":1}),
        serde_json::json!({"action":"rpc","method":"session.send"}),
        serde_json::json!({"action":"send","text":"ok","head":"x","checkpoint":"forged"}),
        serde_json::json!({"action":"send","text":"ok","head":"x","recover":"on"}),
        serde_json::json!({"action":"receipt","restart":true,"checkpoint":"forged"}),
        serde_json::json!({"action":"original_question","review":"x","ticket":"forged"}),
        serde_json::json!({"action":"assigned_incidents","source":"foreign"}),
        serde_json::json!({"action":"answer","review":"x","choice":"allow_current"}),
        serde_json::json!({"action":"setup","device":"other"}),
        serde_json::json!({"action":"notebook","operation":{"op":"list","query":"","archived":false,"offset":20}}),
        serde_json::json!({"action":"notebook","operation":{"op":"save","review":"x","text":"ok","expected":7}}),
        serde_json::json!({"action":"notebook","operation":{"op":"delete","review":"x","id":"other"}}),
        serde_json::json!({"action":"notebook","operation":{"op":"cancel_schedule","id":"other"}}),
        serde_json::json!({"action":"notebook","operation":{"op":"suggest","turn":"visible","head":"token","text":"replacement"}}),
        serde_json::json!({"action":"notebook","operation":{"op":"confirm_suggestion","review":"token","id":"other"}}),
        serde_json::json!({"action":"notebook","operation":{"op":"confirm_suggestion","review":"token","text":"replacement"}}),
        serde_json::json!({"action":"manage","operation":{"op":"scheduling","note":"handle","note_revision":9}}),
        serde_json::json!({"action":"manage","operation":{"op":"apply","review":"token","change":{"kind":"remind","id":"x",
            "due_at":"utc","expires_at":"utc","time_zone":"UTC","message":"replacement"}}}),
        serde_json::json!({"action":"mark_read","head":"token","through":"forged"}),
        serde_json::json!({"action":"endpoint","target":"token","operation":{"op":"raw_log"}}),
        serde_json::json!({"action":"endpoint","target":"token","operation":{"op":"snapshot","reset":true,"after":999}}),
        serde_json::json!({"action":"endpoint","target":"token","operation":{"op":"start_capture","review":"x","seconds":600}}),
        serde_json::json!({"action":"endpoint","target":"token","operation":{"op":"unsubscribe","id":123}}),
        serde_json::json!({"action":"apply_settings","review":"x","choice":0,"model":"unreviewed"}),
        serde_json::json!({"action":"apply_lifecycle","review":"x","work":true}),
        serde_json::json!({"action":"apply_lifecycle","review":"x","pause":false}),
    ] {
        assert!(
            serde_json::from_value::<AssistantRequest>(serde_json::json!({"command":command}))
                .is_err()
        );
    }
}
