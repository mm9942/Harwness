//! The settings, the probe policy and the retained roster have to agree. No
//! signer, journal or AuthHub is opened here.
use super::*;
use crate::onion_identity::{private_dirs, write_private};
use data_encoding::HEXLOWER;
use harw_node_transport::ML_DSA_65_PUBLIC_KEY_LEN;
use serde_json::{Value, json};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
const ANCHOR: Digest = [8; 32];
const FLOOR: Digest = [9; 32];

fn scope(id: u8) -> TestResult<RouteScope> {
    Ok(RouteScope {
        deployment: "deployment".into(),
        service: "agent-internal".into(),
        plane: RolloverPlane::Internal,
        node: "host".into(),
        transport_fingerprint: [1; 32],
        tenant: "tenant".into(),
        recipient_node: format!("peer-{id}"),
        recipient_fingerprint: node_key_fingerprint(&vec![id; ML_DSA_65_PUBLIC_KEY_LEN])
            .ok_or("fingerprint")?,
        enrollment_revision: u64::from(id),
        policy_revision: 10 + u64::from(id),
        authority_id: format!("authority-{id}"),
        authority_version: 1,
    })
}

fn public(id: u8) -> String {
    HEXLOWER.encode(&[id; ML_DSA_65_PUBLIC_KEY_LEN])
}

/// The three documents of a primary with these additional peers.
struct Documents {
    settings: Value,
    probe: Value,
    roster: Value,
}

impl Documents {
    fn new(ids: &[u8]) -> TestResult<Self> {
        let mut roles = Vec::new();
        let mut required = Vec::new();
        for id in ids {
            let common = json!({
                "scope": scope(*id)?, "recipient_public_key_hex": public(*id),
                "authority_public_key_hex": format!("a{id}"),
                "authority_directory": format!("/authority-{id}"),
                "journal_directory": format!("/journal-{id}"),
            });
            let mut role = common.clone();
            role["exchange_directory"] = format!("/exchange-{id}").into();
            role["retained_checkpoint"] = json!(FLOOR);
            roles.push(role);
            let mut entry = common;
            entry["recovery_directory"] = format!("/exchange-{id}").into();
            entry["genesis"] = json!({"generation": 1, "locator": "genesis"});
            entry["joined_record"] = json!(ANCHOR);
            entry["genesis_high_water"] = 1.into();
            entry["joined_lineage"] = json!(ANCHOR);
            entry["retained_checkpoint"] = json!(vec![7; 32]);
            entry["provision"] = false.into();
            entry["reconcile"] = false.into();
            required.push(entry);
        }
        let peers = [1, 2, 3, 4]
            .map(|id| json!({"node": format!("peer-{id}"), "public_key_hex": public(id)}));
        let additional = ids
            .iter()
            .map(|id| {
                json!({
                    "recipient": format!("peer-{id}"), "enrollment_revision": id,
                    "policy_revision": 10 + id,
                })
            })
            .collect::<Vec<_>>();
        Ok(Self {
            settings: json!({"version": 1, "recipients": roles}),
            probe: json!({
                "service_id": "agent-internal", "peers": peers,
                "rollover_probe_policy": {
                    "deployment": "deployment", "tenant": "tenant", "recipient": "peer-1",
                    "enrollment_revision": 1, "policy_revision": 11,
                    "peer_registry_digest": ContentDigest::of(b"registry"),
                    "additional": additional,
                },
            }),
            roster: json!({"version": VERSION, "anchor": ANCHOR, "required": required}),
        })
    }

    fn select(&self, directory: &Path) -> TestResult<Vec<Participant>> {
        write_private(&directory.join(ROSTER), &serde_json::to_vec(&self.roster)?)?;
        self.select_retained(directory)
    }

    fn select_retained(&self, directory: &Path) -> TestResult<Vec<Participant>> {
        Ok(required(
            &serde_json::to_vec(&self.settings)?,
            toml::to_string(&self.probe)?.as_bytes(),
            directory,
            &scope(1)?,
            ANCHOR,
        )?)
    }
}

fn directory() -> TestResult<tempfile::TempDir> {
    let root = tempfile::tempdir()?;
    private_dirs(root.path())?;
    Ok(root)
}

