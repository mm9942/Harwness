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
fn overview_is_closed_to_actions_and_rejects_mixed_or_partial_negotiation() {
    use features::*;
    let names = [DOD_READ_V1, DOD_OVERVIEW_V1].map(str::to_owned);
    let mut ack = HelloAck {
        wire_minor: DOMAIN_WIRE_MINOR,
        host_epoch: 7,
        granted: ClientCaps::OBSERVE,
        features: names.to_vec(),
    };
    assert!(Dod.negotiated_domain_method(METHOD_DOD_OVERVIEW, &ack));
    for channel in [Session, Files, Assistant, ClientChannel::DodAction] {
        assert!(!channel.negotiated_domain_method(METHOD_DOD_OVERVIEW, &ack));
        assert!(!channel.admits_on_visit(METHOD_DOD_OVERVIEW, false));
        assert!(!channel.admits_on_visit(METHOD_DOD_OVERVIEW, true));
    }
    for method in [
        METHOD_DOD_SNAPSHOT,
        METHOD_DOD_ASK_ANSWER,
        METHOD_DOD_ASK_RECEIPT,
    ] {
        assert!(!Dod.negotiated_domain_method(method, &ack));
    }
    for caps in [None, Some(ClientCaps::OPERATE), Some(ClientCaps::NONE)] {
        assert!(!Dod.dod_overview_hello(DOMAIN_WIRE_MINOR, caps, &names));
    }
    for version in [0, DOMAIN_WIRE_MINOR - 1, DOMAIN_WIRE_MINOR + 1] {
        assert!(!Dod.dod_overview_hello(version, Some(ack.granted), &names));
    }
    for extra in [
        DOD_READ_V1,
        DOD_WAKE_V1,
        DOD_ASSIGNED_V1,
        DOD_ANSWER_V1,
        DOD_FEED_V1,
        DOD_VERDICTS_V1,
        DOD_HISTORY_V1,
    ] {
        ack.features.push(extra.into());
        assert!(!Dod.negotiated_domain_method(METHOD_DOD_OVERVIEW, &ack));
        ack.features.pop();
    }
    ack.features
        .extend([DOD_INBOX_V1.to_owned(), DOD_ASSIGNED_V1.to_owned()]);
    assert!(Dod.negotiated_domain_method(METHOD_DOD_OVERVIEW, &ack));
    ack.host_epoch = 0;
    assert!(!Dod.negotiated_domain_method(METHOD_DOD_OVERVIEW, &ack));
}

#[test]
fn wake_is_an_exclusive_dod_visit_even_on_legacy_sessions() {
    use features::*;
    assert_eq!(METHOD_DOD_WAKE, "dod.wake");
    assert_eq!(DOD_WAKE_V1, "dod_wake_v1");
    assert!(is_dod_method(METHOD_DOD_WAKE));
    let mut ack = HelloAck {
        wire_minor: DOMAIN_WIRE_MINOR,
        features: vec![DOD_WAKE_V1.into()],
        host_epoch: 7,
        granted: ClientCaps::OBSERVE,
    };
    assert!(Dod.negotiated_domain_method(METHOD_DOD_WAKE, &ack));
    for channel in [
        Session,
        Files,
        Assistant,
        ClientChannel::Endpoint,
        Terminal,
        OperatorCommand,
        ClientChannel::Control,
    ]
    .into_iter()
    .chain(CLIENT_DOMAINS)
    {
        assert!(!channel.negotiated_domain_method(METHOD_DOD_WAKE, &ack));
        assert!(!channel.admits_on_visit(METHOD_DOD_WAKE, false));
        assert!(!channel.admits_on_visit(METHOD_DOD_WAKE, true));
        assert!(!channel.dod_wake_hello(ack.wire_minor, Some(ack.granted), &ack.features));
    }
    for method in [
        METHOD_DOD_SNAPSHOT,
        METHOD_DOD_OVERVIEW,
        METHOD_DOD_ASK_ANSWER,
        METHOD_DOD_ASK_RECEIPT,
        METHOD_SESSION_LIST,
        METHOD_SESSION_HELLO,
    ] {
        assert!(!Dod.negotiated_domain_method(method, &ack));
    }
    for extra in [
        DOD_READ_V1,
        DOD_WAKE_V1,
        DOD_OVERVIEW_V1,
        DOD_INBOX_V1,
        DOD_ANSWER_V1,
        DOD_ANSWER_RECEIPT_V1,
        DOD_HISTORY_V1,
        CLOUD_FILES_V1,
        "unknown",
    ] {
        ack.features.push(extra.into());
        assert!(!Dod.negotiated_domain_method(METHOD_DOD_WAKE, &ack));
        ack.features.pop();
    }
    for caps in [None, Some(ClientCaps::OPERATE), Some(ClientCaps::NONE)] {
        assert!(!Dod.dod_wake_hello(DOMAIN_WIRE_MINOR, caps, &ack.features));
    }
    for minor in [0, DOMAIN_WIRE_MINOR - 1, DOMAIN_WIRE_MINOR + 1] {
        assert!(!Dod.dod_wake_hello(minor, Some(ack.granted), &ack.features));
    }
    ack.host_epoch = 0;
    assert!(!Dod.negotiated_domain_method(METHOD_DOD_WAKE, &ack));
    ack.host_epoch = 1;
    ack.features = vec![DOD_READ_V1.into(), DOD_OVERVIEW_V1.into()];
    assert!(!Dod.negotiated_domain_method(METHOD_DOD_WAKE, &ack));
}

