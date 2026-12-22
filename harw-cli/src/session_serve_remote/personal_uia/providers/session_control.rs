//! Serves the owner's hosted sessions to a device with the separate right to
//! see them. The host admits a review with the conversation right, so this
//! provider additionally proves an approving Owner device and exactly the
//! granted right and scope before it reads any session. Steering and
//! cancelling cannot be granted, so both always end as not granted.
//!
//! Only the sessions of this coordinator are served. A foreign, missing or
//! isolated session looks the same, and no ID, title or text is logged.
//!
//! A visit runs inside a delivery that holds the device policy, the membership
//! and the grant store shared. Take no exclusive lock on them here, publish
//! nothing and open no `Target`.

use std::{
    collections::HashMap,
    num::NonZeroU64,
    os::fd::AsFd as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use harw_fsutil::open_dir_at;
use harw_protocol::{
    PortError,
    uia::{
        ASSISTANT_REVIEW_SECS, AssistantInstanceRef, AssistantSessionAction as Action,
        AssistantSessionGrant, AssistantSessionReply as Reply, AssistantSessionRequest as Request,
        AssistantSessionResult as Outcome, AssistantSessionRight as Right,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantNotebookWitness, AssistantSessionControlProvider, HostError,
    membership::VerifiedUserMembership,
    record::RecordStore,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::{PersonalUiaGrantStore, SessionAccess},
};
use jiff::{SignedDuration, Timestamp};

use super::{Mount, MountedInstance};
use crate::{
    personal_uia_grant::require_delegate_owner,
    personal_uia_provision::open_private,
    personal_uia_sessions::{Sessions, conversations, transcript_root},
    personal_uia_workbench::setup::{Source, identity},
};

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

struct Mounted {
    instance: MountedInstance,
    source: Source,
    grants: Arc<PersonalUiaGrantStore>,
}

struct Fleet {
    instances: HashMap<AssistantInstanceRef, Mounted>,
    catalog: Arc<PersonalUiaCatalog>,
    /// Fixed while this host runs, like the place where it writes.
    transcripts: PathBuf,
    epoch: u64,
}

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    let identity = identity(mount.remote)?;
    let mut instances = HashMap::new();
    for mounted in mount.instances {
        let source = Source {
            home: mount.home.to_owned(),
            remote: mount.remote_dir.to_owned(),
            profile: mount.profile_name.to_owned(),
            identity,
            instance: mounted.instance.clone(),
            directory: Arc::clone(&mounted.instance_state),
        };
        let grants = PersonalUiaGrantStore::from_directory(
            open_dir_at(mounted.instance_state.as_fd(), Path::new("grants"))?,
            mounted.instance.clone(),
            mount.membership.clone(),
        )?
        .with_floor(crate::personal_uia_provision::open_private(
            &mount
                .remote_dir
                .join(crate::personal_uia_provision::STORE)
                .join("catalog"),
        )?)?;
        let entry = Mounted {
            instance: mounted.clone(),
            source,
            grants: Arc::new(grants),
        };
        if instances.insert(mounted.instance.clone(), entry).is_some() {
            return Err(HostError::Revoked);
        }
    }
    mount
        .host
        .install_persistent_uia_session_control(Arc::new(Fleet {
            instances,
            catalog: Arc::clone(mount.catalog),
            transcripts: transcript_root(mount.home, mount.remote_dir)?,
            epoch: mount.host.epoch(),
        }))
}

impl AssistantSessionControlProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let mounted = self
            .instances
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        request.validate().map_err(|_| HostError::Revoked)?;
        if !attached()
            || request.instance != mounted.source.instance
            || request.grant_revision != admission.grant_revision()
            || request.definition != record.definition
            || request.config_revision != record.config_revision
        {
            return Err(HostError::Revoked);
        }
        Visit {
            fleet: self,
            mounted,
            record,
            member: admission.member(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
            attached,
        }
        .answer(request)
    }
}

