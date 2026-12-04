use harw_session_remote::{ConnectionProfile, ProfileError};
use serde_json::{Value, json};

const OWNER: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";
const HUB: &str = "p53lf57qovyuvwsc6xnrppyply3vtqm7l6pcobkmyqsiofyeznfu5uqd.onion:9443";

fn exported_profile() -> Value {
    json!({
        "version": 1,
        "label": "Lab gateway",
        "endpoint": "[2001:0db8:0:0:0:0:0:1]:8443",
        "server_node_id": "Lab.Node_1-test",
        "server_public_key_hex": "AB".repeat(1952),
        "onion": OWNER.to_ascii_uppercase(),
        "admin_url": " https://admin.example.test/enroll/ ",
        "owner_status_hub": {
            "node_id": "status-hub",
            "public_key_hex": "CD".repeat(1952),
            "onion": HUB.to_ascii_uppercase(),
        },
    })
}

#[test]
fn normalizes_and_round_trips_exported_v1() -> Result<(), Box<dyn std::error::Error>> {
    let profile = ConnectionProfile::from_json(&exported_profile().to_string())?;
    assert_eq!(profile.node_id().as_str(), "Lab.Node_1-test");
    assert_eq!(profile.public_key(), [0xab; 1952]);
    assert_eq!(profile.direct_addr(), Some("[2001:db8::1]:8443".parse()?));
    assert_eq!(
        profile.onion().map(ToString::to_string).as_deref(),
        Some(OWNER)
    );
    let normalized = serde_json::to_value(&profile)?;
    assert_eq!(normalized["version"], 1);
    assert_eq!(normalized["label"], "Lab gateway");
    assert_eq!(normalized["endpoint"], "[2001:db8::1]:8443");
    assert_eq!(normalized["server_public_key_hex"], "ab".repeat(1952));
    assert_eq!(normalized["admin_url"], "https://admin.example.test/enroll");
    assert_eq!(normalized["owner_status_hub"]["node_id"], "status-hub");
    assert_eq!(
        normalized["owner_status_hub"]["public_key_hex"],
        "cd".repeat(1952)
    );
    assert_eq!(normalized["owner_status_hub"]["onion"], HUB);
    assert_eq!(
        ConnectionProfile::from_json(&normalized.to_string())?,
        profile
    );
    Ok(())
}

#[test]
fn rejects_invalid_profiles_and_conflicting_routes() {
    for (field, invalid) in [
        ("version", json!(2)),
        ("label", json!("\n")),
        ("label", json!("é".repeat(65))),
        ("server_node_id", json!("")),
        ("server_node_id", json!("a".repeat(129))),
        ("server_node_id", json!("node:1")),
        ("server_node_id", json!(" node")),
        ("server_public_key_hex", json!("00".repeat(1951))),
        ("server_public_key_hex", json!("00".repeat(1953))),
        ("server_public_key_hex", json!("zz".repeat(1952))),
        ("endpoint", json!("localhost:443")),
        ("endpoint", json!("127.0.0.1:0")),
        ("endpoint", json!("0.0.0.0:443")),
        ("endpoint", json!("224.0.0.1:443")),
        ("endpoint", json!("255.255.255.255:443")),
        ("endpoint", json!(OWNER)),
        ("onion", json!(OWNER.replace(":443", ":0"))),
        ("onion", json!(format!("x{}", &OWNER[1..]))),
        ("admin_url", json!("http://localhost.example.test")),
        ("admin_url", json!("https://example.test?auth=a")),
        ("tenant", json!("other")),
    ] {
        let mut value = exported_profile();
        value[field] = invalid;
        assert!(
            ConnectionProfile::from_json(&value.to_string()).is_err(),
            "{field}"
        );
    }

    for (field, conflicting) in [
        ("node_id", json!("Lab.Node_1-test")),
        ("public_key_hex", json!("ab".repeat(1952))),
        ("onion", json!(OWNER.replace(":443", ":9443"))),
    ] {
        let mut value = exported_profile();
        value["owner_status_hub"][field] = conflicting;
        assert!(
            ConnectionProfile::from_json(&value.to_string()).is_err(),
            "{field}"
        );
    }
}

#[test]
fn accepts_single_routes_and_bounds_document_size() -> Result<(), Box<dyn std::error::Error>> {
    let mut value = exported_profile();
    let fields = value.as_object_mut().ok_or("expected JSON object")?;
    fields.remove("endpoint");
    fields.remove("owner_status_hub");
    let profile = ConnectionProfile::from_json(&value.to_string())?;
    assert!(profile.direct_addr().is_none());
    assert!(serde_json::to_value(&profile)?.get("endpoint").is_none());

    let source = value.to_string();
    let max = 16 * 1024;
    assert!(ConnectionProfile::from_json(&format!("{source:width$}", width = max)).is_ok());
    assert!(matches!(
        ConnectionProfile::from_json(&format!("{source:width$}", width = max + 1)),
        Err(ProfileError::TooLarge),
    ));

    let fields = value.as_object_mut().ok_or("expected JSON object")?;
    fields.remove("onion");
    assert!(ConnectionProfile::from_json(&value.to_string()).is_err());
    value["endpoint"] = json!("127.0.0.1:443");
    value["admin_url"] = json!("http://localhost:8080/");
    assert!(ConnectionProfile::from_json(&value.to_string()).is_ok());
    Ok(())
}