/// Origin and older incidents belong to the ordinary read visit only.
#[test]
fn closed_visits_never_carry_the_history_feature() {
    use features::*;
    assert_eq!(DOD_HISTORY_V1, "dod_history_v1");
    for channel in CLIENT_DOMAINS {
        assert!(!channel.domain_features().contains(&DOD_HISTORY_V1));
    }
    let action = ClientChannel::DodAction;
    let mut names = [DOD_READ_V1, DOD_INBOX_V1, DOD_ANSWER_V1]
        .map(str::to_owned)
        .to_vec();
    assert!(action.domain_hello(DOMAIN_WIRE_MINOR, ClientCaps::OBSERVE, &names));
    names.push(DOD_HISTORY_V1.into());
    assert!(!action.domain_hello(DOMAIN_WIRE_MINOR, ClientCaps::OBSERVE, &names));
}

/// Reading has its own name, so an older host never meets it unannounced.
#[test]
fn project_memory_is_readable_on_four_visits_and_managed_on_none() {
    use features::*;
    assert_eq!(PROJECT_MEMORY_VISITS_V1, "project_memory_visits_v1");
    for channel in CLIENT_DOMAINS {
        let names = channel.domain_features();
        assert_eq!(
            names.contains(&PROJECT_MEMORY_VISITS_V1),
            matches!(
                channel,
                ClientChannel::SessionQuery
                    | ClientChannel::Attachments
                    | ClientChannel::JobEvents
                    | ClientChannel::JobControl
            )
        );
        assert!(!names.contains(&PROJECT_MEMORY_V1));
        for method in PROJECT_MEMORY_METHODS {
            assert!(!channel.admits_on_visit(method, true));
            assert!(!channel.admits_on_visit(method, false));
        }
    }

    let hello = |channel: ClientChannel, caps, names: &[&str]| {
        let names: Vec<_> = names.iter().map(|name| (*name).to_owned()).collect();
        channel.domain_hello(DOMAIN_WIRE_MINOR, caps, &names)
    };
    let query = ClientChannel::SessionQuery;
    let steer = query.domain_caps();
    let observe = ClientCaps::OBSERVE;
    assert!(hello(query, steer, &[PROJECTS, PROJECT_MEMORY_VISITS_V1]));
    assert!(!hello(
        query,
        observe,
        &[PROJECTS, PROJECT_MEMORY_VISITS_V1]
    ));
    assert!(!hello(query, steer, &[PROJECTS, PROJECT_MEMORY_V1]));
    // Peers that do not know the name.
    assert!(hello(query, observe, &[PROJECTS]));
    assert!(hello(query, observe, &[]));

    let files = ClientChannel::Attachments;
    assert!(!hello(files, steer, &[PROJECT_MEMORY_VISITS_V1]));
    let readable = [SESSION_FILES_V1, PROJECT_MEMORY_VISITS_V1];
    assert!(hello(files, steer, &readable));
    assert!(!hello(files, observe, &readable));
    assert!(hello(files, observe, &[SESSION_FILES_V1]));

    let jobs = [OVERVIEW, PROJECT_MEMORY_VISITS_V1];
    assert!(hello(ClientChannel::JobEvents, observe, &jobs));
    assert!(!hello(ClientChannel::JobEvents, observe, &jobs[1..]));
    let control = ClientChannel::JobControl;
    assert!(hello(control, control.domain_caps(), &jobs));
    assert!(!hello(control, observe, &jobs));

    // The name negotiates no method of its own.
    let ack = |names: &[&str]| HelloAck {
        wire_minor: DOMAIN_WIRE_MINOR,
        host_epoch: 1,
        granted: steer,
        features: names.iter().map(|name| (*name).to_owned()).collect(),
    };
    let alone = ack(&[PROJECT_MEMORY_VISITS_V1]);
    assert!(!query.negotiated_domain_method(METHOD_SESSION_PROJECTS, &alone));
    assert!(!files.negotiated_domain_method(METHOD_MEDIA_GET, &alone));
    assert!(!files.negotiated_domain_method(METHOD_MEDIA_GET, &ack(&readable)));
    assert!(files.negotiated_domain_method(METHOD_FILE_BEGIN, &ack(&readable)));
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
