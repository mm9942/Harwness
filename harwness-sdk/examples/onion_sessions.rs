//! List sessions on two explicitly trusted v1 Onion profiles.
//!
//! Enable the Onion feature when running the example.
//!
//! ```text
//! cargo run -p harwness-sdk --features onion --example onion_sessions -- \
//!   <state-dir> <cache-dir> <enrolled-node-id> <raw-public-key-file> \
//!   <custodian-helper> <trusted-profile.json> <trusted-profile.json>
//! ```
//!
//! The helper receives the enrolled key ID as its only argument. It signs
//! the bytes read from stdin under `harw.node-identity/<key-id>` and writes
//! the raw ML-DSA-65 signature to stdout. The private key stays with the
//! helper's custodian. Review the peer pins before supplying the profiles.

use std::path::PathBuf;
use std::process::Stdio;

use harwness_sdk::{
    BoxFuture, ConnectionProfile, NodeContext, NodeCredentials, NodeSigner, RemoteHarwness,
    SigningError,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

struct CustodianHelper(PathBuf);

impl NodeSigner for CustodianHelper {
    fn sign<'a>(
        &'a self,
        key_id: &'a str,
        message: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>, SigningError>> {
        Box::pin(async move {
            let mut child = Command::new(&self.0)
                .arg(key_id)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|_| SigningError)?;
            child
                .stdin
                .take()
                .ok_or(SigningError)?
                .write_all(message)
                .await
                .map_err(|_| SigningError)?;
            let mut signature = Vec::new();
            child
                .stdout
                .take()
                .ok_or(SigningError)?
                .take(3310)
                .read_to_end(&mut signature)
                .await
                .map_err(|_| SigningError)?;
            if signature.len() != 3309 || !child.wait().await.map_err(|_| SigningError)?.success() {
                return Err(SigningError);
            }
            Ok(signature)
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let mut next = || {
        args.next()
            .ok_or("see example usage for required arguments")
    };
    let state_dir = next()?;
    let cache_dir = next()?;
    let node_id = next()?
        .into_string()
        .map_err(|_| "invalid enrolled node ID")?;
    let public_key_path = next()?;
    let public_key = tokio::task::spawn_blocking(move || std::fs::read(public_key_path)).await??;
    let helper = CustodianHelper(next()?.into());
    let mut profiles = Vec::new();
    for path in args {
        let json = tokio::task::spawn_blocking(move || std::fs::read_to_string(path)).await??;
        profiles.push(ConnectionProfile::from_json(&json)?);
    }
    let [first, second] = profiles.as_slice() else {
        return Err("supply exactly two reviewed profiles".into());
    };
    let context = NodeContext::new(
        NodeCredentials::new(&node_id, public_key, helper)?,
        &profiles,
    )?
    .with_onion_storage(state_dir, cache_dir);
    let connect = |profile| RemoteHarwness::builder().onion(&context, profile).connect();
    let (a, b) = tokio::try_join!(connect(first), connect(second))?;
    for host in [a, b] {
        let node = host
            .source()
            .node_id()
            .ok_or("missing authenticated node")?;
        for entry in host.sessions().await? {
            let session = entry.session_ref();
            println!(
                "{node} {} {}",
                session.id(),
                entry.title.as_deref().unwrap_or("")
            );
        }
    }
    Ok(())
}
