use std::ffi::OsStr;
use std::os::unix::fs::DirBuilderExt;
use std::process::Stdio;

use harw_auth_hub::{
    HubConfig, HubListener, HubService, Kek, KeyStore, SealedProvider, SealedStoreError,
};
use harw_fsutil::{AtomicWriteOptions, write_atomic};
use harw_infra_client::{AuthHubClient, ClientOptions, KeyProfile, KeyRef};
use harw_node_transport::{AuthHubNodeSigner, AuthHubSign};
use harw_session_remote::{AliasStore, HostAlias};
use harwness_sdk::fleet::FleetTurnReceipt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use super::*;

const OWNER_NODE: &str = "fleet-owner";
const NODE_NAMESPACE: &str = "harw.node-identity";
const PROCESS_BUDGET: Duration = Duration::from_secs(300);
const MAX_PTY_BYTES: usize = 512 * 1024;
const PROFILE: &str = "fixture";

#[derive(Clone)]
struct Custody {
    client: AuthHubClient,
    key: KeyRef,
}

impl harwness_sdk::NodeSigner for Custody {
    fn sign<'a>(
        &'a self,
        key: &'a str,
        message: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>, SigningError>> {
        Box::pin(async move {
            if key != self.key.id() {
                return Err(SigningError);
            }
            self.client
                .sign(&self.key, message)
                .await
                .map_err(|_| SigningError)
        })
    }
}

impl AuthHubSign for Custody {
    fn sign_with_key<'a>(
        &'a self,
        namespace: &'a str,
        key: &'a str,
        message: Vec<u8>,
    ) -> SignFuture<'a> {
        Box::pin(async move {
            if namespace != self.key.namespace() || key != self.key.id() {
                return Err(SignerError::new("not the fixture owner identity"));
            }
            self.client
                .sign(&self.key, &message)
                .await
                .map_err(|_| SignerError::new("temporary AuthHub signing failed"))
        })
    }
}

pub(super) struct PackagedClient {
    pub(super) local: LocalNode,
    custody: Custody,
    home: PathBuf,
    state: PathBuf,
    remote: PathBuf,
    profile: PathBuf,
}

