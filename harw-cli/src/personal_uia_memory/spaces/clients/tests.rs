//! Use the same sealed store and preview/confirm path as the CLI. Only the
//! already authenticated connection and granted catalog are synthetic.

mod assistants;
mod candidates;
mod conversation;
mod grants;
mod projects;
mod releases;
mod settings;

use std::{cell::Cell, error::Error};

use harw_protocol::uia::{AssistantInstanceRef, CoordinatorRef};

use super::super::tests::{Fixture, write};
use super::*;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
const DIRECT: &str = "The preferred color is blue.";
const HIDDEN: &str = "The other color is violet.";

fn fixture() -> TestResult<Fixture> {
    prepared(Fixture::new(Mode::Hosted)?)
}

fn prepared(f: Fixture) -> TestResult<Fixture> {
    f.create("a")?;
    f.select(&["a"], "a", 0)?;
    f.allow("write-a", Right::Write, "a")?;
    f.change("create-label", write("a", 0, None), Some(DIRECT))?;
    f.allow("read-a", Right::Read, "a")?;
    Ok(f)
}

fn policy(f: &Fixture, spaces: &[&str], view: bool, change: bool) -> TestResult<Action> {
    let expiry = f.context(true).send.ok_or("grant")?.expires_at;
    Ok(Action::Clients(Command::Share {
        spaces: spaces.iter().map(|name| (*name).to_owned()).collect(),
        project_records: vec![],
        expires_at: Some(expiry.to_string()),
        view,
        save: change,
        forget: change,
        select: change,
        revoke: change,
        manage_shared: false,
        grant: false,
    }))
}

fn ending(mut action: Action, end: Option<Timestamp>) -> Action {
    if let Action::Clients(Command::Share { expires_at, .. }) = &mut action {
        *expires_at = end.map(|time| time.to_string());
    }
    action
}

fn request(
    f: &Fixture,
    sharing_revision: Option<NonZeroU64>,
    action: Request,
) -> TestResult<AssistantMemoryRequest> {
    let c = f.context(true);
    Ok(AssistantMemoryRequest {
        instance: AssistantInstanceRef {
            key: c.record().instance.clone(),
            coordinator: CoordinatorRef {
                node: c.record().coordinator_node.clone(),
                key_fingerprint: c.record().coordinator_key,
                epoch: c.source_epoch.ok_or("epoch")?,
            },
        },
        grant_revision: c.send.ok_or("grant")?.revision,
        definition: c.record().definition.clone(),
        config_revision: c.record().config_revision,
        sharing_revision,
        action,
    })
}

fn visit(
    f: &Fixture,
    sharing: Option<NonZeroU64>,
    action: Request,
) -> TestResult<AssistantMemoryReply> {
    let c = f.context(true);
    let req = request(f, sharing, action)?;
    let (reply, snapshot) = provider::review(
        &c,
        digest(c.record())?,
        c.send.ok_or("grant")?.expires_at,
        &req,
        || Ok(()),
    )?;
    let ns = f.namespace()?;
    provider::release(&c, &ns, &snapshot, reply.expires_at, || Ok(()), &mut || {
        assert!(store::Store::existing(c.instance, &ns, true).is_err());
        Ok(())
    })?;
    Ok(reply)
}

fn get() -> Request {
    Request::Get {
        space: "a".into(),
        fact: "label".into(),
    }
}

fn search() -> Request {
    Request::Search {
        query: String::new(),
        offset: 0,
    }
}

#[test]
fn metadata_only_enrollment_cannot_open_an_exact_fact_or_infer_it_in_search() -> TestResult {
    let f = fixture()?;
    assert!(visit(&f, None, Request::Overview).is_err());
    assert!(
        f.prepare(policy(&f, &["a", "a"], true, false)?, None)
            .is_err()
    );
    f.change("metadata", policy(&f, &["a"], false, false)?, None)?;
    let reply = visit(&f, None, search())?;
    assert!(!serde_json::to_string(&reply)?.contains(DIRECT));
    let sharing = Some(reply.sharing_revision);
    assert!(!reply.writable);
    assert!(
        matches!(reply.result,ResultView::Records{rows,..} if rows.len()==1 && !rows[0].can_save)
    );
    let probe = Request::Search {
        query: "blue".into(),
        offset: 0,
    };
    assert!(
        matches!(visit(&f,sharing,probe)?.result,ResultView::Records{rows,..} if rows.is_empty())
    );
    assert!(visit(&f, sharing, get()).is_err());
    assert!(
        visit(
            &f,
            sharing,
            Request::Forget {
                space: "a".into(),
                fact: "label".into(),
                expected: 1
            }
        )
        .is_err()
    );
    f.change("contents", policy(&f, &["a"], true, false)?, None)?;
    assert!(visit(&f, sharing, get()).is_err());
    let latest = Some(visit(&f, None, Request::Overview)?.sharing_revision);
    assert!(matches!(visit(&f,latest,get())?.result,ResultView::Record{ text,.. } if text==DIRECT));
    Ok(())
}

