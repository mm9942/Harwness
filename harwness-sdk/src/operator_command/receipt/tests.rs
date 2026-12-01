use super::*;

fn source(target: &str, server_key: u8, caller: &str, caller_key: u8) -> ReceiptSource {
    ReceiptSource::new(target, [server_key; 32], caller, [caller_key; 32]).expect("valid source")
}

#[test]
fn saved_receipt_matches_only_the_original_server_and_credential() {
    let original = source("node-a", 1, "device-a", 2);
    let wire = remote::Receipt {
        request_id: "abcdefabcdefabcdefabcdefabcdefab".into(),
        digest: [3; 32],
    };
    let receipt = OperatorCommandReceipt::new(wire.clone(), Arc::new(original.clone()));
    let restored = OperatorCommandReceipt::parse(&receipt.token()).expect("saved reference opens");
    assert_eq!(restored.wire(), &wire);
    assert_eq!(restored.require_source(&original), Ok(()));
    for different in [
        source("node-b", 1, "device-a", 2),
        source("node-a", 8, "device-a", 2),
        source("node-a", 1, "device-b", 2),
        source("node-a", 1, "device-a", 8),
    ] {
        assert_eq!(
            restored.require_source(&different),
            Err(OperatorCommandError::ForeignSource)
        );
    }
    assert!(matches!(
        OperatorCommandReceipt::parse(&wire.token()),
        Err(OperatorCommandError::Invalid)
    ));
}

#[cfg(feature = "operator-command-shared-carrier")]
#[test]
fn platform_wire_receipt_keeps_both_original_keys() {
    let wire = remote::Receipt {
        request_id: "abcdefabcdefabcdefabcdefabcdefab".into(),
        digest: [3; 32],
    }
    .token();
    let bound =
        OperatorCommandReceipt::bind_wire_token(&wire, "node-a", [1; 32], "device-a", [2; 32])
            .expect("bound carrier reply");
    let restored =
        OperatorCommandReceipt::parse(&bound.token()).expect("receipt saved before commit");
    assert_eq!(
        restored.wire_token_for_source("node-a", [1; 32], "device-a", [2; 32]),
        Ok(wire)
    );
    assert_eq!(
        restored.wire_token_for_source("node-a", [9; 32], "device-a", [2; 32]),
        Err(OperatorCommandError::ForeignSource)
    );
    assert_eq!(
        restored.wire_token_for_source("node-a", [1; 32], "device-a", [9; 32]),
        Err(OperatorCommandError::ForeignSource)
    );
}

#[test]
fn saved_receipt_rejects_bad_version_or_unbounded_envelope() {
    let bound = OperatorCommandReceipt::new(
        remote::Receipt {
            request_id: "abcdefabcdefabcdefabcdefabcdefab".into(),
            digest: [3; 32],
        },
        Arc::new(source("node-a", 1, "device-a", 2)),
    );
    for malformed in [
        bound.token().replacen("command1", "command2", 1),
        format!("{}:extra", bound.token()),
        bound.token().replacen("node-a", &"a".repeat(500), 1),
        bound.token().replacen("node-a", "node/a", 1),
        bound
            .token()
            .replacen(&"01".repeat(32), &"00".repeat(32), 1),
    ] {
        assert!(matches!(
            OperatorCommandReceipt::parse(&malformed),
            Err(OperatorCommandError::Invalid)
        ));
    }
}
