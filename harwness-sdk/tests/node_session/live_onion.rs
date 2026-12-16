//! Run with the Tor executable on PATH and access to the Tor network.

use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use super::{TestResult, consumer, fixture};

#[path = "assistant_recovery.rs"]
mod assistant_recovery;

/// A disposable publisher routes each service to its own node fixture.
struct Publisher {
    child: Child,
    root: tempfile::TempDir,
}

impl Publisher {
    fn launch<const N: usize>(addresses: [SocketAddr; N]) -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        // Tor requires a regular configuration file, even for an empty
        // configuration. Keep it with the disposable publisher state.
        let torrc = root.path().join("torrc");
        std::fs::write(&torrc, b"")?;
        let mut tor = Command::new("tor");
        tor.arg("-f").arg(torrc).args([
            "--SocksPort",
            "0",
            "--RunAsDaemon",
            "0",
            "--DataDirectory",
        ])
        .arg(root.path().join("tor-data"));
        for (index, address) in addresses.into_iter().enumerate() {
            tor.arg("--HiddenServiceDir")
                .arg(root.path().join(format!("service-{index}")))
                .args(["--HiddenServiceVersion", "3", "--HiddenServicePort"])
                .arg(format!("443 {address}"));
        }
        let child = tor
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?;
        Ok(Self { child, root })
    }

    async fn address(&mut self, index: usize) -> TestResult<String> {
        let path = self.root.path().join(format!("service-{index}/hostname"));
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match std::fs::read_to_string(&path) {
                    Ok(host) => return Ok(format!("{}:443", host.trim())),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if self.child.try_wait()?.is_some() {
                            return Err("Tor publisher exited".into());
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        })
        .await?
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[ignore = "requires a Tor publisher on PATH and the live Tor network"]
#[tokio::test(flavor = "multi_thread")]
async fn one_sdk_context_connects_to_two_live_onion_sources() -> TestResult {
    use fixture::{CreateFault::Refused, Fixture};

    let a = Fixture::start("onion-a", 2, Refused).await?;
    let b = Fixture::start("onion-b", 3, Refused).await?;
    let mut publisher = Publisher::launch([a.addr(), b.addr()])?;
    let profiles = [
        a.onion_profile(&publisher.address(0).await?)?,
        b.onion_profile(&publisher.address(1).await?)?,
    ];
    let storage = tempfile::tempdir()?;
    let context = fixture::context(1, 1, &profiles)?
        .with_onion_storage(storage.path().join("state"), storage.path().join("cache"));

    // After descriptor files are written, allow the publisher's first
    // introduction circuits and descriptor uploads to reach the network.
    tokio::time::sleep(Duration::from_secs(60)).await;
    let (a, b) = tokio::try_join!(
        consumer::onion(&context, &profiles[0]),
        consumer::onion(&context, &profiles[1]),
    )?;
    drop(context);
    assert_eq!(a.source().node_id(), Some("onion-a"));
    assert_eq!(b.source().node_id(), Some("onion-b"));
    let first = a.sessions().await?[0].session_ref();
    let second = b.sessions().await?[0].session_ref();
    assert_eq!(first.id(), second.id());
    assert_ne!(first, second);
    assert_eq!(a.attach_ref(&first).await?.session_ref(), first);
    assert_eq!(b.attach_ref(&second).await?.session_ref(), second);
    Ok(())
}