#[test]
fn hidden_selection_and_derived_facts_cannot_be_exposed_or_overwritten() -> TestResult {
    let f = fixture()?;
    f.create("c")?;
    f.select(&["a", "c"], "c", 1)?;
    f.allow("write-c", Right::Write, "c")?;
    f.allow("derive-c", Right::Derive, "a")?;
    f.change("derived", write("c", 0, Some("a:label")), Some(HIDDEN))?;
    f.allow("read-c", Right::Read, "c")?;
    f.change("only-c", policy(&f, &["c"], true, true)?, None)?;
    let overview = visit(&f, None, Request::Overview)?;
    let sharing = Some(overview.sharing_revision);
    assert!(
        matches!(overview.result,ResultView::Overview{read,can_select:false,..} if read==["c"])
    );
    assert!(
        visit(
            &f,
            sharing,
            Request::Select {
                read: vec!["c".into()],
                write: None,
                expected: 2
            }
        )
        .is_err()
    );
    assert!(visit(&f, sharing, get()).is_err());
    assert!(
        matches!(visit(&f,sharing,search())?.result,ResultView::Records{rows,..} if rows.is_empty())
    );
    assert!(
        visit(
            &f,
            sharing,
            Request::Save {
                space: "c".into(),
                fact: "label".into(),
                text: "overwrite".into(),
                expected: 1
            }
        )
        .is_err()
    );
    f.change("a-and-c", policy(&f, &["a", "c"], true, true)?, None)?;
    let latest = Some(visit(&f, None, Request::Overview)?.sharing_revision);
    let selection = Request::Select {
        read: vec!["a".into()],
        write: Some("a".into()),
        expected: 2,
    };
    assert!(matches!(
        visit(&f, latest, selection)?.result,
        ResultView::Changed {
            revision: 3,
            replay: false
        }
    ));
    Ok(())
}

#[test]
fn edits_are_cas_deduplicated_and_checked_for_attachment_at_publication() -> TestResult {
    let f = fixture()?;
    f.change("edit", policy(&f, &["a"], false, true)?, None)?;
    let reply = visit(&f, None, search())?;
    let sharing = Some(reply.sharing_revision);
    assert!(matches!(reply.result,ResultView::Records{rows,..} if rows[0].can_save));
    let save = |expected| Request::Save {
        space: "a".into(),
        fact: "label".into(),
        expected,
        text: "The new color is red.".into(),
    };
    assert!(matches!(
        visit(&f, sharing, save(3))?.result,
        ResultView::Conflict {
            current_revision: Some(1)
        }
    ));
    let c = f.context(true);
    let req = request(&f, sharing, save(1))?;
    let first = Cell::new(true);
    let before = f.state()?.revision;
    assert!(
        provider::review(
            &c,
            digest(c.record())?,
            c.send.ok_or("grant")?.expires_at,
            &req,
            || {
                if first.replace(false) {
                    Ok(())
                } else {
                    Err(HostError::Revoked)
                }
            }
        )
        .is_err()
    );
    assert_eq!(f.state()?.revision, before);
    assert!(matches!(
        visit(&f, sharing, save(1))?.result,
        ResultView::Changed {
            revision: 2,
            replay: false
        }
    ));
    assert!(matches!(
        visit(&f, sharing, save(1))?.result,
        ResultView::Changed {
            revision: 2,
            replay: true
        }
    ));
    assert_eq!(f.state()?.revision, before + 1);
    // Edits retire all grants on the previous revision. A fresh read grant
    // must be issued locally, even for the same client that made the edit.
    assert!(
        matches!(visit(&f,sharing,search())?.result,ResultView::Records{rows,..} if rows.is_empty())
    );
    f.allow("read-new", Right::Read, "a")?;
    let forget = || Request::Forget {
        space: "a".into(),
        fact: "label".into(),
        expected: 2,
    };
    assert!(matches!(
        visit(&f, sharing, forget())?.result,
        ResultView::Changed {
            revision: 3,
            replay: false
        }
    ));
    assert!(matches!(
        visit(&f, sharing, forget())?.result,
        ResultView::Changed {
            revision: 3,
            replay: true
        }
    ));
    assert!(visit(&f, sharing, save(0)).is_err());
    Ok(())
}

