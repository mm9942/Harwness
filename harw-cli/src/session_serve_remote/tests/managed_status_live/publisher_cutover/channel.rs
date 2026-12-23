//! Control pipe for a single supervised fixture. There are no filesystem,
//! transport destination, credential or application operations on this pipe.
use super::*;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::process::Stdio;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    process::{Child, Command},
    time::timeout,
};

pub(super) const SOCKET: &str = "supervised-hub.sock";
pub(super) const PARENT: &str = "HARW_TEST_MANAGED_HUB_SUPERVISOR_PID";
const CHILD: &str =
    "session_serve_remote::tests::managed_status_live::publisher_cutover::companion::hub_child";
const MAX_CONTROL: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Selection {
    Commission,
    Existing,
    ExpectRollback,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Launch {
    pub(super) selection: Selection,
    pub(super) scope: RouteScope,
    pub(super) observer: HubObserverScope,
    pub(super) owner: NodeIdentity,
    pub(super) phone: NodeIdentity,
    pub(super) process: NodeIdentity,
    pub(super) client_key: Vec<u8>,
    pub(super) observer_key: Vec<u8>,
    pub(super) genesis: String,
    pub(super) session: SessionId,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Request {
    Stats,
    WaitPrepared(u64),
    WithdrawOnProof,
    Stop,
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub(super) struct Stats {
    pub(super) checks: usize,
    pub(super) denied: usize,
    pub(super) current: usize,
    pub(super) forbidden: usize,
    pub(super) opened: usize,
    pub(super) attempts: usize,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Reply {
    Selected(Digest),
    Fenced,
    Prepared(bool),
    Stats(Stats),
    Armed,
    Stopped,
}

pub(super) fn same_user_process(socket: &UnixStream, expected: u32) -> TestResult {
    let peer = socket.peer_cred()?;
    if peer.uid() != rustix::process::geteuid().as_raw()
        || peer.pid() != Some(i32::try_from(expected)?)
    {
        return Err("unrelated Hub supervisor peer".into());
    }
    Ok(())
}

pub(super) async fn write(socket: &mut UnixStream, message: &impl Serialize) -> TestResult {
    let encoded = serde_json::to_vec(message)?;
    if encoded.len() > MAX_CONTROL {
        return Err("oversized Hub fixture message".into());
    }
    socket.write_u32(u32::try_from(encoded.len())?).await?;
    socket.write_all(&encoded).await?;
    Ok(())
}

pub(super) async fn read<T: DeserializeOwned>(socket: &mut UnixStream) -> TestResult<T> {
    let size = usize::try_from(socket.read_u32().await?)?;
    if !(1..=MAX_CONTROL).contains(&size) {
        return Err("invalid Hub fixture message length".into());
    }
    let mut bytes = vec![0; size];
    socket.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) struct Hub {
    process: Child,
    socket: UnixStream,
    id: u32,
}

impl Hub {
    pub(super) async fn launch(root: &Path, launch: Launch, expected: Digest) -> TestResult<Self> {
        let path = root.join(SOCKET);
        let listener = UnixListener::bind(&path)?;
        let mut process = Command::new(std::env::current_exe()?)
            .args(["--exact", CHILD, "--ignored", "--nocapture"])
            .env_clear()
            .current_dir(root)
            .env(PARENT, std::process::id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let id = process.id().ok_or("Hub child did not start")?;
        let ready = timeout(BUILD, async {
            let (mut socket, _) = tokio::select! {
                accepted = listener.accept() => accepted?,
                _ = process.wait() => return Err("Hub process ended before joining the supervisor".into()),
            };
            same_user_process(&socket, id)?;
            std::fs::remove_file(&path)?;
            write(&mut socket, &launch).await?;
            match (launch.selection, read(&mut socket).await?) {
                (Selection::ExpectRollback, Reply::Fenced) => {}
                (Selection::Commission | Selection::Existing, Reply::Selected(found)) if found == expected => {}
                _ => return Err("Hub process returned an unexpected floor".into()),
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(socket)
        }).await;
        let socket = match ready {
            Ok(Ok(socket)) => socket,
            failed => {
                let _ = process.kill().await;
                return Err(match failed {
                    Ok(Err(error)) => error,
                    _ => "Hub selection exceeded the fixture deadline".into(),
                });
            }
        };
        Ok(Self {
            process,
            socket,
            id,
        })
    }

    pub(super) fn pid(&self) -> u32 {
        self.id
    }

    async fn exchange(&mut self, request: Request) -> TestResult<Reply> {
        timeout(BUILD, async {
            write(&mut self.socket, &request).await?;
            read(&mut self.socket).await
        })
        .await?
    }

    pub(super) async fn wait_prepared(
        &mut self,
        until: std::time::Instant,
    ) -> Result<(), HubIngressError> {
        let millis = until
            .saturating_duration_since(std::time::Instant::now())
            .as_millis();
        let budget = u64::try_from(millis).map_err(|_| HubIngressError::Expired)?;
        match self.exchange(Request::WaitPrepared(budget)).await {
            Ok(Reply::Prepared(true)) => Ok(()),
            Ok(Reply::Prepared(false)) => Err(HubIngressError::Unavailable),
            _ => Err(HubIngressError::Forbidden),
        }
    }

    pub(super) async fn stats(&mut self) -> TestResult<Stats> {
        match self.exchange(Request::Stats).await? {
            Reply::Stats(stats) => Ok(stats),
            _ => Err("expected Hub fixture counters".into()),
        }
    }

    pub(super) async fn withdraw_on_proof(&mut self) -> TestResult {
        match self.exchange(Request::WithdrawOnProof).await? {
            Reply::Armed => Ok(()),
            _ => Err("Hub could not arm grant withdrawal".into()),
        }
    }

    pub(super) async fn stop(mut self) -> TestResult {
        match self.exchange(Request::Stop).await? {
            Reply::Stopped => self.join().await,
            _ => Err("Hub shutdown was not acknowledged".into()),
        }
    }

    pub(super) async fn join(mut self) -> TestResult {
        match timeout(RPC, self.process.wait()).await {
            Ok(status) => {
                if status?.success() {
                    Ok(())
                } else {
                    Err("supervised Hub child failed".into())
                }
            }
            Err(_) => {
                self.process.kill().await?;
                Err("supervised Hub did not exit".into())
            }
        }
    }
}

#[tokio::test]
async fn control_requires_the_selected_process_and_rejects_oversized_input() -> TestResult {
    let (mut reader, mut writer) = UnixStream::pair()?;
    let id = std::process::id();
    same_user_process(&reader, id)?;
    assert!(same_user_process(&reader, id + 1).is_err());
    write(&mut writer, &Request::Stats).await?;
    assert!(matches!(
        read::<Request>(&mut reader).await?,
        Request::Stats
    ));
    writer.write_u32(u32::try_from(MAX_CONTROL + 1)?).await?;
    assert!(read::<Request>(&mut reader).await.is_err());
    Ok(())
}
