use harw_protocol::operator_command::{CommandSpec, ProfileInfo, Receipt};
use harw_types::NodeId;

fn specification() -> CommandSpec {
    CommandSpec {
        node: NodeId::try_from_str("command-node").expect("valid fixture node"),
        profile: "maintenance".into(),
        cwd: "diagnostics".into(),
        argv: vec!["/usr/bin/printf".into(), "%s".into(), "one".into()],
    }
}

#[test]
fn digest_binds_exact_node_profile_cwd_and_argument_boundaries() {
    let input = specification();
    let digest = input.digest().expect("valid command");
    let mut different_node = input.clone();
    different_node.node = NodeId::try_from_str("other-node").expect("valid fixture node");
    let mut different_profile = input.clone();
    different_profile.profile = "other".into();
    let mut different_cwd = input.clone();
    different_cwd.cwd = "other".into();
    let mut different_argv = input.clone();
    different_argv.argv.splice(1.., ["%sone".into()]);
    for different in [
        different_node,
        different_profile,
        different_cwd,
        different_argv,
    ] {
        assert_ne!(different.digest().expect("valid mutated command"), digest);
    }
    let receipt = Receipt {
        request_id: "abcdefabcdefabcdefabcdefabcdefab".into(),
        digest,
    };
    assert_eq!(
        Receipt::parse(&receipt.token()).expect("receipt round trip"),
        receipt
    );
}

#[test]
fn request_rejects_traversal_and_unbounded_parameters() {
    for cwd in ["../root", "/root", "work/subdir", "", ".."] {
        let mut input = specification();
        input.cwd = cwd.into();
        assert!(input.digest().is_err());
    }
    let mut input = specification();
    input.argv[0] = "printf".into();
    assert!(input.digest().is_err());
    input.argv[0] = "/usr/bin/printf".into();
    input.argv[1] = "x".repeat(16_384);
    assert!(input.digest().is_err());
}

#[test]
fn owner_host_profile_binds_reserved_id_root_account_and_exact_cwd() {
    for (id, account, cwd, valid) in [
        ("owner-root", "root", "/root", true),
        ("owner-root-check", "root", "/root", true),
        ("owner-root-", "root", "/root", false),
        ("owner-root", "isolated", "/root", false),
        ("owner-root", "root", "scratch", false),
        ("owner-root", "root", "/root/", false),
        ("maintenance", "root", "scratch", false),
        ("maintenance", "isolated", "/root", false),
        ("maintenance", "isolated", "scratch", true),
    ] {
        let profile = ProfileInfo {
            id: id.into(),
            account: account.into(),
            cwd: cwd.into(),
            argv: vec!["/usr/bin/id".into()],
        };
        assert_eq!(profile.fingerprint().is_ok(), valid, "{id} {account} {cwd}");
    }
    let mut command = specification();
    let isolated = command.digest().expect("isolated spec");
    command.profile = "owner-root".into();
    assert!(command.digest().is_err());
    command.cwd = "/root".into();
    assert_ne!(command.digest().expect("owner host spec"), isolated);
}
