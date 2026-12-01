//! A real offline Cargo/rustc job across the public Fleet topology. The
//! controller provisions pinned real compiler inputs and a bounded private
//! mount and delegates a cgroup to this disposable non-root UID.

use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::process::Stdio;

use harw_fsutil::{AtomicWriteOptions, OpenMode, open_nofollow, write_atomic};
use harwness_sdk::fleet::{
    FleetCompileArtifact, FleetCompileOutcome, FleetCompileReceipt, FleetWorker, FleetWorkerProfile,
};
use serde::Serialize;

use super::*;

const REGISTRATION: &str = "fleet-compile-fixture";
const WORK: &str = "fleet-compile-fixture-work";
const CONTROL_BUDGET: Duration = Duration::from_secs(60);
const COMPILE_BUDGET: Duration = Duration::from_secs(240);
const ARTIFACT_MAX: u64 = 128 * 1024 * 1024;

pub(super) struct KernelFixture {
    control: PathBuf,
    outbox: PathBuf,
    stage: PathBuf,
    cli: PathBuf,
    nonce: String,
}

impl KernelFixture {
    fn from_env() -> TestResult<Self> {
        let absolute = |name| -> TestResult<PathBuf> {
            let path = PathBuf::from(std::env::var_os(name).ok_or("compile fixture path missing")?);
            if !path.is_absolute() || path.canonicalize()? != path {
                return Err("compile fixture requires canonical absolute paths".into());
            }
            Ok(path)
        };
        let control = absolute("HARW_FIXTURE_COMPILE_CONTROL_DIR")?;
        let outbox = absolute("HARW_FIXTURE_COMPILE_OUTBOX")?;
        let stage = absolute("HARW_FIXTURE_COMPILE_STAGE")?;
        let cli = absolute("HARW_FIXTURE_CLI_BIN")?;
        let nonce = std::env::var("HARW_FIXTURE_COMPILE_NONCE")?;
        let uid = rustix::process::getuid().as_raw();
        if uid == 0
            || rustix::process::geteuid().as_raw() != uid
            || nonce.len() != 32
            || !nonce
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err("compile acceptance requires a disposable non-root UID and nonce".into());
        }
        let control_meta = std::fs::symlink_metadata(&control)?;
        let cli_meta = std::fs::symlink_metadata(&cli)?;
        if !control_meta.is_dir()
            || control_meta.uid() != 0
            || control_meta.mode() & 0o022 != 0
            || !cli_meta.is_file()
            || cli_meta.uid() != 0
            || cli_meta.mode() & 0o022 != 0
            || stage == outbox
            || ![&stage, &outbox].iter().all(|path| {
                std::fs::symlink_metadata(path).is_ok_and(|meta| {
                    meta.is_dir() && meta.uid() == uid && meta.mode() & 0o7777 == 0o700
                })
            })
        {
            return Err(
                "compile fixture control, binary, and writable paths cross the ownership boundary"
                    .into(),
            );
        }
        Ok(Self {
            control,
            outbox,
            stage,
            cli,
            nonce,
        })
    }

    /// The bootstrap contains only fresh public Fleet identities. The
    /// controller independently selects every path, recipe and quota.
    pub(super) async fn provision(&self, caller: &Member, site: &Site) -> TestResult {
        #[derive(Serialize)]
        struct Bootstrap<'a> {
            version: u8,
            nonce: &'a str,
            fleet: &'a str,
            actor: &'a Member,
            worker: &'a PeerBinding,
        }
        let bootstrap = Bootstrap {
            version: 1,
            nonce: &self.nonce,
            fleet: FLEET,
            actor: caller,
            worker: &site.binding,
        };
        let file = self.outbox.join("bootstrap.json");
        if file.try_exists()? {
            return Err("compile fixture outbox already contains a request".into());
        }
        write_atomic(
            &file,
            &serde_json::to_vec(&bootstrap)?,
            AtomicWriteOptions::private(),
        )?;
        let ready = self.control.join("ready");
        tokio::time::timeout(CONTROL_BUDGET, async {
            loop {
                match open_nofollow(&ready, OpenMode::read_only()) {
                    Ok(file) => {
                        let metadata = file.metadata()?;
                        if !metadata.is_file()
                            || metadata.uid() != 0
                            || metadata.nlink() != 1
                            || metadata.mode() & 0o222 != 0
                            || metadata.len() > 64
                        {
                            return Err(
                                "compile readiness marker is not a protected regular file".into()
                            );
                        }
                        let mut signal = String::new();
                        file.take(64).read_to_string(&mut signal)?;
                        if signal.trim_end() != self.nonce {
                            return Err(
                                "compile controller returned a different fixture nonce".into()
                            );
                        }
                        return Ok::<(), Box<dyn std::error::Error + Send + Sync>>(());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        tokio::time::sleep(Duration::from_millis(50)).await
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        })
        .await??;
        Ok(())
    }

    pub(super) async fn approve(
        &self,
        caller: &Member,
        runtime: &Arc<FleetRuntime>,
    ) -> TestResult<String> {
        let config = self.control.join("registration.toml");
        let shown = harw_cli::review_local_fleet_compile(runtime, &config, None)?;
        assert_eq!(shown["state"], "review_required");
        assert_eq!(shown["registration"], REGISTRATION);
        assert_eq!(shown["actor"], serde_json::to_value(caller)?);
        assert_eq!(shown["approval"]["work"], WORK);
        let digest = shown["digest"]
            .as_str()
            .ok_or("compile approval digest missing")?
            .to_owned();
        let approved = harw_cli::review_local_fleet_compile(runtime, &config, Some(&digest))?;
        assert_eq!(approved["state"], "approved_once");
        assert_eq!(approved["digest"], digest.as_str());
        harw_cli::mount_local_fleet_compile(runtime, &config).await?;
        Ok(digest)
    }

    fn command(&self, root: &Path) -> tokio::process::Command {
        let home = root.join("client-home");
        let mut command = tokio::process::Command::new(&self.cli);
        command
            .env_clear()
            .env("HOME", &home)
            .env("HARW_STATE_DIR", root.join("client-state"))
            .env("HARW_PROFILE", "fixture")
            .env("LANG", "C.UTF-8")
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&home)
            .arg("--home")
            .arg(&home)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command
    }

    pub(super) async fn submit(
        &self,
        root: &Path,
        hub: &FleetClient,
        worker: &FleetWorker,
        hub_site: &Site,
        worker_site: &Site,
        approval: &str,
    ) -> TestResult<FleetCompileReceipt> {
        let digest = approval.parse::<harw_types::ContentDigest>()?;
        let prepared = hub.prepare_compile(worker, REGISTRATION, *digest.as_bytes())?;
        let token = prepared.receipt().token()?;
        let home = root.join("client-home");
        let mut command = self.command(root);
        command
            .args(["cloud", "fleet", "compile", "--hub-profile"])
            .arg(home.join(format!("{}.json", hub_site.binding.node)))
            .arg("--worker-profile")
            .arg(home.join(format!("{}.json", worker_site.binding.node)))
            .args([
                "--worker-control",
                &worker_site.binding.onion,
                "--registration",
                REGISTRATION,
                "--approval",
                approval,
            ]);
        let output = tokio::time::timeout(COMPILE_BUDGET, command.output()).await??;
        if !output.status.success() {
            return Err(format!(
                "compile CLI failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        let stderr = std::str::from_utf8(&output.stderr)?;
        let printed = stderr
            .lines()
            .find_map(|line| line.strip_prefix("Fleet receipt "))
            .ok_or("compile CLI did not expose its original receipt")?;
        assert_eq!(printed, token);
        let outcome: FleetCompileOutcome = serde_json::from_slice(&output.stdout)?;
        assert!(
            matches!(outcome, FleetCompileOutcome::Pending(attempt) if attempt.work == WORK && attempt.attempt == format!("{WORK}-e1"))
        );
        let receipt = FleetCompileReceipt::parse(printed)?;
        let output = self.output();
        let waiting = output.join(".fleet-compile-waiting");
        tokio::time::timeout(COMPILE_BUDGET, async {
            loop {
                if open_nofollow(&waiting, OpenMode::read_only()).is_ok_and(|file| {
                    file.metadata()
                        .is_ok_and(|meta| meta.is_file() && meta.len() == 1)
                }) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| "real Cargo build script never reached its isolated output fence")?;
        Ok(receipt)
    }

    fn output(&self) -> PathBuf {
        self.stage.join(format!("{WORK}-e1")).join("output/target")
    }

    pub(super) fn release(&self) -> TestResult {
        let path = self.output().join(".fleet-compile-release");
        let mut file = open_nofollow(&path, OpenMode::write_create_new(0o600))?;
        file.write_all(b"1")?;
        Ok(())
    }

    pub(super) async fn artifact(
        &self,
        context: &NodeContext,
        worker: &FleetWorkerProfile,
        receipt: &FleetCompileReceipt,
    ) -> TestResult<FleetCompileArtifact> {
        let artifact = tokio::time::timeout(COMPILE_BUDGET, async {
            let reader = context.fleet_receipts();
            loop {
                let lookup: std::pin::Pin<
                    Box<dyn Future<Output = Result<FleetCompileOutcome, FleetError>> + '_>,
                > = Box::pin(reader.compile(worker, receipt));
                let status = lookup.await?;
                match status {
                    FleetCompileOutcome::Artifact(artifact) => {
                        return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(artifact);
                    }
                    FleetCompileOutcome::Pending(_)
                    | FleetCompileOutcome::ArtifactUnverified {
                        problem:
                            harwness_sdk::fleet::FleetCompileArtifactProblem::ReceiptUnavailable,
                        ..
                    } => {}
                    other => {
                        return Err(format!(
                            "compile did not yield a verified artifact: {other:?}"
                        )
                        .into());
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await??;
        assert_eq!(artifact.original.work, WORK);
        assert_eq!(artifact.original.attempt, format!("{WORK}-e1"));
        assert_eq!(artifact.binary, "fleet_compile_fixture");
        assert!(artifact.bytes <= ARTIFACT_MAX);
        let artifacts = self.outbox.join("artifacts");
        let entries = std::fs::read_dir(artifacts)?.collect::<Result<Vec<_>, _>>()?;
        let objects: Vec<_> = entries
            .iter()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("artifact-"))
            .collect();
        assert_eq!(objects.len(), 1);
        let file = open_nofollow(&objects[0].path(), OpenMode::read_only())?;
        let mut bytes = Vec::new();
        file.take(ARTIFACT_MAX + 1).read_to_end(&mut bytes)?;
        assert_eq!(bytes.len() as u64, artifact.bytes);
        assert!(bytes.starts_with(b"\x7fELF"));
        assert_eq!(
            aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &bytes).as_ref(),
            artifact.sha256
        );
        assert!(
            bytes
                .windows(b"fleet-compile-real".len())
                .any(|slice| slice == b"fleet-compile-real")
        );
        Ok(artifact)
    }

    pub(super) async fn mount(&self, runtime: &Arc<FleetRuntime>) -> TestResult {
        harw_cli::mount_local_fleet_compile(runtime, &self.control.join("registration.toml"))
            .await?;
        Ok(())
    }

    pub(super) async fn reopen(
        &self,
        root: &Path,
        site: &Site,
        receipt: &FleetCompileReceipt,
        expected: FleetCompileArtifact,
    ) -> TestResult {
        let receipt_path = root.join("original-compile-receipt.json");
        write_atomic(
            &receipt_path,
            receipt.token()?.as_bytes(),
            AtomicWriteOptions::private(),
        )?;
        let output = tokio::time::timeout(
            COMPILE_BUDGET,
            self.command(root)
                .args(["cloud", "fleet", "compile-status", "--worker-profile"])
                .arg(
                    root.join("client-home")
                        .join(format!("{}.json", site.binding.node)),
                )
                .args(["--worker-control", &site.binding.onion, "--receipt"])
                .arg(receipt_path)
                .output(),
        )
        .await??;
        if !output.status.success() {
            return Err(format!(
                "compile CLI could not recover the artifact: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        assert_eq!(
            serde_json::from_slice::<FleetCompileOutcome>(&output.stdout)?,
            FleetCompileOutcome::Artifact(expected)
        );
        Ok(())
    }
}

#[ignore = "requires live Tor, delegated non-root cgroup, bounded tmpfs and immutable real compiler inputs"]
#[tokio::test(flavor = "multi_thread")]
async fn real_offline_compile_survives_public_fleet_handover() -> TestResult {
    let fixture = KernelFixture::from_env()?;
    let root = tempfile::tempdir()?;
    run_fixture(root.path(), move |root, sites| {
        run_scenario_with_compile(root, sites, ScenarioOptions::default(), Some(fixture))
    })
    .await
}
