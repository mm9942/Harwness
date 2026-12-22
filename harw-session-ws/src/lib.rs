//! `harw-session-ws`: WebSocket transport of the session control plane
//! (W00 §2.2, §3, §4).
//!
//! Transport only. This crate never decides who a caller is or what they may
//! do: a listener authenticates the peer (kernel credentials on a Unix
//! socket, the node transport's mutual handshake remotely), asks the host
//! for a [`harw_protocol::SessionPort`] bound to that identity — plus, for
//! R18, the [`harw_protocol::ToolPort`] and [`harw_protocol::GatewayPort`]
//! when the host offers them to this connection ([`dispatch::Ports`]) — and
//! hands the upgraded socket plus the ports to [`conn::serve_connection`]
//! (session methods only) or [`conn::serve_connection_with`].
//!
//! - [`upgrade`]: HTTP/1 upgrade validation and responses (exact subprotocol
//!   `harw.session.v1`, `Origin` refused in v1).
//! - [`codec`]: one UTF-8 JSON control message per text frame.
//! - [`file_chunk`]: bounded binary responses to negotiated Cloud Files pulls.
//! - [`limits`]: message sizes, hello timeout, in-flight and queue bounds.
//! - [`dispatch`]: closed method tables → typed `SessionPort`, `ToolPort`
//!   and `GatewayPort` calls.
//! - [`conn`]: the connection driver: hello gate, request correlation and a
//!   fair multiplexer that keeps responses and control frames ahead of
//!   delta floods.

#![forbid(unsafe_code)]

#[cfg(feature = "private-payload-logs")]
const _: () = assert!(matches!(
    log::STATIC_MAX_LEVEL,
    log::LevelFilter::Off
        | log::LevelFilter::Error
        | log::LevelFilter::Warn
        | log::LevelFilter::Info
));

pub mod agent_proof;
pub mod codec;
pub mod conn;
pub mod dispatch;
pub mod file_chunk;
pub mod limits;
pub mod response_guard;
pub mod upgrade;

pub use conn::{ConnectionEnd, serve_connection, serve_connection_until, serve_connection_with};
pub use dispatch::Ports;
pub use limits::WsLimits;
// Skeleton (W00 D10): client crates wrap an upgraded stream without taking a
// direct tungstenite dependency; this crate stays the only owner.
pub use tokio_tungstenite::WebSocketStream;
pub use tokio_tungstenite::tungstenite::Message;
pub use tokio_tungstenite::tungstenite::protocol::Role;
