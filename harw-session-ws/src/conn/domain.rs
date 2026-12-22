//! Client domain queue limits on the server. A permit covers dispatch,
//! queueing and delivery. Each queued RPC or reply must separately fit the
//! negotiated frame limit, bounding both counts and total serialized bytes.

use std::{
    io::{self, Write},
    time::Duration,
};

use super::Dispatched;

pub(super) const RPC_LIFETIME: Duration = Duration::from_secs(60);

/// Bound the echoed portion of immediate refusals, too. The native clients
/// issue short monotonically increasing ASCII request IDs.
pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|byte| byte.is_ascii_graphic())
}

struct Remaining(usize);

impl Write for Remaining {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(data.len())
            .ok_or_else(|| io::Error::other("domain response too large"))?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Measure the full serialized envelope, including escaping, without retaining
/// another copy. These visits have neither binary pulls nor attachment pumps.
pub(super) fn fits(dispatched: &Dispatched, limit: usize) -> bool {
    match dispatched {
        Dispatched::Response(response) | Dispatched::GuardedResponse { response, .. } => {
            serde_json::to_writer(Remaining(limit), response).is_ok()
        }
        Dispatched::Attached { .. } | Dispatched::Detached { .. } | Dispatched::FileChunk(_) => {
            false
        }
    }
}

pub(super) fn request_fits(request: &harw_protocol::RequestEnvelope, limit: usize) -> bool {
    serde_json::to_writer(Remaining(limit), request).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::ok_response;

    #[test]
    fn exact_serialized_envelope_charged_before_queueing() -> Result<(), serde_json::Error> {
        let reply = ok_response("c123".into(), serde_json::json!({"body":"a\n\t\"é\u{0}"}));
        let size = serde_json::to_vec(&reply)?.len();
        let reply = Dispatched::Response(reply);
        assert!(fits(&reply, size));
        assert!(!fits(&reply, size - 1));
        assert!(!fits(&reply, 0));
        Ok(())
    }

    #[test]
    fn an_oversized_or_control_bearing_id_is_never_reflected() {
        assert!(valid_id("c18446744073709551615"));
        assert!(valid_id(&"x".repeat(128)));
        for bad in ["", "c\n2", "invisible\u{200d}", &"a".repeat(129)] {
            assert!(!valid_id(bad));
        }
    }
}
