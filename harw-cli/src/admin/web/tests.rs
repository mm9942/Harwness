//! The admin pages with real policy, enrollment and list files. A held worker
//! lock takes the place of the running gateway.

use std::{collections::BTreeSet, fs, path::Path};

use aws_lc_rs::signature::{KeyPair as _, ML_DSA_65_SIGNING, PqdsaKeyPair};
use harw_node_transport::{
    ML_DSA_65_PUBLIC_KEY_LEN, ML_DSA_65_SIGNATURE_LEN, enrollment_proof_message,
    node_key_fingerprint,
};
use harw_protocol::device_access::{
    Approval, Choice, DecidedBy, End, FailureCode, Kind, Reply as Answer, Row, State, Term,
};
use harw_types::{DeviceId, PermissionTier};

use super::{texts::Lang, *};
use crate::{
    device_access::{LocalOwner, WorkerLock, finish, take_worker_lock},
    session_serve::private_dir,
    session_serve_remote::{device_join::apply_waiting_at_start, remote_state_dir},
};

type Test<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const GATEWAY: [u8; ML_DSA_65_PUBLIC_KEY_LEN] = [9; ML_DSA_65_PUBLIC_KEY_LEN];
const BOSS: [u8; ML_DSA_65_PUBLIC_KEY_LEN] = [1; ML_DSA_65_PUBLIC_KEY_LEN];
const TABLET: [u8; ML_DSA_65_PUBLIC_KEY_LEN] = [2; ML_DSA_65_PUBLIC_KEY_LEN];
const CSRF: &str = "session-token";
const IP: &str = "127.0.0.1";
const LIST: &str = "device-access-v1.json";
const RESTART: &str = "systemctl --user restart harw-gateway.service";

struct Phone {
    key: PqdsaKeyPair,
    public: Vec<u8>,
    node: String,
}

fn phone(seed: u8) -> Test<Phone> {
    let key = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[seed; 32]).map_err(|_| "seed")?;
    let public = key.public_key().as_ref().to_vec();
    let id = blake3::hash(&public).to_hex();
    let node = format!("phone-{}", id.as_str().get(..32).ok_or("node ID")?);
    Ok(Phone { key, public, node })
}

fn write(path: &Path, data: &str) -> Test {
    use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
    fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)?
        .write_all(data.as_bytes())?;
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(bytes)
}