/// Whether the request names this coordinator, the only node served here.
fn served(request: &Request) -> bool {
    request.node == request.instance.coordinator.node
}

/// The right that this action needs and `access` does not give, if any. An
/// action without one exact session is limited to the scope by its reader.
fn missing(access: Option<&SessionAccess>, action: &Action) -> Option<Right> {
    let right = action.right()?;
    let granted = access.is_some_and(|access| {
        access.rights.contains(&right)
            && action
                .session()
                .is_none_or(|session| access.scope.covers(session))
    });
    (!granted).then_some(right)
}

/// The stored access as one entry for each right.
fn reported(
    access: Option<&SessionAccess>,
    revision: NonZeroU64,
    expires_at: Timestamp,
) -> Vec<AssistantSessionGrant> {
    access.map_or_else(Vec::new, |access| {
        access
            .rights
            .iter()
            .map(|right| AssistantSessionGrant {
                right: *right,
                revision,
                scope: access.scope.clone(),
                expires_at,
            })
            .collect()
    })
}

/// Answer inside `access`. `sessions` opens the sources and runs only for an
/// action which the access permits.
fn read<'a>(
    access: Option<&SessionAccess>,
    request: &Request,
    opened: Timestamp,
    sessions: impl FnOnce() -> Result<Sessions<'a>, HostError>,
) -> Result<Outcome, HostError> {
    if !served(request) {
        return Ok(Outcome::Unsupported {});
    }
    if let Some(right) = missing(access, &request.action) {
        return Ok(Outcome::NotGranted { right });
    }
    // Without an access only an inspection gets here.
    let Some(access) = access else {
        return Ok(Outcome::Rights {});
    };
    match &request.action {
        Action::Inspect {} => Ok(Outcome::Rights {}),
        Action::List { offset } => {
            let page = sessions()?.list(&access.scope, *offset, opened)?;
            Ok(Outcome::Sessions {
                rows: page.rows,
                next_offset: page.next_offset,
            })
        }
        Action::History { session, before } => {
            let history = sessions()?.history(session, *before, opened)?;
            Ok(Outcome::History {
                session: session.clone(),
                rows: history.rows,
                next: history.next,
            })
        }
        Action::Follow { session, after } => {
            // The messages of a followed session need their own right.
            let with_text =
                access.rights.contains(&Right::ReadHistory) && access.scope.covers(session);
            let followed = sessions()?.follow(session, *after, with_text, opened)?;
            Ok(Outcome::Followed {
                session: session.clone(),
                rows: followed.rows,
                next: followed.next,
                ended: followed.ended,
                state: Some(followed.state),
                state_at: Some(followed.state_at),
            })
        }
        Action::Notices { offset } => {
            let instance = &request.instance.key;
            let page = sessions()?.notices(instance, &access.scope, *offset, opened)?;
            Ok(Outcome::Notices {
                rows: page.rows,
                next_offset: page.next_offset,
            })
        }
        // No stored access holds these rights.
        Action::Preview { .. } | Action::Apply { .. } => Err(HostError::Revoked),
    }
}

/// The whole answer, valid for one review and never longer than the grant.
fn reply(
    request: &Request,
    rights: Vec<AssistantSessionGrant>,
    checked: Timestamp,
    grant_end: Timestamp,
    result: Outcome,
) -> Result<Reply, HostError> {
    let until = checked
        .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
        .map_err(|_| HostError::Revoked)?
        .min(grant_end);
    let reply = Reply {
        instance: request.instance.clone(),
        definition: request.definition.clone(),
        config_revision: request.config_revision,
        grant_revision: request.grant_revision,
        // The session access is part of the device grant.
        sharing_revision: request.grant_revision,
        node: request.node.clone(),
        checked_at: checked,
        expires_at: until,
        rights,
        result,
    };
    reply
        .validate_for(request)
        .map_err(|_| HostError::Revoked)?;
    Ok(reply)
}

struct Visit<'a> {
    fleet: &'a Fleet,
    mounted: &'a Mounted,
    record: &'a PersonalUiaRecord,
    member: &'a VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
    attached: &'a dyn Fn() -> bool,
}

