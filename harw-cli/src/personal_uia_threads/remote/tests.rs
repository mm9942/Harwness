//! The list desk on a real store. The host tests cover admission and carrier.

use std::cell::Cell;

use harw_protocol::uia::CoordinatorRef;
use harw_types::{DeviceId, NodeId};

use super::*;
use crate::{
    personal_uia_policy::tests::{EPOCH, TestResult, instance},
    personal_uia_provision::{STORE, open_private},
};

const KEY: [u8; 32] = [7; 32];

struct Fixture {
    _root: tempfile::TempDir,
    directory: File,
    catalog: PersonalUiaCatalog,
    record: PersonalUiaRecord,
    now: Timestamp,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let (root, remote, record) = instance()?;
        let path = remote.join(STORE);
        Ok(Self {
            directory: open_private(&path)?,
            catalog: PersonalUiaCatalog::open(&path.join("catalog"))?,
            _root: root,
            record,
            now: Timestamp::now(),
        })
    }

    fn until(&self) -> TestResult<Timestamp> {
        Ok(self
            .now
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))?)
    }

    fn desk(&self, name: &str, writable: bool) -> TestResult<Desk<'_>> {
        Ok(Desk {
            directory: &self.directory,
            catalog: &self.catalog,
            record: &self.record,
            device: device(&VerifiedUserMembership {
                user_id: self.record.instance.scope.user_id.clone(),
                tenant: self.record.instance.scope.tenant.clone(),
                device: DeviceId::try_from_str(name)?,
                node: NodeId::try_from_str("phone-node")?,
                key_fingerprint: [3; 32],
                issued_revision: 1,
            })?,
            binding: ContentDigest::of(name.as_bytes()),
            writable,
            key: &KEY,
            now: self.now,
            until: self.until()?,
        })
    }

    /// Every answer must also pass the check that the host and client make.
    fn reply(&self, desk: &Desk<'_>, action: &Action) -> TestResult<Reply> {
        let (result, threads) = desk.run(action, &|| true)?;
        let request = Request {
            instance: AssistantInstanceRef {
                key: self.record.instance.clone(),
                coordinator: CoordinatorRef {
                    epoch: EPOCH,
                    node: self.record.coordinator_node.clone(),
                    key_fingerprint: self.record.coordinator_key,
                },
            },
            definition: self.record.definition.clone(),
            config_revision: self.record.config_revision,
            grant_revision: NonZeroU64::MIN,
            action: action.clone(),
        };
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            revision: threads.revision,
            checked_at: desk.now,
            expires_at: desk.until,
            writable: desk.writable,
            result,
        };
        let bytes = serde_json::to_vec(&reply)?;
        assert!(bytes.len() <= MAX_REPLY_BYTES);
        reply.validate_for(&request).map_err(|_| "invalid reply")?;
        Ok(reply)
    }

    fn run(&self, action: &Action) -> TestResult<Outcome> {
        Ok(self.reply(&self.desk("phone", true)?, action)?.result)
    }

    fn reviewed(&self, change: &Change, id: &str) -> TestResult<Action> {
        let preview = Action::Preview {
            change: change.clone(),
        };
        let Outcome::Review {
            review,
            review_until,
        } = self.run(&preview)?
        else {
            return Err("expected a review".into());
        };
        Ok(Action::Apply {
            change: change.clone(),
            review,
            review_until,
            request_id: id.to_owned(),
        })
    }

    fn applied(&self, change: &Change, id: &str) -> TestResult<(AssistantThreadRow, bool)> {
        applied(self.run(&self.reviewed(change, id)?)?)
    }

    fn created(&self, name: &str) -> TestResult<AssistantThreadId> {
        let (row, _) = self.applied(&create(name), &name.replace(' ', "-"))?;
        row.thread.ok_or_else(|| "no thread".into())
    }

    fn threads(&self) -> TestResult<Threads> {
        Ok(storage::read(&self.directory, &self.record.instance)?)
    }
}

fn applied(outcome: Outcome) -> TestResult<(AssistantThreadRow, bool)> {
    match outcome {
        Outcome::Applied { row, replayed } => Ok((row, replayed)),
        _ => Err("expected a stored change".into()),
    }
}

fn create(name: &str) -> Change {
    Change::Create {
        name: name.to_owned(),
    }
}

fn archive(thread: &AssistantThreadId, expected: u64, archived: bool) -> Change {
    Change::SetArchived {
        thread: thread.clone(),
        expected,
        archived,
    }
}

