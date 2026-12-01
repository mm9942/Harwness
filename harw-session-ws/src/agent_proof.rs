//! The bounded, private runtime proof immediately after a remote tools upgrade.

use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use harw_protocol::agent_tools::RUNTIME_PROOF_BYTES;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use zeroize::{Zeroize, Zeroizing};

const PROOF_TIMEOUT: Duration = Duration::from_secs(5);

/// Receive the first frame's independently issued runtime proof before hello.
/// Any other frame shape, disconnect or timeout fails closed.
pub async fn receive_runtime_proof<S>(
    socket: &mut WebSocketStream<S>,
) -> Option<Zeroizing<[u8; RUNTIME_PROOF_BYTES]>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Some(Ok(Message::Binary(bytes))) = tokio::time::timeout(PROOF_TIMEOUT, socket.next())
        .await
        .ok()?
    else {
        return None;
    };
    let proof = <[u8; RUNTIME_PROOF_BYTES]>::try_from(bytes.as_ref())
        .ok()
        .map(Zeroizing::new);
    // Wire I/O may retain buffers internally. Wipe the frame when the
    // WebSocket implementation handed off the last owner of its buffer.
    if let Ok(mut owned) = bytes.try_into_mut() {
        owned.as_mut().zeroize();
    }
    proof
}

/// Send the private binary proof on an already authenticated tool socket.
/// The owned credential bytes are zeroized when their last handle is dropped.
pub async fn send_runtime_proof<S>(
    socket: &mut WebSocketStream<S>,
    proof: &[u8; RUNTIME_PROOF_BYTES],
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let bytes = Bytes::from_owner(Zeroizing::new(*proof));
    tokio::time::timeout(PROOF_TIMEOUT, socket.send(Message::Binary(bytes)))
        .await
        .is_ok_and(|attempt| attempt.is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::protocol::Role;

    #[tokio::test]
    async fn only_one_exact_private_binary_proof_precedes_agent_hello()
    -> Result<(), Box<dyn std::error::Error>> {
        let (client, server) = tokio::io::duplex(16 * 1024);
        let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let proof = [4; RUNTIME_PROOF_BYTES];
        assert!(send_runtime_proof(&mut client, &proof).await);
        assert_eq!(
            receive_runtime_proof(&mut server).await.as_deref(),
            Some(&proof)
        );
        client.send(Message::Text("not a proof".into())).await?;
        assert!(receive_runtime_proof(&mut server).await.is_none());
        client
            .send(Message::Binary(Bytes::from_static(
                &[0; RUNTIME_PROOF_BYTES + 1],
            )))
            .await?;
        assert!(receive_runtime_proof(&mut server).await.is_none());
        Ok(())
    }
}