impl Visit<'_> {
    fn current(&self) -> Result<(), HostError> {
        let source = &self.mounted.source;
        let instance = &source.instance;
        if !self.record.is_active()
            || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
            || self.record.instance != instance.key
            || self.record.coordinator_node != instance.coordinator.node
            || self.record.coordinator_key != instance.coordinator.key_fingerprint
            || self.record.canonical_session != self.mounted.instance.record.canonical_session
            || !crate::personal_uia_lifecycle::hosted_here(&source.home, self.record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        self.mounted.instance.require_pinned_directory()?;
        source.current()
    }

    /// The sight of sessions belongs only to an approving device of the owner.
    fn access(&self) -> Result<Option<SessionAccess>, HostError> {
        if require_delegate_owner(&self.mounted.source.remote, self.member).is_err() {
            return Ok(None);
        }
        self.mounted
            .grants
            .session_access(self.member, self.revision, self.expires_at, self.record)
    }

    fn answer(&self, request: &Request) -> Result<Projection, HostError> {
        self.current()?;
        if request
            .sharing_revision
            .is_some_and(|revision| revision != self.revision)
        {
            return Err(HostError::Revoked);
        }
        let started = Instant::now();
        let opened = Timestamp::now();
        let source = &self.mounted.source;
        let access = if served(request) {
            self.access()?
        } else {
            None
        };
        let result = read(access.as_ref(), request, opened, || {
            Ok(Sessions {
                records: RecordStore::new(&source.remote.join("host")),
                transcripts: &self.fleet.transcripts,
                epoch: Some(self.fleet.epoch),
                tenant: &self.member.tenant,
                own: conversations(&open_private(&source.remote)?, &self.fleet.catalog)?,
            })
        })?;
        let checked = Timestamp::now();
        let rights = reported(access.as_ref(), self.revision, self.expires_at);
        let reply = reply(request, rights, checked, self.expires_at, result)?;
        let until = reply.expires_at;
        // The clock may not have moved back while the sources were read.
        if opened > checked
            || !(self.attached)()
            || self.current().is_err()
            || !fresh(started, checked, until)
        {
            return Err(HostError::Revoked);
        }
        let witness = Witness {
            source: source.clone(),
            record: self.record.clone(),
            sight: access.map(|access| Sight {
                grants: Arc::clone(&self.mounted.grants),
                member: self.member.clone(),
                revision: self.revision,
                expires_at: self.expires_at,
                access,
            }),
            started,
            checked,
            until,
        };
        Ok((reply, Box::new(witness)))
    }
}

/// `started` precedes the reads, so a slow read shortens the visible time.
fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
    let now = Timestamp::now();
    checked <= now
        && now < until
        && SignedDuration::try_from(started.elapsed())
            .is_ok_and(|age| age < until.duration_since(checked))
}

/// The access that an answer was built from.
struct Sight {
    grants: Arc<PersonalUiaGrantStore>,
    member: VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
    access: SessionAccess,
}

impl Sight {
    fn is_current(&self, source: &Source, record: &PersonalUiaRecord) -> bool {
        require_delegate_owner(&source.remote, &self.member).is_ok()
            && self
                .grants
                .session_access(&self.member, self.revision, self.expires_at, record)
                .is_ok_and(|access| access.as_ref() == Some(&self.access))
    }
}