fn rename(thread: &AssistantThreadId, expected: u64, name: &str) -> Change {
    Change::Rename {
        thread: thread.clone(),
        expected,
        name: name.to_owned(),
    }
}

fn list(archived: bool, offset: u16, expected: Option<u64>) -> Action {
    Action::List {
        archived,
        offset,
        expected,
    }
}

fn select(thread: Option<&AssistantThreadId>) -> Action {
    Action::Select {
        thread: thread.cloned(),
    }
}

fn reason(outcome: &Outcome) -> Option<Refusal> {
    match outcome {
        Outcome::Refused { reason } => Some(*reason),
        _ => None,
    }
}

#[test]
fn a_new_conversation_is_stored_once_and_found_again() -> TestResult {
    let fixture = Fixture::new()?;
    let apply = fixture.reviewed(&create("Reise"), "one")?;
    let (row, replayed) = applied(fixture.run(&apply)?)?;
    assert!(!replayed && row.revision == 1);
    let id = row.thread.clone().ok_or("no thread")?;
    let session = fixture
        .catalog
        .reserve_thread_session(&fixture.record, &ThreadId::from_str(id.as_str()))?;
    assert!(fixture.record.may_name_session(&session));

    // The same request finds its result, also after another change.
    fixture.applied(&rename(&id, 1, "Sommer"), "two")?;
    let (row, replayed) = applied(fixture.run(&apply)?)?;
    assert!(replayed && row.revision == 2 && row.thread == Some(id));
    assert_eq!(fixture.threads()?.revision, 2);
    let Action::Apply {
        review,
        review_until,
        ..
    } = apply
    else {
        return Err("expected a change".into());
    };
    let other = Action::Apply {
        change: create("Arbeit"),
        review,
        review_until,
        request_id: "one".into(),
    };
    assert!(fixture.run(&other).is_err());
    assert_eq!(fixture.threads()?.rows.len(), 1);
    Ok(())
}

#[test]
fn a_review_covers_one_device_one_change_one_state_and_its_time() -> TestResult {
    let fixture = Fixture::new()?;
    let apply = fixture.reviewed(&create("Reise"), "one")?;
    assert!(
        fixture
            .desk("tablet", true)?
            .run(&apply, &|| true)
            .is_err()
    );
    let mut late = fixture.desk("phone", true)?;
    late.now = fixture.until()?;
    assert!(late.run(&apply, &|| true).is_err());
    let Action::Apply {
        review,
        review_until,
        ..
    } = &apply
    else {
        return Err("expected a change".into());
    };
    let changed = Action::Apply {
        change: create("Arbeit"),
        review: review.clone(),
        review_until: *review_until,
        request_id: "one".into(),
    };
    assert!(fixture.run(&changed).is_err());
    // The right ends directly before the write.
    let calls = Cell::new(0);
    let desk = fixture.desk("phone", true)?;
    let ending = || {
        calls.set(calls.get() + 1);
        calls.get() < 2
    };
    assert!(desk.run(&apply, &ending).is_err());
    assert_eq!(fixture.threads()?.revision, 0);
    fixture.created("Arbeit")?;
    // The list has changed since the review.
    assert!(fixture.run(&apply).is_err());
    assert_eq!(fixture.threads()?.rows.len(), 1);
    Ok(())
}

#[test]
fn a_device_without_the_right_reads_and_cannot_write() -> TestResult {
    let fixture = Fixture::new()?;
    let id = fixture.created("Reise")?;
    let apply = fixture.reviewed(&create("Arbeit"), "two")?;
    let desk = fixture.desk("phone", false)?;
    let preview = Action::Preview {
        change: create("Arbeit"),
    };
    for action in [&preview, &apply, &select(Some(&id))] {
        assert!(matches!(
            fixture.reply(&desk, action)?.result,
            Outcome::Protected {}
        ));
    }
    let Outcome::View { rows, active, .. } = fixture.reply(&desk, &list(false, 0, None))?.result
    else {
        return Err("expected the list".into());
    };
    assert!(rows.len() == 2 && active.is_none());
    assert_eq!(fixture.threads()?.revision, 1);
    Ok(())
}

