//! The sealed end of one connection.
//!
//! Every frame is answered by exactly one frame. Whatever is not authentic, was
//! sent before or does not belong here gets the same refusal without a reason.
//! Rights are not decided here: an opened request goes to its [`HostSession`].
use crate::{
    browse::Publisher,
    host_session::{HostCommandPort, HostPeer, HostSession, OwnerCheck, lock},
};
use harw_protocol::cloud_files_v2::{
    FileWireError, FrameBody, HostRefusal, HostReply, HostRequest, SealedFileFrame,
};
use harw_sealed_files::{
    keys::{Arrival, FileEnd, FileKeys, FileRoute},
    visit::HostVisit,
};
use std::{
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

/// Milliseconds since 1970. A clock before that opens no visit.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|time| u64::try_from(time.as_millis()).ok())
        .unwrap_or_default()
}

impl Publisher {
    /// Offers Cloud Files v2 under the file keys of this host. Once only.
    pub fn enable_sealing(&self, keys: FileKeys, host: FileEnd) -> bool {
        self.host.sealing.set((Arc::new(keys), host)).is_ok()
    }
    /// One session for each connection. `None` without file keys: this host
    /// then offers only v1.
    pub fn sealed_session(
        self: &Arc<Self>,
        peer: HostPeer,
        owner: OwnerCheck,
    ) -> Option<SealedSession> {
        let (keys, host) = self.host.sealing.get()?;
        let route = FileRoute {
            host: host.clone(),
            client: peer.end.clone(),
            tenant: Some(peer.tenant.clone()),
        };
        // The connection is direct, so the card of the client is pinned anew
        // on each one.
        let visit = HostVisit::new(Arc::clone(keys), route, None).ok()?;
        Some(SealedSession {
            session: HostSession::new(self, peer, owner, true),
            visit: Mutex::new(visit),
        })
    }
}

