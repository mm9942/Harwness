use super::*;
use harw_protocol::{
    ClientCaps,
    session_wire::{SESSION_WIRE_MINOR, features},
};

fn display_port() -> Result<Observed> {
    let observed = Observed::default();
    let visit = crate::conn::DomainVisit::acquire(&Mutex::default())?;
    observed.scope.set(visit).map_err(|_| stale())?;
    Ok(observed)
}

#[test]
fn background_refresh_and_reconnect_never_upgrade_a_pending_click() -> Result<()> {
    let first = JobCursor {
        work_id: WorkId::try_from_str("job").map_err(|_| stale())?,
        source: harw_types::ContentDigest::of(b"job-owner"),
        attempt: 1,
        lease_epoch: 2,
        revision: 3,
    };
    let view = display_port()?;
    let (old, progress) = view.display(first.clone())?;
    assert_eq!(progress, JobProgress::Initial);
    assert!(view.take_displayed("job", None).is_err());
    assert!(view.take_displayed("other", Some(&old)).is_err());
    let reconnected = display_port()?;
    let (current, _) = reconnected.display(first.clone())?;
    assert_ne!(old, current);
    assert!(reconnected.take_displayed("job", Some(&old)).is_err());
    assert_eq!(reconnected.take_displayed("job", Some(&current))?, first);
    assert!(reconnected.take_displayed("job", Some(&current)).is_err());

    let mut next = first.clone();
    next.attempt += 1;
    next.revision += 4;
    next.lease_epoch += 1;
    view.jobs
        .lock()
        .map_err(|_| stale())?
        .insert("job".into(), next.clone());
    assert!(view.take_displayed("job", Some(&old)).is_err());
    let (fresh, progress) = view.display(next.clone())?;
    assert_eq!(progress, JobProgress::AttemptChangedWithGap);
    assert_ne!(fresh, old);
    assert!(view.take_displayed("job", Some(&old)).is_err());
    assert!(view.display(first).is_err());
    assert_eq!(view.take_displayed("job", Some(&fresh))?, next);
    Ok(())
}

fn anchor() -> HelloAck {
    HelloAck {
        wire_minor: SESSION_WIRE_MINOR,
        host_epoch: 7,
        granted: ClientCaps::OPERATE,
        features: [
            features::SESSION_FILES_V1,
            features::OVERVIEW,
            features::CLOUD_LIBRARY_V1,
            features::DOD_READ_V1,
            features::DOD_INBOX_V1,
            features::DOD_ANSWER_V1,
            features::MANAGE,
            features::STEPUP,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
    }
}

#[test]
fn dedicated_hello_never_inherits_privileged_session_features() -> Result<()> {
    for channel in harw_protocol::channel::CLIENT_DOMAINS {
        let options = options(channel, &anchor())?;
        let caps = options.requested_caps.ok_or_else(stale)?;
        assert!(!caps.approve && !caps.control);
        assert!(channel.domain_hello(SESSION_WIRE_MINOR, caps, &options.features));
        assert!(
            options
                .features
                .iter()
                .all(|name| channel.domain_features().contains(&name.as_str()))
        );
        let (bytes, items) = channel.domain_limits().ok_or_else(stale)?;
        assert_eq!(options.limits.max_message_bytes, bytes);
        assert_eq!(options.limits.max_frame_bytes, bytes);
        assert_eq!(options.limits.max_in_flight, items);
        assert_eq!(options.limits.response_buffer, items + 1);
    }
    assert!(
        options(ClientChannel::SessionQuery, &anchor())?
            .requested_caps
            .is_some_and(|caps| caps.steer)
    );
    for unsupported in [0, SESSION_WIRE_MINOR - 1, SESSION_WIRE_MINOR + 1] {
        let mut stale = anchor();
        stale.wire_minor = unsupported;
        for channel in harw_protocol::channel::CLIENT_DOMAINS {
            assert!(options(channel, &stale).is_err());
        }
    }
    let mut read_only = anchor();
    read_only.granted = ClientCaps::OBSERVE;
    for channel in [ClientChannel::JobControl, ClientChannel::Library] {
        assert!(options(channel, &read_only).is_err());
    }
    assert!(options(ClientChannel::JobEvents, &read_only).is_ok());
    read_only.features.clear();
    assert!(options(ClientChannel::JobEvents, &read_only).is_err());
    assert!(options(ClientChannel::Attachments, &read_only).is_err());
    assert!(options(ClientChannel::SessionQuery, &read_only).is_ok());
    assert!(options(ClientChannel::Session, &read_only).is_err());
    Ok(())
}

#[test]
fn attachment_length_and_padding_are_exact_even_at_the_boundary() {
    assert!(exact_chunk("", 0));
    assert!(exact_chunk("YQ==", 1));
    assert!(exact_chunk("YWI=", 2));
    assert!(exact_chunk("YWJj", 3));
    assert!(!exact_chunk("YWJj", 2));
    assert!(!exact_chunk("YQ==", 2));
    assert!(!exact_chunk("Y!==", 1));
    assert!(!exact_chunk("YWJj", 4));
    let bytes = SESSION_FILE_CHUNK_BYTES;
    let padding = (3 - bytes % 3) % 3;
    let full = "A".repeat(bytes.div_ceil(3) * 4 - padding) + &"=".repeat(padding);
    assert!(exact_chunk(&full, bytes as u64));
    assert!(exact_chunk(&full, bytes as u64 + 64));
    assert!(!exact_chunk(&full, bytes as u64 - 1));
}
