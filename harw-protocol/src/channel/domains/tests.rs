use super::*;
use ClientChannel::{Assistant, Dod, Files, OperatorCommand, Session, Terminal};

#[test]
fn separate_paths_and_handshakes_never_grant_a_session_or_another_domain() {
    let visits = [
        (ClientChannel::SessionQuery, METHOD_SESSION_HISTORY),
        (ClientChannel::Attachments, METHOD_ATTACHMENT_READ),
        (ClientChannel::JobControl, METHOD_JOB_CONTROL),
        (ClientChannel::JobEvents, METHOD_JOB_EVENTS),
        (ClientChannel::Library, METHOD_CLOUD_LIBRARY),
        (ClientChannel::DodAction, METHOD_DOD_ASK_ANSWER),
    ];
    for (channel, method) in visits {
        let Some((path, protocol)) = channel.session_wire_route() else {
            panic!("missing route");
        };
        assert_eq!(ClientChannel::from_session_path(path), Some(channel));
        let offered: Vec<_> = channel
            .domain_features()
            .iter()
            .map(|f| f.to_string())
            .collect();
        assert!(channel.domain_hello(DOMAIN_WIRE_MINOR, channel.domain_caps(), &offered));
        for unsupported in [0, DOMAIN_WIRE_MINOR - 1, DOMAIN_WIRE_MINOR + 1, u32::MAX] {
            assert!(!channel.domain_hello(unsupported, channel.domain_caps(), &offered));
        }
        assert!(!channel.domain_hello(DOMAIN_WIRE_MINOR, ClientCaps::OPERATE, &offered));
        assert!(!channel.domain_hello(
            DOMAIN_WIRE_MINOR,
            channel.domain_caps(),
            &["not-declared".into()]
        ));
        assert!(channel.admits_on_visit(METHOD_SESSION_HELLO, true));
        assert!(channel.admits_on_visit(method, true));
        for other in [Session, Files, Dod, Assistant, Terminal, OperatorCommand]
            .into_iter()
            .chain(CLIENT_DOMAINS)
        {
            if other != channel {
                assert!(!other.admits_on_visit(method, true));
                if let Some((other_path, other_protocol)) = other.session_wire_route() {
                    assert_ne!(other_path, path);
                    assert_ne!(other_protocol, protocol);
                }
            }
        }
        for forbidden in [
            METHOD_TURN_SUBMIT,
            METHOD_APPROVAL_RESP,
            METHOD_GATEWAY_SESSIONS_LIST,
            METHOD_TOOL_CALL,
            METHOD_SESSION_ATTACH,
            METHOD_SESSION_CREATE,
            "unexpected",
        ] {
            assert!(!channel.admits_on_visit(forbidden, false));
        }
    }
    for legacy in [
        METHOD_JOBS_GET,
        METHOD_JOBS_RETRY,
        METHOD_FILE_READ,
        METHOD_SESSION_PAGE,
    ] {
        assert!(Session.admits_on_visit(legacy, false));
        assert!(!Session.admits_on_visit(legacy, true));
    }
    assert!(!Session.admits_on_visit(METHOD_JOB_CONTROL, false));
    assert!(!Session.admits_on_visit(METHOD_DOD_ASK_ANSWER, false));
    assert!(!Session.admits_on_visit(METHOD_DOD_ASK_RECEIPT, false));
    assert!(ClientChannel::from_session_path("/harw/attachments/v2").is_none());
    assert!(ClientChannel::from_session_path("/harw/library/v1?admin").is_none());
}

#[test]
fn feature_subsets_never_implicitly_authorize_a_sibling_method() {
    use features::*;
    let enabled = |channel: ClientChannel, method, granted, features: &[&str]| {
        channel.negotiated_domain_method(
            method,
            &HelloAck {
                wire_minor: DOMAIN_WIRE_MINOR,
                host_epoch: 1,
                granted,
                features: features.iter().map(|name| (*name).into()).collect(),
            },
        )
    };
    let attachments = ClientChannel::Attachments;
    let observe = ClientCaps::OBSERVE;
    let steer = attachments.domain_caps();
    assert!(enabled(
        attachments,
        METHOD_ATTACHMENT_READ,
        observe,
        &[SESSION_FILES_V1]
    ));
    assert!(!enabled(
        attachments,
        METHOD_FILE_BEGIN,
        observe,
        &[SESSION_FILES_V1]
    ));
    assert!(!enabled(attachments, METHOD_FILE_BEGIN, steer, &[MEDIA]));
    assert!(enabled(
        attachments,
        METHOD_FILE_BEGIN,
        steer,
        &[SESSION_FILES_V1]
    ));
    assert!(!enabled(
        attachments,
        METHOD_MEDIA_GET,
        steer,
        &[SESSION_FILES_V1]
    ));
    assert!(!enabled(
        attachments,
        METHOD_MEDIA_GET,
        observe,
        &[MEDIA, MEDIA]
    ));
    assert!(!enabled(
        attachments,
        METHOD_SESSION_HELLO,
        observe,
        &[MEDIA]
    ));
    assert!(!enabled(
        attachments,
        METHOD_SESSION_HISTORY,
        observe,
        &[MEDIA]
    ));
    assert!(!enabled(
        ClientChannel::SessionQuery,
        METHOD_ARCHIVE_CHECKPOINT_PAGE,
        steer,
        &[]
    ));
    assert!(!enabled(
        ClientChannel::SessionQuery,
        METHOD_SESSION_HISTORY,
        steer,
        &[ARCHIVE_RETAINED_REWRITE_V1]
    ));
    assert!(enabled(
        ClientChannel::SessionQuery,
        METHOD_SESSION_PAGE,
        steer,
        &[]
    ));
    let decision = [DOD_READ_V1, DOD_INBOX_V1, DOD_ANSWER_V1];
    assert!(enabled(
        ClientChannel::DodAction,
        METHOD_DOD_ASK_ANSWER,
        observe,
        &decision
    ));
    assert!(!enabled(
        ClientChannel::DodAction,
        METHOD_DOD_ASK_RECEIPT,
        observe,
        &decision
    ));
}

#[test]
fn gaps_attempt_changes_and_foreign_positions_are_distinct() {
    let first = JobCursor {
        work_id: WorkId::new(),
        source: ContentDigest::of(b"launch"),
        attempt: 1,
        lease_epoch: 2,
        revision: 4,
    };
    assert_eq!(first.progress(None), Some(JobProgress::Initial));
    assert_eq!(first.progress(Some(&first)), Some(JobProgress::Unchanged));
    let mut next = first.clone();
    next.revision += 1;
    assert_eq!(next.progress(Some(&first)), Some(JobProgress::Next));
    assert_eq!(first.progress(Some(&next)), None);
    next.revision += 1;
    assert_eq!(next.progress(Some(&first)), Some(JobProgress::Gap));
    next.lease_epoch += 1;
    assert_eq!(
        next.progress(Some(&first)),
        Some(JobProgress::AttemptChangedWithGap)
    );
    next.revision -= 1;
    assert_eq!(
        next.progress(Some(&first)),
        Some(JobProgress::AttemptChanged)
    );
    next.source = ContentDigest::of(b"replacement");
    assert_eq!(next.progress(Some(&first)), None);
}