struct Witness {
    source: Source,
    record: PersonalUiaRecord,
    /// Present if the reply reports any right.
    sight: Option<Sight>,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The enclosing host guard rechecks membership, epoch, catalogue and
        // the device grant.
        if self.source.current().is_err()
            || !crate::personal_uia_lifecycle::hosted_here(&self.source.home, &self.record)
            || self
                .sight
                .as_ref()
                .is_some_and(|sight| !sight.is_current(&self.source, &self.record))
            || !fresh(self.started, self.checked, self.until)
        {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use harw_protocol::{
        HostedState,
        uia::{AssistantSessionChange, AssistantSessionScope as Scope},
    };
    use harw_session_store::RecordKind;
    use serde_json::json;

    use super::*;
    use crate::personal_uia_sessions::{
        PRIVATE_SESSIONS,
        fixture::{Host, TestResult, at, id, text},
    };

    const NODE: &str = "host";

    fn request(node: &str, action: Action) -> TestResult<Request> {
        Ok(serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {
                        "issuer": "issuer",
                        "issuer_key_fingerprint": vec![1_u8; 32],
                        "tenant": "acme",
                        "user_id": "account",
                    },
                    "instance_id": "one",
                },
                "coordinator": {
                    "node": NODE,
                    "key_fingerprint": vec![2_u8; 32],
                    "epoch": 4,
                },
            },
            "definition": {"id": "fixture", "revision": 1, "digest": "ab".repeat(32)},
            "config_revision": 5,
            "grant_revision": 2,
            "sharing_revision": 2,
            "node": node,
            "action": action,
        }))?)
    }

    fn access(rights: &[Right], sessions: &[&str]) -> TestResult<SessionAccess> {
        Ok(SessionAccess {
            rights: rights.to_vec(),
            scope: Scope::Selected {
                sessions: sessions
                    .iter()
                    .map(|session| id(session))
                    .collect::<TestResult<_>>()?,
            },
        })
    }

    /// Build a complete answer and tell whether it opened any session source.
    fn answered(
        host: &Host,
        access: Option<&SessionAccess>,
        request: &Request,
    ) -> TestResult<(Outcome, bool)> {
        let opened = Cell::new(false);
        let result = read(access, request, at(5000)?, || {
            opened.set(true);
            Ok(host.sessions())
        })?;
        let shown = access.filter(|_| served(request));
        let rights = reported(shown, request.grant_revision, Timestamp::MAX);
        let reply = reply(request, rights, at(5001)?, Timestamp::MAX, result)?;
        assert_eq!(reply.expires_at, at(5001 + ASSISTANT_REVIEW_SECS)?);
        Ok((reply.result, opened.get()))
    }

    fn every_action() -> TestResult<Vec<(Action, Option<Right>)>> {
        let s1 = id("s1")?;
        let change = AssistantSessionChange::Steer {
            session: s1.clone(),
            expected: 1,
            text: "Stop".into(),
        };
        Ok(vec![
            (Action::Inspect {}, None),
            (Action::List { offset: 0 }, Some(Right::ObserveMetadata)),
            (
                Action::History {
                    session: s1.clone(),
                    before: None,
                },
                Some(Right::ReadHistory),
            ),
            (
                Action::Follow {
                    session: s1.clone(),
                    after: 0,
                },
                Some(Right::Follow),
            ),
            (Action::Notices { offset: 0 }, Some(Right::ApprovalNotices)),
            (
                Action::Preview {
                    change: change.clone(),
                },
                Some(Right::Steer),
            ),
            (
                Action::Preview {
                    change: AssistantSessionChange::Cancel {
                        session: s1,
                        expected: 1,
                    },
                },
                Some(Right::Cancel),
            ),
            (
                Action::Apply {
                    change,
                    request_id: "steer-1".into(),
                    review: "cd".repeat(32),
                    review_until: at(5050)?,
                },
                Some(Right::Steer),
            ),
        ])
    }

    #[test]
    fn each_action_needs_exactly_its_own_right_before_anything_is_read() -> TestResult {
        const GRANTABLE: [Right; 4] = [
            Right::ObserveMetadata,
            Right::ReadHistory,
            Right::Follow,
            Right::ApprovalNotices,
        ];
        let host = Host::new()?;
        host.save("s1", HostedState::Idle, |_| {})?;
        for (action, needed) in every_action()? {
            let request = request(NODE, action)?;
            let mut accesses = vec![None];
            for right in GRANTABLE {
                accesses.push(Some(access(&[right], &["s1"])?));
            }
            for access in accesses {
                let allowed = needed.is_none_or(|right| {
                    access
                        .as_ref()
                        .is_some_and(|access| access.rights.contains(&right))
                });
                let (result, opened) = answered(&host, access.as_ref(), &request)?;
                assert_eq!(opened, allowed && needed.is_some());
                match result {
                    Outcome::NotGranted { right } => {
                        assert!(!allowed && Some(right) == needed);
                    }
                    Outcome::Rights {} => assert!(needed.is_none()),
                    _ => assert!(allowed),
                }
            }
        }

        // A named session outside the scope is not granted, whether it exists
        // or not.
        host.save("s2", HostedState::Idle, |_| {})?;
        let narrow = access(&GRANTABLE, &["s1"])?;
        for session in ["s2", "missing"] {
            let session = id(session)?;
            for action in [
                Action::History {
                    session: session.clone(),
                    before: None,
                },
                Action::Follow { session, after: 0 },
            ] {
                let answer = answered(&host, Some(&narrow), &request(NODE, action)?)?;
                assert!(matches!(answer, (Outcome::NotGranted { .. }, false)));
            }
        }
        Ok(())
    }

    #[test]
    fn another_node_is_unsupported_and_reports_no_right() -> TestResult {
        let host = Host::new()?;
        let access = access(&[Right::ObserveMetadata], &["s1"])?;
        for (action, _) in every_action()? {
            let answer = answered(&host, Some(&access), &request("laptop", action)?)?;
            assert!(matches!(answer, (Outcome::Unsupported {}, false)));
        }
        Ok(())
    }

    #[test]
    fn answers_stay_inside_the_scope_and_the_right_to_read() -> TestResult {
        let host = Host::new()?;
        for session in ["s1", "s2"] {
            host.save(session, HostedState::WaitingForApproval, |_| {})?;
            host.append(
                session,
                0,
                RecordKind::Item,
                text("user_message", "question"),
            )?;
        }
        let list = request(NODE, Action::List { offset: 0 })?;
        let follow = request(
            NODE,
            Action::Follow {
                session: id("s1")?,
                after: 0,
            },
        )?;
        let history = request(
            NODE,
            Action::History {
                session: id("s1")?,
                before: None,
            },
        )?;
        let notices = request(NODE, Action::Notices { offset: 0 })?;
        let all = access(
            &[
                Right::ObserveMetadata,
                Right::ReadHistory,
                Right::Follow,
                Right::ApprovalNotices,
            ],
            &["s1"],
        )?;
        let result = |access: &SessionAccess, request: &Request| -> TestResult<Outcome> {
            Ok(answered(&host, Some(access), request)?.0)
        };
        assert!(matches!(
            result(&all, &list)?,
            Outcome::Sessions { rows, .. } if rows.len() == 1 && rows[0].session == id("s1")?
        ));
        assert!(matches!(
            result(&all, &history)?,
            Outcome::History { rows, .. } if rows.len() == 1
        ));
        assert!(matches!(
            result(&all, &notices)?,
            Outcome::Notices { rows, .. } if rows.len() == 1
        ));
        assert!(matches!(
            result(&all, &follow)?,
            Outcome::Followed { rows, next: 1, state: Some(_), .. } if rows.len() == 1
        ));
        let state_only = access(&[Right::Follow], &["s1"])?;
        assert!(matches!(
            result(&state_only, &follow)?,
            Outcome::Followed { rows, next: 0, state: Some(_), .. } if rows.is_empty()
        ));

        // A covered session that is gone is missing, not empty.
        let gone = access(&[Right::ReadHistory], &["gone"])?;
        let request = request(
            NODE,
            Action::History {
                session: id("gone")?,
                before: None,
            },
        )?;
        assert!(result(&gone, &request).is_err());
        Ok(())
    }

    #[test]
    fn private_transcripts_are_where_the_gateway_writes_them() {
        assert_eq!(
            PRIVATE_SESSIONS,
            crate::session_serve_remote::SESSIONS_DIR_NAME
        );
    }
}