#[test]
fn pages_start_with_the_canonical_conversation_and_need_one_revision() -> TestResult {
    let fixture = Fixture::new()?;
    let Outcome::View {
        rows, next_offset, ..
    } = fixture.run(&list(false, 0, None))?
    else {
        return Err("expected the list".into());
    };
    assert!(rows.len() == 1 && rows[0].thread.is_none() && next_offset.is_none());
    for number in 0..MAX_NAMED {
        fixture.created(&format!("Thread {number}"))?;
    }
    assert_eq!(
        reason(&fixture.run(&Action::Preview {
            change: create("one more"),
        })?),
        Some(Refusal::TooMany)
    );
    let first = fixture.reply(&fixture.desk("phone", true)?, &list(false, 0, None))?;
    let revision = first.revision;
    let (mut names, mut outcome) = (Vec::new(), first.result);
    let mut pages = 0;
    loop {
        let Outcome::View {
            rows, next_offset, ..
        } = outcome
        else {
            return Err("expected a page".into());
        };
        pages += 1;
        names.extend(rows.into_iter().map(|row| row.name));
        let Some(offset) = next_offset else { break };
        outcome = fixture.run(&list(false, offset, Some(revision)))?;
    }
    assert_eq!((pages, names.len()), (3, MAX_NAMED + 1));
    assert!(names[0].is_none() && names[1..].iter().all(Option::is_some));
    assert_eq!(names[MAX_NAMED].as_deref(), Some("Thread 63"));
    // An empty later page is a valid answer.
    let Outcome::View { rows, .. } = fixture.run(&list(false, 200, Some(revision)))? else {
        return Err("expected a page".into());
    };
    assert!(rows.is_empty());
    assert!(matches!(
        fixture.run(&list(false, 32, Some(revision - 1)))?,
        Outcome::Conflict {}
    ));
    Ok(())
}

#[test]
fn archiving_hides_a_conversation_and_deletes_nothing() -> TestResult {
    let fixture = Fixture::new()?;
    let id = fixture.created("Reise")?;
    fixture.run(&select(Some(&id)))?;
    let shown = |archived: bool| -> TestResult<(usize, bool)> {
        match fixture.run(&list(archived, 0, None))? {
            Outcome::View { rows, active, .. } => Ok((rows.len(), active.is_some())),
            _ => Err("expected the list".into()),
        }
    };
    assert_eq!(shown(false)?, (2, true));
    fixture.applied(&archive(&id, 1, true), "archive")?;
    assert_eq!((shown(false)?, shown(true)?), ((1, false), (2, false)));
    let preview = |change: Change| fixture.run(&Action::Preview { change });
    assert_eq!(
        reason(&preview(rename(&id, 2, "Sommer"))?),
        Some(Refusal::Archived)
    );
    assert_eq!(
        reason(&fixture.run(&select(Some(&id)))?),
        Some(Refusal::Archived)
    );
    for conflict in [archive(&id, 2, true), archive(&id, 1, false)] {
        assert!(matches!(preview(conflict)?, Outcome::Conflict {}));
    }
    let unknown = AssistantThreadId::parse("thread-unknown").map_err(|_| "thread")?;
    for change in [rename(&unknown, 1, "Sommer"), archive(&unknown, 1, true)] {
        assert_eq!(reason(&preview(change)?), Some(Refusal::Unknown));
    }
    let (row, _) = fixture.applied(&archive(&id, 2, false), "restore")?;
    assert!(!row.archived && row.name.as_deref() == Some("Reise"));
    assert_eq!(shown(false)?, (2, true));
    Ok(())
}

#[test]
fn a_selection_belongs_to_one_device_and_changes_no_revision() -> TestResult {
    let fixture = Fixture::new()?;
    let id = fixture.created("Reise")?;
    let before = fixture.threads()?;
    // An unchanged selection writes nothing, so a lost right does not matter.
    let phone = fixture.desk("phone", true)?;
    assert!(phone.run(&select(None), &|| false).is_ok());
    assert!(fixture.threads()? == before);
    assert!(phone.run(&select(Some(&id)), &|| false).is_err());
    for _ in 0..2 {
        assert!(matches!(
            fixture.run(&select(Some(&id)))?,
            Outcome::Selected { thread } if thread.as_ref() == Some(&id)
        ));
    }
    let stored = fixture.threads()?;
    assert_eq!(stored.revision, before.revision);
    assert!(stored.active(phone.device) == Some(&id));
    assert!(stored.active(fixture.desk("tablet", true)?.device).is_none());
    fixture.run(&select(None))?;
    assert!(fixture.threads()? == before);
    Ok(())
}
