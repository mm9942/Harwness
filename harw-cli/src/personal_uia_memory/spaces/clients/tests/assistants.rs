//! Remote management of shared spaces through the real enrollment, exact
//! preview proofs and the release check of both stores.

use harw_protocol::uia::{
    AssistantSharedMemoryAction as Shared, AssistantSharedMemoryPurpose as Purpose,
    AssistantSharedMemoryResult as View, AssistantSharedMemoryRight as WireRight,
};

use super::super::super::shared::{Command as SharedCommand, tests::Rig};
use super::*;

fn managed(view: bool) -> TestResult<Rig> {
    let rig = Rig::new(fixture()?)?;
    let mut action = policy(&rig.f, &["a"], view, false)?;
    if let Action::Clients(Command::Share { manage_shared, .. }) = &mut action {
        *manage_shared = true;
    }
    let shared = rig.f.change("shared", action, None)?;
    assert_eq!(shared["details"]["manage_shared"], true);
    Ok(rig)
}

fn send(rig: &Rig, action: Shared) -> TestResult<ResultView> {
    let sharing = visit(&rig.f, None, Request::Overview)?.sharing_revision;
    Ok(visit(&rig.f, Some(sharing), Request::Shared { action })?.result)
}

fn create(space: &str) -> Shared {
    Shared::Create {
        space: space.into(),
    }
}

fn preview(rig: &Rig) -> Shared {
    Shared::Preview {
        space: "family".into(),
        instance: rig.first.instance.instance_id.clone(),
        right: WireRight::Write,
        purpose: Purpose::Conversation,
        expires_at: None,
    }
}

fn grant(rig: &Rig, proof: ContentDigest) -> Shared {
    Shared::Grant {
        space: "family".into(),
        instance: rig.first.instance.instance_id.clone(),
        right: WireRight::Write,
        purpose: Purpose::Conversation,
        expires_at: None,
        proof,
    }
}

fn proof(rig: &Rig) -> TestResult<ContentDigest> {
    match send(rig, preview(rig))? {
        ResultView::Shared {
            result: View::Preview { proof, .. },
        } => Ok(proof),
        _ => Err("missing preview".into()),
    }
}

#[test]
fn shared_spaces_need_their_own_switch_and_text_needs_the_view_right() -> TestResult {
    let rig = Rig::new(fixture()?)?;
    let plain = rig
        .f
        .change("plain", policy(&rig.f, &["a"], true, true)?, None)?;
    assert!(plain["details"].get("manage_shared").is_none());
    assert!(send(&rig, Shared::Spaces).is_err());
    assert!(send(&rig, create("family")).is_err());
    assert_eq!(rig.state()?.revision, 0);

    let rig = managed(false)?;
    assert!(matches!(
        send(&rig, Shared::Spaces)?,
        ResultView::Shared {
            result: View::Spaces { revision: 0, rows, assistants }
        } if rows.is_empty() && assistants.len() == 2
    ));
    send(&rig, create("family"))?;
    let exact = proof(&rig)?;
    send(&rig, grant(&rig, exact))?;
    let save = || Shared::Save {
        space: "family".into(),
        fact: "heating".into(),
        expected: 0,
        text: DIRECT.into(),
    };
    assert!(matches!(
        send(&rig, save())?,
        ResultView::Changed {
            revision: 1,
            replay: false
        }
    ));
    assert!(matches!(
        send(&rig, save())?,
        ResultView::Changed {
            revision: 1,
            replay: true
        }
    ));
    let get = Shared::Get {
        space: "family".into(),
        fact: "heating".into(),
    };
    assert!(send(&rig, get.clone()).is_err());
    let mut wider = policy(&rig.f, &["a"], true, false)?;
    if let Action::Clients(Command::Share { manage_shared, .. }) = &mut wider {
        *manage_shared = true;
    }
    rig.f.change("wider", wider, None)?;
    assert!(matches!(
        send(&rig, get)?,
        ResultView::Shared { result: View::Record { text, .. } } if text == DIRECT
    ));
    Ok(())
}

#[test]
fn a_grant_needs_the_proof_of_the_current_preview() -> TestResult {
    let rig = managed(true)?;
    // A preview of a missing space creates neither a store nor a key.
    assert!(send(&rig, preview(&rig)).is_err());
    assert_eq!(rig.state()?.revision, 0);
    assert!(matches!(
        send(&rig, create("family"))?,
        ResultView::Changed { revision: 1, .. }
    ));
    let old = proof(&rig)?;
    send(&rig, create("garden"))?;
    for wrong in [old, ContentDigest::of(b"guess")] {
        assert!(matches!(
            send(&rig, grant(&rig, wrong))?,
            ResultView::Conflict {
                current_revision: None
            }
        ));
    }
    let state = rig.state()?;
    assert!(state.revision == 2 && state.instance_grants.is_empty());

    let exact = proof(&rig)?;
    for replayed in [false, true] {
        assert!(matches!(
            send(&rig, grant(&rig, exact))?,
            ResultView::Changed { revision: 3, replay } if replay == replayed
        ));
    }
    let revoke = |expected| Shared::Revoke {
        space: "family".into(),
        instance: rig.first.instance.instance_id.clone(),
        right: WireRight::Write,
        purpose: Purpose::Conversation,
        expected,
    };
    assert!(matches!(
        send(&rig, revoke(2))?,
        ResultView::Conflict {
            current_revision: Some(3)
        }
    ));
    send(&rig, revoke(3))?;
    assert!(rig.state()?.instance_grants.is_empty());
    // The receipt of the first grant can be read again but grants nothing.
    assert!(matches!(
        send(&rig, grant(&rig, exact))?,
        ResultView::Changed {
            revision: 3,
            replay: true
        }
    ));
    assert!(rig.state()?.instance_grants.is_empty());
    Ok(())
}

#[test]
fn a_change_of_the_shared_store_stops_a_prepared_reply() -> TestResult {
    let rig = managed(true)?;
    let c = rig.f.context(true);
    let req = request(
        &rig.f,
        None,
        Request::Shared {
            action: Shared::Spaces,
        },
    )?;
    let expiry = c.send.ok_or("grant")?.expires_at;
    let (reply, snapshot) = provider::review(&c, digest(c.record())?, expiry, &req, || Ok(()))?;
    rig.change(
        &rig.first,
        "create",
        SharedCommand::Create {
            space: "family".into(),
        },
        None,
    )?;
    let sent = Cell::new(false);
    assert!(
        provider::release(
            &c,
            &rig.f.namespace()?,
            &snapshot,
            reply.expires_at,
            || Ok(()),
            &mut || {
                sent.set(true);
                Ok(())
            }
        )
        .is_err()
    );
    assert!(!sent.get());
    Ok(())
}