fn encode(fields: &[(&str, &str)]) -> String {
    let escape = |text: &str| -> String {
        text.bytes()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() {
                    char::from(byte).to_string()
                } else {
                    format!("%{byte:02X}")
                }
            })
            .collect()
    };
    fields
        .iter()
        .map(|(name, value)| format!("{}={}", escape(name), escape(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The value of the first input of this name, as a browser would send it.
fn field(body: &str, name: &str) -> Test<String> {
    let start = format!("name=\"{name}\" value=\"");
    let (_, rest) = body.split_once(&start).ok_or("missing field")?;
    let (value, _) = rest.split_once('"').ok_or("open field")?;
    Ok(value
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&"))
}

/// What the form of a review page sends.
struct Shown {
    id: String,
    revision: String,
    review: String,
    choice: String,
}

impl Shown {
    fn on(page: &Reply) -> Test<Self> {
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert!(page.body.contains("action=\"/access/decide\""));
        Ok(Self {
            id: field(&page.body, "id")?,
            revision: field(&page.body, "revision")?,
            review: field(&page.body, "review")?,
            choice: field(&page.body, "choice")?,
        })
    }

    fn fields(&self) -> [(&str, &str); 4] {
        [
            ("id", &self.id),
            ("revision", &self.revision),
            ("review", &self.review),
            ("choice", &self.choice),
        ]
    }
}

fn location(reply: &Reply) -> Option<&str> {
    reply
        .headers
        .iter()
        .find(|(name, _)| *name == "location")
        .map(|(_, value)| value.as_str())
}

struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    remote: PathBuf,
    app: Arc<App>,
}

impl Fixture {
    /// One owner device and no gateway.
    fn new() -> Test<Self> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?.join("home");
        let remote = remote_state_dir(&home)?;
        private_dir(&remote)?;
        write(
            &home.join("config.toml"),
            "[session_listener]\nnode_id = \"gateway\"\n[admin]\ntenant = \"tenant\"\n",
        )?;
        write(
            &remote.join(PEERS_FILE),
            &format!("boss-node|{}\n", hex(&BOSS)),
        )?;
        write(
            DeviceRegistry::new(&remote).path(),
            "boss-node|boss|tenant|owner|active|Boss|approve\n",
        )?;
        let server = ServerIdentity {
            node_id: "gateway".into(),
            public_key_hex: hex(&GATEWAY),
            endpoint: "127.0.0.1:7443".into(),
            onion_locator_file: None,
            rollover_config: None,
            admin_url: None,
        };
        let admin = AdminSection {
            tenant: "tenant".into(),
            ..AdminSection::default()
        };
        let enroll = EnrollState::open(&home, &server, &admin.tenant)?;
        let app = Arc::new(App {
            home: home.clone(),
            remote_dir: remote.clone(),
            admin,
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
            account: Mutex::new(Account::new("admin".into(), String::new(), String::new())),
            totp_secret: None,
            server,
            sessions: Mutex::new(HashMap::new()),
            login_tokens: Mutex::new(HashMap::new()),
            enroll: Mutex::new(enroll),
            limiter: Mutex::new(Limiter::default()),
            argon_gate: tokio::sync::Semaphore::new(1),
            owner_calls: Mutex::new(()),
        });
        Ok(Self {
            _temp: temp,
            home,
            remote,
            app,
        })
    }

    fn gateway(&self) -> Test<WorkerLock> {
        Ok(take_worker_lock(&self.remote)?.ok_or("worker lock")?)
    }

    /// The next gateway start.
    fn start(&self) -> Test {
        Ok(apply_waiting_at_start(
            &self.home,
            &self.remote,
            node_key_fingerprint(&GATEWAY),
        )?)
    }

    fn registry(&self) -> DeviceRegistry {
        DeviceRegistry::new(&self.remote)
    }

    /// Everything a request could change, as bytes.
    fn files(&self) -> [Option<Vec<u8>>; 4] {
        [
            self.remote.join(LIST),
            self.remote.join(PEERS_FILE),
            self.registry().path().to_path_buf(),
            account::admin_dir(&self.home).join("enrollment-pending-v1.json"),
        ]
        .map(|path| fs::read(path).ok())
    }

    /// Pins and registry only.
    fn policy(&self) -> [Option<Vec<u8>>; 2] {
        let [_, pins, registry, _] = self.files();
        [pins, registry]
    }

    /// Add a device by hand, as an earlier approval left it.
    fn add(&self, phone: &Phone, tenant: &str) -> Test {
        let append = |path: &Path, line: String| -> Test {
            let text = fs::read_to_string(path)?;
            write(path, &format!("{text}{line}\n"))
        };
        append(
            &self.remote.join(PEERS_FILE),
            format!("{}|{}", phone.node, hex(&phone.public)),
        )?;
        append(
            self.registry().path(),
            format!("{0}|{0}|{tenant}|operator|active|Phone", phone.node),
        )
    }

    fn submit(&self, phone: &Phone, label: &str, valid: bool) -> Test<Reply> {
        self.submit_as(phone, label, valid, None)
    }

    /// With `resume` as a phone repeats its open request.
    fn submit_as(
        &self,
        phone: &Phone,
        label: &str,
        valid: bool,
        resume: Option<&str>,
    ) -> Test<Reply> {
        let nonce: serde_json::Value = serde_json::from_str(&self.app.api_nonce(IP).body)?;
        let nonce = nonce["nonce"].as_str().ok_or("nonce")?;
        let bytes = data_encoding::HEXLOWER.decode(nonce.as_bytes())?;
        let message = enrollment_proof_message(&bytes, &phone.node, &phone.public, label);
        let mut signature = vec![0_u8; ML_DSA_65_SIGNATURE_LEN];
        let length = phone
            .key
            .sign(&message, &mut signature)
            .map_err(|_| "signature")?;
        signature.truncate(length);
        if !valid {
            signature[0] ^= 1;
        }
        let mut body = serde_json::json!({
            "nonce": nonce,
            "node_id": phone.node,
            "public_key_hex": hex(&phone.public),
            "label": label,
            "signature_hex": hex(&signature),
        });
        if let Some(id) = resume {
            body["resume"] = serde_json::json!(id);
        }
        Ok(self.app.api_enroll(IP, body.to_string().as_bytes()))
    }

    /// A verified device that waits. Returns its enrollment ID.
    fn enroll(&self, phone: &Phone, label: &str) -> Test<String> {
        let reply = self.submit(phone, label, true)?;
        assert_eq!(reply.status, StatusCode::OK);
        let answer: serde_json::Value = serde_json::from_str(&reply.body)?;
        Ok(answer["req"].as_str().ok_or("enrollment ID")?.to_owned())
    }

    async fn send(&self, method: Method, target: &str, body: &str) -> Test<Reply> {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let query = parse_form(query);
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_LANGUAGE, "en-GB,de;q=0.5".parse()?);
        let request = AuthedRequest {
            ip: IP,
            method: &method,
            path,
            query: &query,
            headers: &headers,
            body: body.as_bytes(),
        };
        Ok(self.app.authed(request, "session", CSRF).await)
    }

    async fn get(&self, target: &str) -> Test<Reply> {
        self.send(Method::GET, target, "").await
    }

    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Test<Reply> {
        let body = encode(&[&[("csrf", CSRF)][..], fields].concat());
        self.send(Method::POST, path, &body).await
    }

    fn rows(&self) -> Test<Vec<Row>> {
        let owner = LocalOwner::open(&self.home, DecidedBy::Local)?;
        match owner.page(None, 20)? {
            Answer::Page(page) => Ok(page.rows),
            _ => Err("request list".into()),
        }
    }

    fn only_row(&self) -> Test<Row> {
        let mut rows = self.rows()?;
        assert_eq!(rows.len(), 1);
        Ok(rows.pop().ok_or("one request")?)
    }

    /// A decision by another owner path at the same time.
    fn decide_elsewhere(&self, choice: Choice) -> Test {
        let row = self.only_row()?;
        let owner = LocalOwner::open(&self.home, DecidedBy::Local)?;
        let Answer::Reviewed { review, .. } =
            owner.review(row.id.clone(), row.revision, choice.clone())?
        else {
            return Err("review".into());
        };
        owner.decide(row.id, row.revision, choice, review)?;
        Ok(())
    }

    fn tier_of(&self, device: &str) -> Test<Option<PermissionTier>> {
        let scan = self.registry().scan()?;
        let mut rows = scan
            .records
            .iter()
            .filter(|record| record.device.as_str() == device && !record.revoked);
        let tier = rows.next().map(|record| record.tier);
        assert!(rows.next().is_none());
        Ok(tier)
    }
}

fn approval(role: PermissionTier, term: Term) -> Choice {
    Choice::Approve(Approval {
        term,
        role: Some(role),
        approvals: false,
        assistant: None,
    })
}

fn approved(row: &Row) -> Test<&Approval> {
    match row.decision.as_ref().map(|decision| &decision.choice) {
        Some(Choice::Approve(approval)) => Ok(approval),
        _ => Err("recorded approval".into()),
    }
}

#[tokio::test]
async fn only_the_reviewed_choice_is_recorded_and_only_once() -> Test {
    let f = Fixture::new()?;
    let gateway = f.gateway()?;
    let phone = phone(7)?;
    let req = f.enroll(&phone, "Pixel")?;
    let policy = f.policy();
    // Looking at a waiting device creates no request.
    let page = f.get(&format!("/enroll?req={req}")).await?;
    assert!(page.body.contains("action=\"/approve\""));
    assert!(f.rows()?.is_empty());

    let page = f
        .post(
            "/approve",
            &[("req", &req), ("tier", "operator"), ("term", "86400")],
        )
        .await?;
    let shown = Shown::on(&page)?;
    assert!(!page.body.contains(RESTART));
    let row = f.only_row()?;
    assert_eq!((row.kind, row.state), (Kind::Join, State::Open));
    assert!(row.decision.is_none());
    assert!(policy == f.policy());

    let back = format!("/enroll?req={req}");
    let reply = f.post("/access/decide", &shown.fields()).await?;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(location(&reply), Some(back.as_str()));
    let row = f.only_row()?;
    assert_eq!(row.state, State::Applying);
    assert_eq!(
        row.decision.as_ref().map(|decision| &decision.by),
        Some(&DecidedBy::Admin)
    );
    let recorded = approved(&row)?;
    assert_eq!(
        (recorded.role, recorded.term, recorded.approvals),
        (Some(PermissionTier::Operator), Term::Seconds(86_400), false)
    );
    let page = f.get(&back).await?;
    assert!(page.body.contains("content=\"3;url=/enroll?req="));

    // The same form again changes nothing.
    let files = f.files();
    let reply = f.post("/access/decide", &shown.fields()).await?;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert!(files == f.files());
    assert!(policy == f.policy());

    drop(gateway);
    f.start()?;
    assert_eq!(f.tier_of(&phone.node)?, Some(PermissionTier::Operator));
    let page = f.get(&back).await?;
    let link = format!("harw://profile?req={req}");
    assert!(page.body.contains(&link));
    assert!(page.body.contains(&format!("content=\"0;url={link}")));
    let files = f.files();
    f.start()?;
    assert!(files == f.files());
    Ok(())
}

#[tokio::test]
async fn a_decision_made_elsewhere_stays_and_is_applied_once() -> Test {
    let f = Fixture::new()?;
    let gateway = f.gateway()?;
    let phone = phone(7)?;
    let req = f.enroll(&phone, "Pixel")?;
    let page = f
        .post("/approve", &[("req", &req), ("tier", "maintainer")])
        .await?;
    let shown = Shown::on(&page)?;
    f.decide_elsewhere(approval(PermissionTier::Observer, Term::UntilRevoked))?;
    let files = f.files();
    let reply = f.post("/access/decide", &shown.fields()).await?;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(reply.body.contains(&Lang::En.text("admin_access.changed")));
    assert!(
        reply
            .body
            .contains(&Lang::En.text("admin_access.state_applying"))
    );
    assert!(!reply.body.contains("action=\"/access/decide\""));
    // An approved device is not removed by a late refusal either.
    let reply = f.post("/reject", &[("req", &req)]).await?;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    let refusal = [
        ("id", shown.id.as_str()),
        ("revision", shown.revision.as_str()),
    ];
    let reply = f.post("/access/refuse", &refusal).await?;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(files == f.files());
    drop(gateway);
    f.start()?;
    assert_eq!(f.tier_of(&phone.node)?, Some(PermissionTier::Observer));
    Ok(())
}

#[tokio::test]
async fn a_form_without_its_token_writes_nothing() -> Test {
    let f = Fixture::new()?;
    let _gateway = f.gateway()?;
    let req = f.enroll(&phone(7)?, "Pixel")?;
    let page = f
        .post("/approve", &[("req", &req), ("tier", "observer")])
        .await?;
    let shown = Shown::on(&page)?;
    let files = f.files();
    let mut fields = shown.fields().to_vec();
    fields.extend([("req", req.as_str()), ("tier", "observer"), ("role", "operator")]);
    let body = encode(&fields);
    for path in [
        "/approve",
        "/reject",
        "/access/review",
        "/access/decide",
        "/access/refuse",
    ] {
        for body in [body.clone(), format!("csrf=wrong&{body}")] {
            let reply = f.send(Method::POST, path, &body).await?;
            assert_eq!(reply.status, StatusCode::FORBIDDEN, "{path}");
            assert!(files == f.files(), "{path}");
        }
    }
    Ok(())
}

#[test]
fn only_an_active_device_with_its_key_learns_that_it_is_approved() -> Test {
    let phone = phone(7)?;
    let keys = |reply: &Reply| -> Test<BTreeSet<String>> {
        assert_eq!(reply.status, StatusCode::OK);
        let answer: serde_json::Value = serde_json::from_str(&reply.body)?;
        Ok(answer
            .as_object()
            .ok_or("object")?
            .keys()
            .cloned()
            .collect())
    };
    let plain: BTreeSet<String> = ["expires_in", "fingerprint", "req"]
        .map(str::to_owned)
        .into();

    let f = Fixture::new()?;
    f.add(&phone, "tenant")?;
    let reply = f.submit(&phone, "Pixel", true)?;
    assert!(keys(&reply)?.is_superset(&plain));
    let answer: serde_json::Value = serde_json::from_str(&reply.body)?;
    assert_eq!(answer["approved"], serde_json::json!(true));
    let own = format!(
        "harw://profile?req={}&data=",
        answer["req"].as_str().ok_or("enrollment ID")?
    );
    assert!(
        answer["link"]
            .as_str()
            .is_some_and(|link| link.starts_with(&own))
    );
    // The request list belongs to the owner paths.
    assert!(!f.remote.join(LIST).exists());

    // A forged proof gets the same refusal as for an unknown device.
    let forged = f.submit(&phone, "Pixel", false)?;
    let unknown = Fixture::new()?.submit(&phone, "Pixel", false)?;
    assert_eq!(forged.status, StatusCode::BAD_REQUEST);
    assert_eq!((forged.status, forged.body), (unknown.status, unknown.body));

    type Change = fn(&Fixture, &Phone) -> Test;
    let states: [(&str, Change); 6] = [
        ("unknown", |_, _| Ok(())),
        ("revoked", |f, phone| {
            f.add(phone, "tenant")?;
            let device = DeviceId::try_from_str(phone.node.as_str())?;
            f.registry().mark_revoked(&device)?;
            Ok(())
        }),
        ("ended", |f, phone| {
            f.add(phone, "tenant")?;
            let device = DeviceId::try_from_str(phone.node.as_str())?;
            f.registry().set_role_end(&device, Some(1))?;
            Ok(())
        }),
        ("other tenant", |f, phone| f.add(phone, "other")),
        ("no pin", |f, phone| {
            f.add(phone, "tenant")?;
            write(
                &f.remote.join(PEERS_FILE),
                &format!("boss-node|{}\n", hex(&BOSS)),
            )
        }),
        ("foreign key", |f, phone| {
            f.add(phone, "tenant")?;
            write(
                &f.remote.join(PEERS_FILE),
                &format!("{}|{}\n", phone.node, hex(&TABLET)),
            )
        }),
    ];
    for (name, change) in states {
        let f = Fixture::new()?;
        change(&f, &phone)?;
        assert_eq!(keys(&f.submit(&phone, "Pixel", true)?)?, plain, "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn a_stale_review_shows_the_new_state_and_records_nothing() -> Test {
    let f = Fixture::new()?;
    let _gateway = f.gateway()?;
    let phone = phone(7)?;
    let req = f.enroll(&phone, "Pixel")?;
    let page = f
        .post("/approve", &[("req", &req), ("tier", "operator")])
        .await?;
    let mut shown = Shown::on(&page)?;
    let files = f.files();
    let digest = shown.review.clone();
    shown.review = "0".repeat(64);
    let reply = f.post("/access/decide", &shown.fields()).await?;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    shown.review = digest;

    let revision = std::mem::replace(&mut shown.revision, "9".into());
    let reply = f.post("/access/decide", &shown.fields()).await?;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    let other = [
        ("id", shown.id.as_str()),
        ("revision", "9"),
        ("role", "observer"),
    ];
    let reply = f.post("/access/review", &other).await?;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(files == f.files());
    shown.revision = revision;

    // The device was added in another way after the review.
    f.add(&phone, "tenant")?;
    let files = f.files();
    let reply = f.post("/access/decide", &shown.fields()).await?;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(reply.body.contains(&Lang::En.text("admin_access.stale")));
    assert!(!reply.body.contains("action=\"/access/decide\""));
    assert!(files == f.files());
    Ok(())
}

#[tokio::test]
async fn owner_rights_and_unknown_values_are_refused() -> Test {
    let f = Fixture::new()?;
    let _gateway = f.gateway()?;
    let req = f.enroll(&phone(7)?, "Pixel")?;
    let bad = [
        [("tier", "owner"), ("term", "86400")],
        [("tier", "root"), ("term", "86400")],
        [("tier", "observer"), ("term", "10")],
        [("tier", "observer"), ("term", "99999999")],
        [("tier", "observer"), ("term", "forever")],
        [("tier", "observer"), ("approve", "maybe")],
    ];
    for [first, second] in bad {
        let reply = f
            .post("/approve", &[("req", &req), first, second])
            .await?;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{first:?} {second:?}");
    }
    assert!(f.rows()?.is_empty());

    let page = f
        .post("/approve", &[("req", &req), ("tier", "observer")])
        .await?;
    let mut shown = Shown::on(&page)?;
    let files = f.files();
    for extra in [
        &[("role", "owner")][..],
        &[("role", "observer"), ("term", "10")],
        &[("role", "observer"), ("right_0", "on")],
        &[("role", "observer"), ("right_x", "on")],
        &[],
    ] {
        let mut fields = vec![
            ("id", shown.id.as_str()),
            ("revision", shown.revision.as_str()),
        ];
        fields.extend_from_slice(extra);
        let reply = f.post("/access/review", &fields).await?;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{extra:?}");
    }
    shown.choice =
        serde_json::to_string(&approval(PermissionTier::Owner, Term::UntilRevoked))?;
    let reply = f.post("/access/decide", &shown.fields()).await?;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(files == f.files());
    Ok(())
}

#[tokio::test]
async fn without_a_gateway_the_next_start_completes_the_first_device() -> Test {
    use std::os::unix::fs::PermissionsExt as _;

    let f = Fixture::new()?;
    fs::remove_dir_all(&f.remote)?;
    let phone = phone(7)?;
    let req = f.enroll(&phone, "Pixel")?;
    let page = f.get("/").await?;
    assert!(page.body.contains(&format!("/enroll?req={req}")));
    assert!(page.body.contains(RESTART));
    assert!(!f.remote.exists());

    let page = f
        .post("/approve", &[("req", &req), ("tier", "maintainer")])
        .await?;
    assert!(page.body.contains(RESTART));
    let shown = Shown::on(&page)?;
    let pins = fs::metadata(f.remote.join(PEERS_FILE))?;
    assert_eq!((pins.len(), pins.permissions().mode() & 0o777), (0, 0o600));

    let reply = f.post("/access/decide", &shown.fields()).await?;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(f.only_row()?.state, State::Applying);
    assert_eq!(f.policy(), [Some(Vec::new()), None]);
    let page = f.get(&format!("/enroll?req={req}")).await?;
    assert!(page.body.contains(RESTART));
    f.start()?;
    assert_eq!(f.only_row()?.state, State::Applied);
    assert_eq!(f.tier_of(&phone.node)?, Some(PermissionTier::Maintainer));
    Ok(())
}

#[tokio::test]
async fn an_existing_pin_file_is_never_replaced() -> Test {
    let f = Fixture::new()?;
    let policy = f.policy();
    let req = f.enroll(&phone(7)?, "Pixel")?;
    let page = f
        .post("/approve", &[("req", &req), ("tier", "observer")])
        .await?;
    let reply = f
        .post("/access/decide", &Shown::on(&page)?.fields())
        .await?;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert!(policy == f.policy());
    // The lock was given back, so a gateway can start.
    drop(f.gateway()?);
    Ok(())
}

#[tokio::test]
async fn a_required_restart_is_shown_and_not_waited_for() -> Test {
    let f = Fixture::new()?;
    let _gateway = f.gateway()?;
    let req = f.enroll(&phone(7)?, "Pixel")?;
    let page = f
        .post("/approve", &[("req", &req), ("tier", "observer")])
        .await?;
    let reply = f
        .post("/access/decide", &Shown::on(&page)?.fields())
        .await?;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    let row = f.only_row()?;
    let target = format!("/access?id={}", row.id.as_str());
    let page = f.get(&target).await?;
    assert!(!page.body.contains(RESTART));
    finish(&f.remote, &row.id, Err(FailureCode::RestartRequired))?;
    for target in [target.as_str(), "/"] {
        let page = f.get(target).await?;
        assert!(page.body.contains(RESTART), "{target}");
        assert!(!page.body.contains("http-equiv=\"refresh\""), "{target}");
    }
    Ok(())
}

#[tokio::test]
async fn a_refusal_is_recorded_before_the_device_is_removed() -> Test {
    let f = Fixture::new()?;
    let _gateway = f.gateway()?;
    let phone = phone(7)?;
    let req = f.enroll(&phone, "Pixel")?;
    let page = f
        .post("/approve", &[("req", &req), ("tier", "observer")])
        .await?;
    let shown = Shown::on(&page)?;
    let refusal = [
        ("id", shown.id.as_str()),
        ("revision", shown.revision.as_str()),
    ];
    let reply = f.post("/access/refuse", &refusal).await?;
    assert_eq!(
        location(&reply),
        Some(format!("/access?id={}", shown.id).as_str())
    );
    assert_eq!(f.only_row()?.state, State::Refused);
    assert!(lock(&f.app.enroll).get(&req).is_none());

    // The device asks again and is refused from its own page.
    let req = f.enroll(&phone, "Pixel")?;
    let page = f.get(&format!("/enroll?req={req}")).await?;
    let state = Lang::En.text("admin_access.state_refused");
    assert!(
        page.body
            .contains(&Lang::En.fill("admin_access.earlier", &[("state", &state)]))
    );
    f.post("/approve", &[("req", &req), ("tier", "observer")])
        .await?;
    let reply = f.post("/reject", &[("req", &req)]).await?;
    assert_eq!(location(&reply), Some("/"));
    let rows = f.rows()?;
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.state == State::Refused));
    assert!(lock(&f.app.enroll).get(&req).is_none());
    Ok(())
}

#[tokio::test]
async fn a_refused_device_does_not_wait_again() -> Test {
    let f = Fixture::new()?;
    let phone = phone(7)?;
    let nonce: serde_json::Value = serde_json::from_str(&f.app.api_nonce(IP).body)?;
    assert_eq!(nonce["resume"], serde_json::json!(true));

    let req = f.enroll(&phone, "Pixel")?;
    let reply = f.submit_as(&phone, "Pixel", true, Some(&req))?;
    assert_eq!(reply.status, StatusCode::OK);
    let answer: serde_json::Value = serde_json::from_str(&reply.body)?;
    assert_eq!(answer["req"], serde_json::json!(req));
    let other = "f".repeat(32);
    let reply = f.submit_as(&phone, "Pixel", true, Some(&other))?;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(lock(&f.app.enroll).get(&req).is_some());

    f.post("/reject", &[("req", &req)]).await?;
    assert!(lock(&f.app.enroll).get(&req).is_none());
    let reply = f.submit_as(&phone, "Pixel", true, Some(&req))?;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(lock(&f.app.enroll).list().is_empty());

    // Without the field the device asks anew, as an older phone does.
    let next = f.enroll(&phone, "Pixel")?;
    assert_ne!(next, req);
    assert_eq!(lock(&f.app.enroll).list().len(), 1);
    Ok(())
}

#[tokio::test]
async fn a_damaged_list_is_an_error_and_never_empty() -> Test {
    let f = Fixture::new()?;
    let req = f.enroll(&phone(7)?, "Pixel")?;
    write(&f.remote.join(LIST), "damaged")?;
    let page = f.get("/").await?;
    assert!(
        page.body
            .contains(&Lang::En.text("admin_access.unreadable"))
    );
    assert!(
        !page
            .body
            .contains(&Lang::En.text("admin_access.no_requests"))
    );
    let files = f.files();
    for path in ["/approve", "/reject"] {
        let reply = f
            .post(path, &[("req", &req), ("tier", "observer")])
            .await?;
        assert!(!reply.status.is_success() && !reply.status.is_redirection());
        assert!(files == f.files(), "{path}");
    }
    Ok(())
}

#[tokio::test]
async fn an_ended_device_is_shown_as_ended_and_can_be_revoked() -> Test {
    let f = Fixture::new()?;
    let phone = phone(7)?;
    f.add(&phone, "tenant")?;
    let device = DeviceId::try_from_str(phone.node.as_str())?;
    f.registry().set_role_end(&device, Some(1))?;
    let button = format!("name=\"device\" value=\"{}\"", phone.node);
    let page = f.get("/").await?;
    assert!(page.body.contains("<td>ended</td>"));
    assert!(page.body.contains(&button));
    // It is known, so it is not added a second time.
    let req = f.enroll(&phone, "Pixel")?;
    let reply = f
        .post("/approve", &[("req", &req), ("tier", "observer")])
        .await?;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert!(
        reply
            .body
            .contains(&Lang::En.text("admin_access.already_known"))
    );
    assert!(f.rows()?.is_empty());
    // Its waiting entry can be removed, the device itself stays as it is.
    let page = f.get(&format!("/enroll?req={req}")).await?;
    assert!(
        page.body
            .contains(&Lang::En.text("admin_access.already_known"))
    );
    assert!(page.body.contains("action=\"/reject\""));
    assert!(!page.body.contains("action=\"/approve\""));
    let policy = f.policy();
    let reply = f.post("/reject", &[("req", &req)]).await?;
    assert_eq!(location(&reply), Some("/"));
    assert!(lock(&f.app.enroll).get(&req).is_none());
    assert!(policy == f.policy());

    f.post("/revoke", &[("device", &phone.node)]).await?;
    let page = f.get("/").await?;
    assert!(page.body.contains("<td>revoked</td>"));
    assert!(!page.body.contains("<td>ended</td>"));
    assert!(!page.body.contains(&button));

    fs::remove_file(f.registry().path())?;
    fs::create_dir(f.registry().path())?;
    let page = f.get("/").await?;
    assert!(page.body.contains("Geräte-Registry ist nicht lesbar"));
    Ok(())
}

#[tokio::test]
async fn a_role_request_keeps_the_approval_right_of_the_device() -> Test {
    let f = Fixture::new()?;
    let gateway = f.gateway()?;
    let pins = f.remote.join(PEERS_FILE);
    write(
        &pins,
        &format!("{}tablet|{}\n", fs::read_to_string(&pins)?, hex(&TABLET)),
    )?;
    let registry = f.registry().path().to_path_buf();
    write(
        &registry,
        &format!(
            "{}tablet|tablet|tenant|operator|active|Tablet|approve\n",
            fs::read_to_string(&registry)?
        ),
    )?;
    let fingerprint = *blake3::hash(&TABLET).as_bytes();
    let id = "ab".repeat(16);
    let created = jiff::Timestamp::now().as_second();
    let month = Term::Seconds(30 * 86_400);
    // As the running gateway stores the question of a device.
    let list = serde_json::json!({
        "version": 1,
        "revision": 0,
        "defaults": { "observer": month, "operator": month, "maintainer": month },
        "open": [{
            "row": {
                "id": id,
                "revision": 1,
                "kind": Kind::Role,
                "state": State::Open,
                "subject": {
                    "device": "tablet",
                    "node": "tablet",
                    "label": "Tablet",
                    "key_code": enroll::fingerprint(&TABLET),
                },
                "current_role": PermissionTier::Operator,
                "requested_role": PermissionTier::Maintainer,
                "current_end": End::UntilRevoked,
                "proposed": month,
                "needs_membership": false,
                "created_unix": created,
                "closes_unix": created + 86_400,
            },
            "key_fingerprint": fingerprint,
            "role_end": End::UntilRevoked,
            "approvals": true,
            "asked": true,
            "role_done": false,
        }],
        "decided": [],
        "permanent": [],
    });
    write(&f.remote.join(LIST), &list.to_string())?;

    let page = f.get(&format!("/access?id={id}")).await?;
    let shown = Shown::on(&page)?;
    // This right is not changed by a role request.
    let mut fields = vec![
        ("id", id.as_str()),
        ("revision", shown.revision.as_str()),
        ("role", "observer"),
        ("term", "until_revoked"),
        ("approve", "on"),
    ];
    let reply = f.post("/access/review", &fields).await?;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    fields.pop();
    let page = f.post("/access/review", &fields).await?;
    let shown = Shown::on(&page)?;
    assert!(f.only_row()?.decision.is_none());
    let reply = f.post("/access/decide", &shown.fields()).await?;
    assert_eq!(
        location(&reply),
        Some(format!("/access?id={id}").as_str())
    );
    let row = f.only_row()?;
    let recorded = approved(&row)?;
    assert_eq!(
        (recorded.role, recorded.term, recorded.approvals),
        (Some(PermissionTier::Observer), Term::UntilRevoked, true)
    );
    drop(gateway);
    f.start()?;
    assert_eq!(f.tier_of("tablet")?, Some(PermissionTier::Observer));
    assert!(fs::read_to_string(&registry)?.contains("|observer|active|Tablet|approve"));
    Ok(())
}

#[tokio::test]
async fn names_cannot_change_a_page() -> Test {
    assert_eq!(esc_name("a\u{202e}<\n\u{7}\u{2066}b\u{61c}"), "a&lt;b");
    let f = Fixture::new()?;
    let _gateway = f.gateway()?;
    let req = f.enroll(&phone(7)?, "<i>Pixel\u{202e}")?;
    let mut pages = vec![
        f.get("/").await?,
        f.get(&format!("/enroll?req={req}")).await?,
    ];
    pages.push(
        f.post("/approve", &[("req", &req), ("tier", "observer")])
            .await?,
    );
    pages.push(f.get("/").await?);
    for page in pages {
        assert!(page.body.contains("&lt;i&gt;Pixel"));
        assert!(!page.body.contains("<i>"));
        assert!(!page.body.contains('\u{202e}'));
    }
    Ok(())
}

#[test]
fn the_catalog_is_complete_in_four_languages() {
    let placeholders = |text: &str| -> BTreeSet<String> {
        text.split('{')
            .skip(1)
            .filter_map(|rest| rest.split_once('}'))
            .map(|(name, _)| name.to_owned())
            .collect()
    };
    let catalog = texts::catalog();
    for (key, entry) in catalog {
        let expected = placeholders(&entry.en);
        for text in [&entry.en, &entry.de, &entry.es, &entry.fr] {
            assert!(!text.trim().is_empty(), "{key}");
            assert_eq!(placeholders(text), expected, "{key}");
        }
    }
    let used: BTreeSet<&str> = include_str!("access.rs")
        .split('"')
        .filter(|text| text.starts_with("admin_access."))
        .collect();
    assert_eq!(
        used,
        catalog.keys().map(String::as_str).collect::<BTreeSet<_>>()
    );
    // An inserted value is not searched again.
    assert_eq!(
        Lang::En.fill("admin_access.ended_at", &[("time", "{time}")]),
        "Ended on {time}"
    );
}

#[test]
fn the_browser_chooses_a_supported_language() -> Test {
    let accepted = |value: &str| -> Test<Lang> {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_LANGUAGE, value.parse()?);
        Ok(Lang::accepted(&headers))
    };
    assert_eq!(accepted("ja, fr-CH;q=0.9, en;q=0.8")?, Lang::Fr);
    assert_eq!(accepted("ES")?, Lang::Es);
    assert_eq!(accepted("ja")?, Lang::De);
    assert_eq!(Lang::accepted(&HeaderMap::new()), Lang::De);
    Ok(())
}