#[test]
fn matching_documents_select_every_peer_with_its_configured_floor() -> TestResult {
    let root = directory()?;
    let documents = Documents::new(&[2, 3])?;
    let selected = documents.select(root.path())?;
    assert_eq!(selected.len(), 2);
    for (participant, id) in selected.iter().zip([2, 3]) {
        let participant = Retained::of(participant)?;
        assert!(participant.scope == scope(id)?);
        assert_eq!(participant.retained_checkpoint, FLOOR);
        assert!(!participant.provision && !participant.reconcile);
    }
    let retained = PrivateDirectory::open(root.path())?;
    verify_enrollment(&retained, ANCHOR, &selected)?;
    assert!(verify_enrollment(&retained, [1; 32], &selected).is_err());
    assert!(verify_enrollment(&retained, ANCHOR, &selected[..1]).is_err());
    assert!(verify_enrollment(&retained, ANCHOR, &[]).is_err());
    write_private(&root.path().join(DECISION), b"{}")?;
    assert!(verify_enrollment(&retained, ANCHOR, &selected).is_err());
    Ok(())
}

#[test]
fn a_single_recipient_has_no_roster() -> TestResult {
    let root = directory()?;
    let mut documents = Documents::new(&[])?;
    assert!(documents.select_retained(root.path())?.is_empty());
    documents.settings = json!({"version": 1});
    assert!(documents.select_retained(root.path())?.is_empty());
    verify_enrollment(&PrivateDirectory::open(root.path())?, ANCHOR, &[])?;
    // A leftover roster still names a required peer.
    documents.roster = Documents::new(&[2])?.roster;
    assert!(documents.select(root.path()).is_err());
    Ok(())
}

#[test]
fn any_difference_between_the_documents_is_refused() -> TestResult {
    type Change = fn(&mut Documents);
    let changes: [(&str, Change); 15] = [
        ("policy order", |d| {
            if let Some(rows) = d.probe["rollover_probe_policy"]["additional"].as_array_mut() {
                rows.reverse();
            }
        }),
        ("roster order", |d| {
            if let Some(rows) = d.roster["required"].as_array_mut() {
                rows.reverse();
            }
        }),
        ("fewer roles", |d| {
            if let Some(rows) = d.settings["recipients"].as_array_mut() {
                rows.truncate(1);
            }
        }),
        ("no roles", |d| d.settings["recipients"] = json!([])),
        ("fewer policy peers", |d| {
            d.probe["rollover_probe_policy"]["additional"] = json!([]);
        }),
        ("revision", |d| {
            d.probe["rollover_probe_policy"]["additional"][1]["policy_revision"] = 99.into();
        }),
        ("pin", |d| {
            d.probe["peers"][2]["public_key_hex"] = public(4).into();
        }),
        ("duplicate pin", |d| {
            d.probe["peers"][3]["node"] = "peer-3".into();
        }),
        ("plane", |d| {
            d.settings["recipients"][0]["scope"]["plane"] = "client".into();
            d.roster["required"][0]["scope"]["plane"] = "client".into();
        }),
        ("checkpoint", |d| {
            d.settings["recipients"][0]["retained_checkpoint"] = Value::Null;
        }),
        ("provision", |d| {
            d.settings["recipients"][0]["provision"] = true.into();
        }),
        ("reconcile", |d| {
            d.settings["recipients"][0]["reconcile"] = true.into();
        }),
        ("directory", |d| {
            d.settings["recipients"][1]["exchange_directory"] = "/other".into();
        }),
        ("anchor", |d| d.roster["anchor"] = json!(vec![3; 32])),
        ("version", |d| d.roster["version"] = 9.into()),
    ];
    let root = directory()?;
    for (name, change) in changes {
        let mut documents = Documents::new(&[2, 3])?;
        change(&mut documents);
        assert!(documents.select(root.path()).is_err(), "{name}");
    }
    let documents = Documents::new(&[2, 3])?;
    std::fs::remove_file(root.path().join(ROSTER))?;
    assert!(documents.select_retained(root.path()).is_err());
    documents.select(root.path())?;
    Ok(())
}