/// The visit of one connection and its requests. Several frames may be answered
/// at once.
pub struct SealedSession {
    session: HostSession,
    /// Never held while a request runs.
    visit: Mutex<HostVisit>,
}
impl SealedSession {
    /// See [`HostSession::bind_commands`].
    pub fn bind_commands(&self, port: Arc<dyn HostCommandPort>) -> bool {
        self.session.bind_commands(port)
    }
    /// Asks before every decision, also in an upload that finishes in the
    /// background, whether the device is still enrolled. Once per session,
    /// before its first frame. The check must answer `false` when it cannot
    /// find out, and must not hold the publisher or the host.
    pub fn bind_enrolment(&self, check: OwnerCheck) -> bool {
        self.session.bind_enrolment(check)
    }
    /// An error only means that no frame can be built at all.
    pub fn frame(&self, frame: &SealedFileFrame) -> Result<SealedFileFrame, FileWireError> {
        match self.answer(frame).map(FrameBody::into_frame) {
            Some(Ok(answer)) => Ok(answer),
            _ => FrameBody::Refused.into_frame(),
        }
    }
    fn answer(&self, frame: &SealedFileFrame) -> Option<FrameBody> {
        match FrameBody::from_frame(frame).ok()? {
            FrameBody::Hello(hello) => {
                let end = &self.session.peer.end;
                let arrival = Arrival::Direct {
                    node: &end.node,
                    fingerprint: &end.fingerprint,
                };
                let context = lock(&self.visit).hello(&hello, arrival, now_ms());
                context.ok().map(FrameBody::Context)
            }
            FrameBody::Open(open) => {
                let opened = lock(&self.visit).open(&open, now_ms(), || self.session.admitted());
                opened.ok().map(FrameBody::Record)
            }
            FrameBody::Record(record) => self.record(&record),
            FrameBody::Context(_) | FrameBody::Refused => None,
        }
    }
    fn record(&self, record: &[u8]) -> Option<FrameBody> {
        // The lock ends with this statement, before the request runs.
        let opened = lock(&self.visit).open_record(record, now_ms());
        let (number, clear) = opened.ok()?;
        let request = HostRequest::decode(&clear);
        drop(clear);
        let reply = match request {
            Ok(request) => self.session.handle(request),
            // Authentic, but nothing that this host understands.
            Err(_) => HostRefusal::Unsupported.into(),
        };
        let mut clear = reply
            .encode()
            .or_else(|_| HostReply::from(HostRefusal::TooLarge).encode())
            .ok()?;
        let sealed = lock(&self.visit).seal_record(number, &clear, now_ms());
        // Wiped (best effort). `black_box` keeps the optimizer from dropping
        // writes that nobody reads.
        clear.fill(0);
        let _ = std::hint::black_box(clear.as_slice());
        sealed.ok().map(FrameBody::Record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_session::tests::{Fixture, TestResult, peer, refused};
    use harw_sealed_files::visit::{ClientStep, ClientVisit};
    use std::{
        fs,
        sync::atomic::{AtomicBool, Ordering},
    };

    const HOST_KEY: [u8; 32] = [9; 32];

    fn host_end() -> TestResult<FileEnd> {
        Ok(FileEnd {
            node: "host-1".parse()?,
            fingerprint: HOST_KEY,
        })
    }
    fn sealed(f: &Fixture) -> TestResult<SealedSession> {
        f.publisher
            .enable_sealing(FileKeys::generate()?, host_end()?);
        f.publisher
            .sealed_session(peer("phone", 1)?, f.owner())
            .ok_or_else(|| "sealed session expected".into())
    }
    fn exchange(session: &SealedSession, body: FrameBody) -> TestResult<FrameBody> {
        Ok(FrameBody::from_frame(&session.frame(&body.into_frame()?)?)?)
    }
    /// Runs the visit like a phone does.
    fn visit(session: &SealedSession) -> TestResult<ClientVisit> {
        let host = host_end()?;
        let route = FileRoute {
            host: host.clone(),
            client: peer("phone", 1)?.end,
            tenant: Some("tenant".into()),
        };
        let keys = Arc::new(FileKeys::generate()?);
        let (mut client, hello) = ClientVisit::start(keys, route, None, now_ms())?;
        let FrameBody::Context(context) = exchange(session, FrameBody::Hello(hello))? else {
            return Err("context expected".into());
        };
        let arrival = Arrival::Direct {
            node: &host.node,
            fingerprint: &host.fingerprint,
        };
        let ClientStep::Open(open) = client.answer(&context, arrival)? else {
            return Err("envelope expected".into());
        };
        let FrameBody::Record(opened) = exchange(session, FrameBody::Open(open))? else {
            return Err("open visit expected".into());
        };
        client.opened(&opened)?;
        Ok(client)
    }
    fn ask(
        session: &SealedSession,
        client: &mut ClientVisit,
        request: HostRequest,
    ) -> TestResult<HostReply> {
        let (number, record) = client.seal_record(&request.encode()?)?;
        let FrameBody::Record(answer) = exchange(session, FrameBody::Record(record))? else {
            return Err("sealed answer expected".into());
        };
        Ok(HostReply::decode(&client.open_record(number, &answer)?)?)
    }

    #[test]
    fn without_file_keys_there_is_no_sealed_session() -> TestResult {
        let f = Fixture::new()?;
        assert!(
            f.publisher
                .sealed_session(peer("phone", 1)?, f.owner())
                .is_none()
        );
        sealed(&f)?;
        assert!(
            !f.publisher
                .enable_sealing(FileKeys::generate()?, host_end()?)
        );
        Ok(())
    }

    #[test]
    fn a_visit_answers_requests_inside_the_seal() -> TestResult {
        let f = Fixture::new()?;
        fs::write(f.path("note"), "text")?;
        let session = sealed(&f)?;
        let mut client = visit(&session)?;
        let HostReply::Text { text, .. } = ask(
            &session,
            &mut client,
            HostRequest::ReadText {
                origin: f.origin("note"),
                offset: 0,
            },
        )?
        else {
            return Err("text expected".into());
        };
        assert_eq!(text, "text");
        // Not decodable, but authentic.
        let (number, record) = client.seal_record(b"odd")?;
        let FrameBody::Record(answer) = exchange(&session, FrameBody::Record(record))? else {
            return Err("sealed answer expected".into());
        };
        assert_eq!(
            HostReply::decode(&client.open_record(number, &answer)?)?,
            refused(HostRefusal::Unsupported)
        );
        Ok(())
    }

    #[test]
    fn whatever_is_not_authentic_gets_the_same_refusal() -> TestResult {
        let f = Fixture::new()?;
        let session = sealed(&f)?;
        let record = || FrameBody::Record(vec![1; 64]);
        assert!(exchange(&session, record())? == FrameBody::Refused);
        let mut client = visit(&session)?;
        let (_, request) = client.seal_record(&HostRequest::Exports.encode()?)?;
        let request = FrameBody::Record(request);
        assert!(matches!(
            exchange(&session, request.clone())?,
            FrameBody::Record(_)
        ));
        for frame in [request, record(), FrameBody::Refused] {
            assert!(exchange(&session, frame)? == FrameBody::Refused);
        }
        let unreadable = SealedFileFrame::new(vec![0xff; 8])?;
        assert_eq!(
            session.frame(&unreadable)?,
            FrameBody::Refused.into_frame()?
        );
        // The visit of one connection is worth nothing on another.
        let other = sealed(&f)?;
        let (_, request) = client.seal_record(&HostRequest::Exports.encode()?)?;
        assert!(exchange(&other, FrameBody::Record(request))? == FrameBody::Refused);
        Ok(())
    }

    #[test]
    fn a_removed_device_opens_no_visit_and_gets_no_answer() -> TestResult {
        let f = Fixture::new()?;
        let session = sealed(&f)?;
        let enrolled = Arc::new(AtomicBool::new(true));
        let check = Arc::clone(&enrolled);
        assert!(session.bind_enrolment(Arc::new(move || check.load(Ordering::SeqCst))));
        let mut client = visit(&session)?;
        assert!(matches!(
            ask(&session, &mut client, HostRequest::Exports)?,
            HostReply::Exports { .. }
        ));
        enrolled.store(false, Ordering::SeqCst);
        assert_eq!(
            ask(&session, &mut client, HostRequest::Exports)?,
            refused(HostRefusal::Revoked)
        );
        let removed = sealed(&f)?;
        assert!(removed.bind_enrolment(Arc::new(|| false)));
        assert!(visit(&removed).is_err());
        Ok(())
    }

    #[test]
    fn only_a_current_owner_confirms_writing() -> TestResult {
        let f = Fixture::new()?;
        let session = sealed(&f)?;
        let mut client = visit(&session)?;
        let allow = || HostRequest::AllowWriting {
            export: f.id.clone(),
        };
        assert_eq!(
            ask(&session, &mut client, allow())?,
            refused(HostRefusal::NotWritable)
        );
        assert_eq!(f.audits("confirm-write", "deny")?, 1);
        f.is_owner.store(true, Ordering::SeqCst);
        let mut offers = || -> TestResult<(bool, bool)> {
            match ask(&session, &mut client, HostRequest::Exports)? {
                HostReply::Exports { exports } if exports.len() == 1 => {
                    Ok((exports[0].writable, exports[0].may_allow_writing))
                }
                other => Err(format!("one export expected, not {other:?}").into()),
            }
        };
        assert_eq!(offers()?, (false, true));
        assert_eq!(session.session.handle(allow()), HostReply::WritingAllowed);
        assert_eq!(offers()?, (true, false));
        assert_eq!(f.audits("confirm-write", "allow")?, 1);
        // The right rests on the role.
        f.is_owner.store(false, Ordering::SeqCst);
        assert_eq!(offers()?, (false, false));
        Ok(())
    }
}