impl PackagedClient {
    pub(super) async fn provision(root: &Path, sites: &RunningSites) -> TestResult<Self> {
        let home = root.join("client-home");
        let profile = harw_home::profile_dir(&home, PROFILE)?;
        let remote = profile.join("session-host/remote");
        let state = root.join("client-state");
        for dir in [&remote, &state] {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(dir)?;
        }

        let uid = rustix::process::geteuid().as_raw();
        let key = KeyRef::latest(NODE_NAMESPACE, OWNER_NODE)?;
        let sealed = root.join("fixture-keys");
        let kek = Kek::generate()?;
        let admin_socket = root.join("admin.sock");
        let policy = |operations: &str| {
            HubConfig::from_toml_str(&format!(
                r#"
[[peers]]
uid = {uid}
principal = "fixture-process"
grants = [{{namespace = "{NODE_NAMESPACE}", ops = [{operations}]}}]
"#
            ))
        };
        let admin = HubService::build(
            &policy(r#""admin""#)?,
            None,
            KeyStore::Sealed(SealedProvider::open_or_create(&sealed, &kek)?),
        )?;
        start_auth_hub(sites, "provisioning AuthHub", &admin_socket, admin).await?;
        AuthHubClient::new_uid_pinned(&admin_socket, uid, None, ClientOptions::default())?
            .generate_key(&key, KeyProfile::MlDsa65)
            .await?;
        sites.stop("provisioning AuthHub").await?;

        let socket = root.join("sign.sock");
        let keys = tokio::time::timeout(SHUTDOWN_BUDGET, async {
            loop {
                match SealedProvider::open(&sealed, &kek) {
                    // Closing the listener also closes the crypto worker's queue.
                    Err(SealedStoreError::Locked(_)) => {
                        tokio::time::sleep(Duration::from_millis(10)).await
                    }
                    opened => break opened,
                }
            }
        })
        .await??;
        let read_and_sign = HubService::build(
            &policy(r#""read-public", "sign""#)?,
            None,
            KeyStore::Sealed(keys),
        )?;
        start_auth_hub(sites, "owner AuthHub", &socket, read_and_sign).await?;
        let client = AuthHubClient::new_uid_pinned(&socket, uid, None, ClientOptions::default())?;
        let public_key = client.public_key(&key).await?.into_vec();
        let foreign = KeyRef::latest(NODE_NAMESPACE, "unprovisioned-owner")?;
        assert!(client.public_key(&foreign).await.is_err());
        assert!(
            client
                .generate_key(&foreign, KeyProfile::MlDsa65)
                .await
                .is_err()
        );
        assert!(client.sign(&key, b"arbitrary fixture bytes").await.is_err());
        let custody = Custody { client, key };
        let node_id = harw_types::NodeId::try_from_str(OWNER_NODE)?;
        let signer = AuthHubNodeSigner::new(Arc::new(custody.clone()), &node_id)?
            .with_self_check(public_key.clone())?;
        let identity = NodeIdentity {
            node_id,
            public_key,
            key_ref: signer.key().to_string(),
        };
        private_file(&home.join("active_profile"), PROFILE.as_bytes())?;
        private_file(
            &home.join("config.toml"),
            format!(
                "[session_listener]\nnode_id = \"{OWNER_NODE}\"\n[infrastructure]\nauth_socket = {}\n",
                toml_quote(&socket)?,
            )
            .as_bytes(),
        )?;
        Ok(Self {
            local: LocalNode::new(identity, Arc::new(signer)),
            custody,
            home,
            state,
            remote,
            profile,
        })
    }

    pub(super) fn fingerprint(&self) -> TestResult<[u8; 32]> {
        node_key_fingerprint(&self.local.identity.public_key).ok_or("invalid custody pin".into())
    }

    pub(super) fn credentials(&self) -> TestResult<NodeCredentials> {
        Ok(NodeCredentials::new(
            OWNER_NODE,
            self.local.identity.public_key.clone(),
            self.custody.clone(),
        )?)
    }

    pub(super) fn enroll(&self, profiles: &[ConnectionProfile]) -> TestResult {
        let aliases = AliasStore::new(&self.state);
        let mut pins = Vec::new();
        for profile in profiles {
            let onion = profile
                .onion_address()
                .ok_or("missing fixture Onion route")?;
            let node = profile.node_id();
            aliases.put(&HostAlias {
                alias: node.into(),
                endpoint: format!("node:{onion}"),
                expected_node: Some(node.into()),
            })?;
            let key = profile
                .public_key()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            pins.push(format!("{node}|{key}"));
            private_file(
                &self.home.join(format!("{node}.json")),
                profile.to_json()?.as_bytes(),
            )?;
        }
        private_file(
            &self.remote.join("node-peers.conf"),
            pins.join("\n").as_bytes(),
        )?;
        Ok(())
    }

    pub(super) async fn cli_turn(
        &self,
        hub: &ConnectionProfile,
        worker: &ConnectionProfile,
        control: &str,
        session: &harwness_sdk::SessionId,
        head: u64,
    ) -> TestResult {
        let input = self.home.join("work.txt");
        let receipt_path = self.home.join("cli-turn-receipt.json");
        private_file(&input, b"public packaged CLI workload")?;
        let hub = self.home.join(format!("{}.json", hub.node_id()));
        let worker = self.home.join(format!("{}.json", worker.node_id()));
        let mut command = self.harw()?;
        command
            .args(["cloud", "fleet", "hosted-turn", "--hub-profile"])
            .arg(hub)
            .arg("--worker-profile")
            .arg(&worker)
            .args([
                "--worker-control",
                control,
                "--session",
                session.as_str(),
                "--id",
                "public-cli-admitted-work",
                "--generation",
                "0",
                "--head",
            ])
            .arg(head.to_string())
            .arg("--input")
            .arg(input);
        let output = tokio::time::timeout(PROCESS_BUDGET, command.output()).await??;
        if !output.status.success() {
            return Err(format!(
                "packaged hosted-turn failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        let accepted: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(accepted["recorded"]["result"], "accepted");
        let stderr = std::str::from_utf8(&output.stderr)?;
        let receipt = stderr
            .lines()
            .find_map(|line| line.strip_prefix("Fleet receipt "))
            .ok_or("CLI did not expose the original receipt")?;
        FleetTurnReceipt::parse(receipt)?;
        private_file(&receipt_path, receipt.as_bytes())?;
        let output = tokio::time::timeout(
            PROCESS_BUDGET,
            self.harw()?
                .args(["cloud", "fleet", "hosted-turn-status", "--worker-profile"])
                .arg(worker)
                .arg("--receipt")
                .arg(receipt_path)
                .output(),
        )
        .await??;
        if !output.status.success() {
            return Err(format!(
                "packaged original Worker receipt lookup failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output.stdout)?,
            accepted
        );
        Ok(())
    }

    pub(super) fn fleet_config(
        &self,
        hub: &Site,
        candidate: &Site,
        prep: &str,
        workers: [&Site; 2],
    ) -> TestResult {
        let local = self.home.join("prepared-role.toml");
        private_file(
            &local,
            format!(
                r#"version = 1
profile = "{PROFILE}"
fleet = "{FLEET}"
journal = {}
[local]
role = "hub_candidate"
node = "{}"
key_blake3 = "{}"
onion = "{}"
"#,
                toml_quote(&candidate.journal)?,
                candidate.binding.node,
                blake3::Hash::from_bytes(candidate.binding.fingerprint).to_hex(),
                candidate.binding.onion,
            )
            .as_bytes(),
        )?;
        let mut selection = format!(
            r#"version = 1
fleet = "{FLEET}"
hub_alias = "{}"
[local]
alias = "{}"
config = {}
preparation_id = "{prep}"
"#,
            hub.binding.node,
            candidate.binding.node,
            toml_quote(&local)?
        );
        for worker in workers {
            selection.push_str(&format!(
                r#"
[[workers]]
alias = "{}"
control_onion = "{}"
"#,
                worker.binding.node, worker.binding.onion
            ));
        }
        private_file(
            &self.profile.join("fleet-client.toml"),
            selection.as_bytes(),
        )?;
        Ok(())
    }

    fn command(&self, executable: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(executable);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("HARW_STATE_DIR", &self.state)
            .env("HARW_PROFILE", PROFILE)
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .current_dir(&self.home)
            .kill_on_drop(true);
        command
    }

    fn harw(&self) -> TestResult<Command> {
        let mut command = self.command(cli_binary()?);
        command.arg("--home").arg(&self.home);
        Ok(command)
    }

    pub(super) fn tui(&self, session: &harwness_sdk::SessionId, alias: &str) -> TestResult<Tui> {
        let mut child = self.command("/usr/bin/script")
            .env("TERM", "xterm-256color")
            .env("SHELL", "/bin/sh")
            .env("HARW_FIXTURE_BIN", cli_binary()?)
            .env("HARW_FIXTURE_HOME", &self.home)
            .env("HARW_FIXTURE_WORKER", alias)
            .env("HARW_FIXTURE_SESSION", session.as_str())
            .args([
                "--quiet", "--return", "--flush", "--command",
                r#"stty rows 50 cols 120 && exec "$HARW_FIXTURE_BIN" --home "$HARW_FIXTURE_HOME" attach --host "$HARW_FIXTURE_WORKER" "$HARW_FIXTURE_SESSION""#,
                "/dev/null",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input = child.stdin.take().ok_or("PTY input unavailable")?;
        let output = child.stdout.take().ok_or("PTY output unavailable")?;
        Ok(Tui {
            child,
            input,
            output,
            screen: Vec::new(),
        })
    }
}

// Delegated-UID and masked-root controllers stage and SHA-verify the exact
// packaged executable outside /root, which those fixtures cannot traverse.
fn cli_binary() -> TestResult<PathBuf> {
    let path = std::env::var_os("HARW_FIXTURE_CLI_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_harw")));
    if !path.is_absolute() || !std::fs::symlink_metadata(&path)?.is_file() {
        return Err("The packaged fixture CLI must be an absolute regular file".into());
    }
    Ok(path)
}

async fn start_auth_hub(
    sites: &RunningSites,
    label: &str,
    socket: &Path,
    hub: HubService,
) -> TestResult {
    let listener = HubListener::bind(socket)?;
    sites
        .add(label, || {
            let (stop, retire) = oneshot::channel();
            let task = tokio::spawn(async move {
                harw_auth_hub::serve(listener, hub, async {
                    let _ = retire.await;
                })
                .await
                .map_err(Into::into)
            });
            RunningSite {
                stop: Some(stop),
                task: Some(task),
            }
        })
        .await;
    Ok(())
}

fn toml_quote(path: &Path) -> TestResult<String> {
    Ok(serde_json::to_string(
        path.to_str().ok_or("fixture path must be UTF-8")?,
    )?)
}

fn private_file(path: &Path, bytes: &[u8]) -> TestResult {
    Ok(write_atomic(path, bytes, AtomicWriteOptions::private())?)
}

pub(super) struct Tui {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    screen: Vec<u8>,
}

impl Tui {
    pub(super) async fn send(&mut self, keys: &[u8]) -> TestResult {
        self.screen.clear();
        self.input.write_all(keys).await?;
        self.input.flush().await?;
        Ok(())
    }

    pub(super) async fn see(&mut self, text: &str) -> TestResult {
        assert!(!text.is_empty());
        tokio::time::timeout(PROCESS_BUDGET, async {
            let mut chunk = [0; 4096];
            while !self
                .screen
                .windows(text.len())
                .any(|data| data == text.as_bytes())
            {
                let bytes = self.output.read(&mut chunk).await?;
                if bytes == 0 {
                    return Err(format!("packaged TUI exited before displaying {text:?}").into());
                }
                self.screen.extend_from_slice(&chunk[..bytes]);
                if self.screen.len() > MAX_PTY_BYTES {
                    return Err(format!(
                        "packaged TUI output exceeded its bound while waiting for {text:?}"
                    )
                    .into());
                }
            }
            Ok(())
        })
        .await?
    }

    pub(super) async fn detach(mut self) -> TestResult {
        // The first Escape closes Fleet. /detach then leaves the current Worker
        // session alive and gives the subprocess time to close owned Arti.
        self.send(b"\x1b").await?;
        tokio::time::sleep(Duration::from_millis(250)).await;
        self.send(b"/detach\r").await?;
        // Drain output while waiting so the last render cannot block exit.
        let (status, _) = tokio::time::timeout(SHUTDOWN_BUDGET, async {
            let mut sink = tokio::io::sink();
            tokio::try_join!(
                self.child.wait(),
                tokio::io::copy(&mut self.output, &mut sink)
            )
        })
        .await??;
        if !status.success() {
            return Err(format!("packaged TUI detach exited with {status}").into());
        }
        Ok(())
    }
}
