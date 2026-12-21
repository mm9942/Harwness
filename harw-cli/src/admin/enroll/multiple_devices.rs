use super::*;

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

fn request(node: &str, fill: u8) -> Pending {
    Pending {
        id: format!("request-{fill}"),
        node_id: node.into(),
        public_key: vec![fill; ML_DSA_65_PUBLIC_KEY_LEN],
        label: format!("device {fill}"),
        ip: "127.0.0.1".into(),
        created_ms: 1,
        deadline: Instant::now() + Duration::from_secs(60),
        approval: Some(RecordedApproval {
            tier: PermissionTier::Operator,
            approve_optin: false,
            phase: ApprovalPhase::Applying,
        }),
    }
}

#[test]
fn second_approval_preserves_exact_first_pin_and_registry() -> TestResult {
    let dir = tempfile::tempdir()?;
    let remote = dir.path();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(remote, std::fs::Permissions::from_mode(0o700))?;
    }
    let old = request("first", 1);
    let next = request("second", 2);
    apply_approval(remote, "tenant", &old)?;
    let path = remote.join(PEERS_FILE);
    let first = std::fs::read_to_string(&path)?;
    preflight_approval(remote, "tenant", &next, PermissionTier::Operator, false)?;
    apply_approval(remote, "tenant", &next)?;
    let after = std::fs::read_to_string(&path)?;
    assert!(after.starts_with(&first));
    assert_eq!(after.lines().count(), 2);
    assert!(verify_approval(remote, "tenant", &old)?);
    assert!(verify_approval(remote, "tenant", &next)?);
    let duplicate = request("different-node", 1);
    assert!(apply_approval(remote, "tenant", &duplicate).is_err());
    assert_eq!(std::fs::read_to_string(&path)?, after);
    assert_eq!(
        approval_registry_records(&DeviceRegistry::new(remote))?.len(),
        2
    );
    Ok(())
}

#[test]
fn malformed_duplicate_or_reused_pins_block_even_unrelated_additions() {
    let peer = request("first", 1);
    let next = request("second", 2);
    let key = hex_of(&peer.public_key);
    assert_eq!(
        require_exact_pin(&format!("# comment\nfirst | {key}"), &peer),
        Ok(true)
    );
    for text in [
        format!("first|{key}\nfirst|{key}"),
        format!("first|{key}\nother|{key}"),
        format!("first|{key}\ninvalid"),
        format!("first|{key}\nother|ff"),
    ] {
        assert!(require_exact_pin(&text, &next).is_err());
    }
}
