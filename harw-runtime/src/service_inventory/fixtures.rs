//! Synthetic only. Generate one-field counterfactuals through the real
//! nine-dimension verifier. Identity is a separate test variable, never
//! synthesized in the runtime. No host paths, command, engine or model.

use harw_tool_container::{
    Dimension, Enforcement, Expected, InspectFacts, ObservedMount, verify,
};

use super::readback::{Next, ReadbackInput};

struct Fixture {
    name: &'static str,
    facts: InspectFacts,
    focus: Dimension,
    expected: Enforcement,
}

fn fixtures() -> (Expected, InspectFacts, Vec<Fixture>) {
    use Dimension::*;
    use Enforcement::*;

    // Empty expected mounts isolate the verifier from host-path construction.
    let expected = Expected {
        mounts: Vec::new(),
        memory_bytes: 1 << 30,
        pids_limit: 256,
        timeout_s: 300,
    };
    let base = InspectFacts {
        privileged: Some(false),
        cap_add: Some(vec![]),
        cap_drop: Some(vec!["ALL".into()]),
        effective_caps: Some(vec![]),
        network_mode: Some("none".into()),
        read_only_rootfs: Some(true),
        security_opt: Some(vec!["no-new-privileges".into()]),
        memory_bytes: Some(expected.memory_bytes),
        memory_swap_bytes: Some(expected.memory_bytes),
        pids_limit: Some(expected.pids_limit),
        mounts: Some(vec![]),
        timeout_s: Some(expected.timeout_s),
        ..InspectFacts::default()
    };

    let mut cases = Vec::new();
    macro_rules! case {
        ($name:literal, $dimension:ident, $state:ident, $field:ident, $value:expr) => {
            cases.push(Fixture {
                name: $name,
                focus: $dimension,
                expected: $state,
                facts: InspectFacts { $field: $value, ..base.clone() },
            });
        };
    }

    case!("privilege-absent", Privilege, Unverifiable, privileged, None);
    case!("privileged", Privilege, NotEnforced, privileged, Some(true));
    case!("add-absent", Privilege, Unverifiable, cap_add, None);
    case!("added-cap", Privilege, NotEnforced, cap_add, Some(vec!["CHOWN".into()]));
    case!("network-absent", Network, Unverifiable, network_mode, None);
    case!("network-bridge", Network, NotEnforced, network_mode, Some("bridge".into()));
    case!("network-host", Network, NotEnforced, network_mode, Some("host".into()));
    case!("rootfs-absent", RootFs, Unverifiable, read_only_rootfs, None);
    case!("rootfs-writable", RootFs, NotEnforced, read_only_rootfs, Some(false));
    case!("effective-absent", Capabilities, Unverifiable, effective_caps, None);
    case!("effective-nonempty", Capabilities, NotEnforced, effective_caps,
        Some(vec!["CHOWN".into()]));
    case!("drop-absent", Capabilities, Enforced, cap_drop, None);
    case!("nnp-absent", NoNewPrivileges, Unverifiable, security_opt, None);
    case!("nnp-empty", NoNewPrivileges, NotEnforced, security_opt, Some(vec![]));
    case!("nnp-false", NoNewPrivileges, NotEnforced, security_opt,
        Some(vec!["no-new-privileges=false".into()]));
    case!("nnp-equals", NoNewPrivileges, Enforced, security_opt,
        Some(vec!["no-new-privileges=true".into()]));
    case!("nnp-colon", NoNewPrivileges, Enforced, security_opt,
        Some(vec!["no-new-privileges:true".into()]));

    let ceiling = expected.memory_bytes;
    case!("memory-absent", Memory, Unverifiable, memory_bytes, None);
    case!("memory-zero", Memory, NotEnforced, memory_bytes, Some(0));
    case!("memory-over", Memory, NotEnforced, memory_bytes, Some(ceiling + 1));
    case!("memory-under", Memory, Enforced, memory_bytes, Some(ceiling / 2));
    case!("swap-absent", Memory, Unverifiable, memory_swap_bytes, None);
    case!("swap-zero", Memory, NotEnforced, memory_swap_bytes, Some(0));
    case!("swap-negative", Memory, NotEnforced, memory_swap_bytes, Some(-1));
    case!("swap-double", Memory, NotEnforced, memory_swap_bytes, Some(ceiling * 2));
    case!("pids-absent", Pids, Unverifiable, pids_limit, None);
    case!("pids-zero", Pids, NotEnforced, pids_limit, Some(0));
    case!("pids-negative", Pids, NotEnforced, pids_limit, Some(-1));
    case!("pids-over", Pids, NotEnforced, pids_limit, Some(257));
    case!("pids-under", Pids, Enforced, pids_limit, Some(128));
    case!("timeout-absent", Timeout, Unverifiable, timeout_s, None);
    case!("timeout-zero", Timeout, NotEnforced, timeout_s, Some(0));
    case!("timeout-over", Timeout, NotEnforced, timeout_s, Some(301));
    case!("timeout-under", Timeout, Enforced, timeout_s, Some(299));
    case!("mounts-absent", Mounts, Unverifiable, mounts, None);
    case!("unexpected-mount", Mounts, NotEnforced, mounts, Some(vec![ObservedMount {
        kind: "volume".into(),
        name: Some("synthetic".into()),
        source: None,
        destination: "/fixture".into(),
        rw: false,
    }]));

    (expected, base, cases)
}

#[test]
fn one_change_at_a_time_with_identity_contrasts() {
    let (expected, base, cases) = fixtures();
    assert!(cases.len() >= 30);
    for (index, case) in cases.iter().enumerate() {
        assert_ne!(case.facts, base, "{}", case.name);
        assert!(cases.iter().take(index).all(|other| other.facts != case.facts));
        let report = verify(&expected, &case.facts);
        assert_eq!(report.get(case.focus), Some(case.expected), "{}", case.name);
        assert_eq!(ReadbackInput::from_plan(&report), None);
        for identity in [Enforcement::Enforced, Enforcement::NotEnforced, Enforcement::Unverifiable] {
            let mut entries = report.entries().to_vec();
            entries.push((Dimension::Identity, identity));
            let label = match (identity, case.expected) {
                (Enforcement::Enforced, Enforcement::Unverifiable) => Next::Ask(case.focus),
                _ => Next::Abstain,
            };
            assert_eq!(ReadbackInput::project(&entries).map(|r| r.next()), Some(label), "{}", case.name);
        }
    }
}

#[test]
fn a_second_unknown_or_counterexample_prevents_a_single_question() {
    let (expected, _, cases) = fixtures();
    for case in cases.into_iter().filter(|case| {
        case.expected == Enforcement::Unverifiable && case.focus != Dimension::Network
    }) {
        for network_mode in [None, Some("bridge".to_owned())] {
            let facts = InspectFacts { network_mode, ..case.facts.clone() };
            let mut entries = verify(&expected, &facts).entries().to_vec();
            entries.push((Dimension::Identity, Enforcement::Enforced));
            assert_eq!(
                ReadbackInput::project(&entries).map(|r| r.next()),
                Some(Next::Abstain),
                "{}",
                case.name
            );
        }
    }
}
