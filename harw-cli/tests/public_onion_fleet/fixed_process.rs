//! The external fixture controller owns the fresh gateway/launcher UIDs,
//! cgroup, root-controlled broker config and launcher. This test contributes
//! only the enrolled public caller pin and waits for the fixed local profile.

use std::io::Read as _;
use std::os::unix::fs::MetadataExt;

use harw_fsutil::{AtomicWriteOptions, OpenMode, open_nofollow, write_atomic};
use harw_terminal::operator_command::OperatorCommandService;
use harwness_sdk::fleet::FleetWorker;
use harwness_sdk::{
    OperatorCommandChannel, OperatorCommandEvent, OperatorCommandReceipt, OperatorCommandState,
    OperatorCommandStatus,
};
use serde::Serialize;

use super::*;

const PROFILE: &str = "fleet-printf";
const OUTPUT: &str = "harw-fleet-fixture";
const REQUEST: &str = "1234567890abcdef1234567890abcdef";
const CONTROL_BUDGET: Duration = Duration::from_secs(30);

pub(super) struct KernelFixture {
    control: PathBuf,
    outbox: PathBuf,
    nonce: String,
}

impl KernelFixture {
    fn from_env() -> TestResult<Self> {
        let configured = |name: &str| -> TestResult<PathBuf> {
            let path = PathBuf::from(std::env::var_os(name).ok_or("missing C1 fixture directory")?);
            if !path.is_absolute() {
                return Err("C1 fixture directories must be absolute".into());
            }
            Ok(path)
        };
        let control = configured("HARW_FIXTURE_C1_CONTROL_DIR")?;
        let outbox = configured("HARW_FIXTURE_C1_OUTBOX")?;
        let nonce = std::env::var("HARW_FIXTURE_C1_NONCE")?;
        let owner = rustix::process::geteuid().as_raw();
        if owner == 0
            || rustix::process::getuid().as_raw() != owner
            || nonce.len() != 32
            || !nonce
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(
                "C1 fixture requires a disposable non-root gateway UID and a random nonce".into(),
            );
        }
        let controller = std::fs::symlink_metadata(&control)?;
        let child = std::fs::symlink_metadata(&outbox)?;
        if !controller.is_dir()
            || controller.uid() != 0
            || controller.mode() & 0o022 != 0
            || !child.is_dir()
            || child.uid() != owner
            || child.mode() & 0o077 != 0
            || control == outbox
        {
            return Err(
                "The C1 fixture control and outbox ownership do not match the disposable setup"
                    .into(),
            );
        }
        Ok(Self {
            control,
            outbox,
            nonce,
        })
    }

    pub(super) async fn admit(
        &self,
        caller: &Member,
        worker: &Site,
    ) -> TestResult<Arc<OperatorCommandService>> {
        #[derive(Serialize)]
        struct Bootstrap<'a> {
            version: u8,
            nonce: &'a str,
            tenant: &'a str,
            device: &'a str,
            owner_node: &'a str,
            key_fingerprint: [u8; 32],
            worker_node: &'a str,
        }
        let bootstrap = Bootstrap {
            version: 1,
            nonce: &self.nonce,
            tenant: &caller.tenant,
            device: &caller.device,
            owner_node: &caller.node,
            key_fingerprint: caller.fingerprint,
            worker_node: &worker.binding.node,
        };
        let output = self.outbox.join("bootstrap.json");
        if output.try_exists()? {
            return Err("C1 fixture outbox already contains a request".into());
        }
        write_atomic(
            &output,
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
                            || metadata.mode() & 0o222 != 0
                            || metadata.nlink() != 1
                        {
                            return Err(
                                "C1 fixture readiness must be root-owned and immutable".into()
                            );
                        }
                        let mut signal = String::new();
                        file.take(64).read_to_string(&mut signal)?;
                        if signal.trim_end() != self.nonce {
                            return Err(
                                "C1 fixture controller replied with a different nonce".into()
                            );
                        }
                        return Ok::<(), Box<dyn std::error::Error + Send + Sync>>(());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        })
        .await??;
        let service = OperatorCommandService::from_file(&self.control.join("gateway.json"))?;
        assert_eq!(service.node().as_str(), worker.binding.node);
        Ok(service)
    }
}

pub(super) async fn run(
    hub: &FleetClient,
    worker: &FleetWorker,
) -> TestResult<(OperatorCommandReceipt, OperatorCommandStatus)> {
    let mut process = hub
        .prepare_process(worker, PROFILE, FleetOperationId::new(REQUEST)?)
        .await?;
    assert_eq!(process.profile().id, PROFILE);
    assert_eq!(process.profile().account, "fleet-executor");
    assert_eq!(process.profile().cwd, "fixture-cwd");
    assert_eq!(process.profile().argv, ["/usr/bin/printf", OUTPUT]);
    let original = process.receipt().clone();
    let mut final_status = hub.commit_process(&mut process).await?;
    let mut stdout = Vec::new();
    while process.is_streaming() {
        match hub.next_process_event(&mut process).await? {
            OperatorCommandEvent::Output(output) => {
                assert_eq!(output.channel, OperatorCommandChannel::Stdout);
                stdout.extend(output.bytes);
            }
            OperatorCommandEvent::Finished(status) => final_status = status,
            _ => return Err("unexpected frame from the fixed C1 service".into()),
        }
    }
    assert_eq!(stdout, OUTPUT.as_bytes());
    assert_eq!(final_status.profile, PROFILE);
    assert_eq!(final_status.state, OperatorCommandState::Exited);
    assert_eq!(final_status.exit_code, Some(0));
    assert_eq!(final_status.receipt.token(), original.token());
    assert!(matches!(
        hub.commit_process(&mut process).await,
        Err(FleetError::Expired)
    ));
    Ok((original, final_status))
}

#[ignore = "requires live Tor and the disposable non-root gateway, fixed launcher and delegated cgroup controller"]
#[tokio::test(flavor = "multi_thread")]
async fn fixed_c1_runs_on_original_worker_after_public_onion_handover() -> TestResult {
    let fixture = KernelFixture::from_env()?;
    let root = tempfile::tempdir()?;
    run_fixture(root.path(), move |root, sites| {
        run_scenario(
            root,
            sites,
            ScenarioOptions {
                fixed_process: Some(fixture),
            },
        )
    })
    .await
}