#[test]
fn device_binding_lease_and_changed_grant_block_old_replies_and_late_revokes() -> TestResult {
    let f = fixture()?;
    f.change("client", policy(&f, &["a"], true, true)?, None)?;
    let sharing = Some(visit(&f, None, Request::Overview)?.sharing_revision);
    let c = f.context(true);
    let expiry = c.send.ok_or("grant")?.expires_at;
    let req = request(&f, sharing, get())?;
    let binding = digest(c.record())?;
    assert!(
        provider::review(
            &c,
            ContentDigest::of(b"other profile"),
            expiry,
            &req,
            || Ok(())
        )
        .is_err()
    );
    let mut stale = req.clone();
    stale.instance.coordinator.epoch = NonZeroU64::new(2).ok_or("epoch")?;
    assert!(provider::review(&c, binding, expiry, &stale, || Ok(())).is_err());
    stale = req.clone();
    stale.grant_revision = NonZeroU64::new(2).ok_or("grant")?;
    assert!(provider::review(&c, binding, expiry, &stale, || Ok(())).is_err());
    let (reply, snapshot) = provider::review(&c, binding, expiry, &req, || Ok(()))?;
    let ResultView::Record { row, .. } = reply.result else {
        return Err("missing fact".into());
    };
    f.allow("read-again", Right::Read, "a")?;
    let sent = Cell::new(false);
    assert!(
        provider::release(
            &c,
            &f.namespace()?,
            &snapshot,
            expiry,
            || Ok(()),
            &mut || {
                sent.set(true);
                Ok(())
            }
        )
        .is_err()
    );
    assert!(!sent.get());
    let revoke = |expected| Request::Revoke {
        space: "a".into(),
        fact: "label".into(),
        right: AssistantMemoryRight::Read,
        expected,
    };
    let ResultView::Conflict {
        current_revision: Some(latest),
    } = visit(&f, sharing, revoke(row.read_revision))?.result
    else {
        return Err("stale revoke".into());
    };
    assert!(matches!(
        visit(&f, sharing, revoke(latest))?.result,
        ResultView::Changed { replay: false, .. }
    ));
    assert!(visit(&f, sharing, get()).is_err());
    f.change("end", Action::Clients(Command::Revoke), None)?;
    assert!(visit(&f, None, search()).is_err());
    assert!(visit(&f, sharing, revoke(latest)).is_err());
    Ok(())
}

#[test]
fn an_undated_share_ends_with_the_device_grant_and_every_reply_ends_within_a_day() -> TestResult {
    let day = jiff::SignedDuration::from_secs(24 * 60 * 60);
    let f = prepared(Fixture::until_revoked(Mode::Hosted)?)?;
    let share = || policy(&f, &["a"], true, false);
    let applied = f.change("undated", ending(share()?, None), None)?;
    assert!(applied["details"]["expires_at"].is_null());
    assert_eq!(applied["details"]["until_revoked"], true);
    let overview = visit(&f, None, Request::Overview)?;
    let read = visit(&f, Some(overview.sharing_revision), get())?;
    for reply in [overview, read] {
        assert!(reply.expires_at <= reply.checked_at.checked_add(day)?);
    }

    // The device is the recipient, so its own grant is the only limit.
    let later = Timestamp::now().checked_add(day)?.checked_add(day)?;
    assert!(f.prepare(ending(share()?, Some(later)), None).is_ok());
    assert!(
        f.prepare(ending(share()?, Some(Timestamp::UNIX_EPOCH)), None)
            .is_err()
    );
    let timed = fixture()?;
    let send = timed.context(true).send.ok_or("grant")?.expires_at;
    let applied = timed.change(
        "undated",
        ending(policy(&timed, &["a"], true, false)?, None),
        None,
    )?;
    assert_eq!(applied["details"]["expires_at"], send.to_string());
    let beyond = ending(policy(&timed, &["a"], true, false)?, Some(later));
    assert!(timed.prepare(beyond, None).is_err());
    Ok(())
}

#[test]
fn a_share_of_an_earlier_coordinator_epoch_makes_room_for_the_next_one() -> TestResult {
    let f = prepared(Fixture::until_revoked(Mode::Hosted)?)?;
    let share = || Ok::<_, Box<dyn Error>>(ending(policy(&f, &["a"], true, false)?, None));
    f.change("undated", share()?, None)?;
    let share = share()?;
    let mut state = f.state()?;
    let context = f.context(true);
    let mut member = context.holder().clone();
    member.device = DeviceId::try_from_str("other-device")?;
    let identity = Identity::from_member(&member);
    let slot = identity.slot()?;
    let mut row = state
        .clients
        .get(&context.identity.slot()?)
        .cloned()
        .ok_or("share")?;
    row.identity = identity;
    state.clients.insert(slot.clone(), row);
    let Action::Clients(command) = &share else {
        return Err("wrong command".into());
    };
    let next = NonZeroU64::new(state.revision + 1).ok_or("revision")?;
    let binding = digest(context.record())?;
    state.change_clients(&context, command, next, binding, &[])?;
    assert!(state.clients.contains_key(&slot));
    let restarted = Context {
        source_epoch: NonZeroU64::new(2),
        ..f.context(true)
    };
    state.change_clients(&restarted, command, next, binding, &[])?;
    assert!(!state.clients.contains_key(&slot));
    assert_eq!(state.clients.len(), 1);
    Ok(())
}
