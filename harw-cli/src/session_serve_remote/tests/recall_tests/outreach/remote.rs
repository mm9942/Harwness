//! Hold a real model dispatch while a second foreground visit changes policy.
//! This exercises the same mounted directory and grant guards as a remote review.

use super::*;
use crate::{personal_uia_grant::Target, personal_uia_outreach::remote_fixture};
use harw_protocol::uia::{
    AssistantOutreachAction as Action, AssistantOutreachChange as Change,
    AssistantOutreachReply as Reply, AssistantOutreachResult as Outcome,
};

async fn release(home: &Path, device: &str, access: &str, watch: bool) -> TestResult {
    let mut args = vec!["share", "--access", access];
    if watch {
        args.push("--allow-watch");
    }
    let review = command(home, device, &args).await?;
    let token = review["confirmation"]
        .as_str()
        .ok_or("no local release review")?;
    args.extend(["--confirm", token]);
    if access == "restrict" {
        assert!(command(home, PEER, &args).await.is_err());
    }
    assert_eq!(command(home, device, &args).await?["state"], "applied");
    Ok(())
}

fn confirm(home: &Path, target: &Target, view: &Reply, change: Change) -> TestResult<Action> {
    let expected = view.policy_revision;
    let (review, guard) = remote_fixture(
        home,
        target,
        Some(view.sharing_revision),
        Action::Preview {
            expected,
            change: change.clone(),
        },
        &|| true,
    )?;
    guard.while_current(&mut || Ok(()))?;
    let Outcome::Review {
        review,
        review_until,
    } = review.result
    else {
        return Err("no remote review".into());
    };
    Ok(Action::Apply {
        expected,
        change,
        review,
        review_until,
    })
}

pub(super) async fn restrict(home: &Path) -> TestResult {
    let phone = Target::open(home, &DeviceId::try_from_str(PHONE)?, Some(INSTANCE)).await?;
    let peer = Target::open(home, &DeviceId::try_from_str(PEER)?, Some(INSTANCE)).await?;
    let inspect = |target: &Target| remote_fixture(home, target, None, Action::Inspect, &|| true);
    assert!(inspect(&phone).is_err());
    release(home, PHONE, "restrict", true).await?;
    assert!(inspect(&peer).is_err());
    release(home, PEER, "read", false).await?;
    let (first, guard) = inspect(&phone)?;
    let (sibling, prior) = inspect(&peer)?;
    guard.while_current(&mut || Ok(()))?;
    prior.while_current(&mut || Ok(()))?;
    let wire = serde_json::to_string(&first)?;
    for private in [
        REMEMBERED,
        "sketch",
        "ideas",
        "processor",
        persona::PERSONA_NAME,
    ] {
        assert!(!wire.contains(private));
    }
    assert!(first.writable && !sibling.writable);
    let Outcome::View {
        watching: false,
        can_watch: true,
        contacts,
        ..
    } = &first.result
    else {
        return Err("unexpected first release".into());
    };
    assert_eq!(contacts.len(), 1);
    let Outcome::View {
        watching: false,
        can_watch: false,
        contacts: others,
        ..
    } = &sibling.result
    else {
        return Err("unexpected read-only release".into());
    };
    assert_eq!(others.len(), 1);
    assert_ne!(contacts[0].id, others[0].id);
    assert!(confirm(home, &peer, &sibling, Change::Stop).is_err());
    let watch = confirm(home, &phone, &first, Change::Watch { enabled: true })?;
    let revision = Some(first.sharing_revision);
    // Loss of the requesting stream just before rename must leave no change.
    let attached = std::cell::Cell::new(true);
    assert!(
        remote_fixture(home, &phone, revision, watch.clone(), &|| attached
            .replace(false))
        .is_err()
    );
    guard.while_current(&mut || Ok(()))?;
    let (applied, _) = remote_fixture(home, &phone, revision, watch.clone(), &|| true)?;
    assert!(matches!(applied.result, Outcome::Applied { .. }));
    assert!(prior.while_current(&mut || Ok(())).is_err());
    let (replay, _) = remote_fixture(home, &phone, revision, watch, &|| true)?;
    assert!(matches!(replay.result, Outcome::Conflict));
    let (current, _) = inspect(&phone)?;
    assert!(matches!(
        current.result,
        Outcome::View { watching: true, .. }
    ));
    assert!(matches!(
        inspect(&peer)?.0.result,
        Outcome::View {
            watching: false,
            ..
        }
    ));

    // Restricting the window invalidates this in-flight response. Neither
    // device may substitute its own source or re-open the opportunity.
    let row = &contacts[0];
    let quiet = confirm(
        home,
        &phone,
        &current,
        Change::QuietHours {
            id: row.id.clone(),
            from_minute: (row.from_minute + 1380) % 1440,
            until_minute: row.until_minute,
        },
    )?;
    let (applied, _) = remote_fixture(home, &phone, revision, quiet, &|| true)?;
    assert!(matches!(applied.result, Outcome::Applied { .. }));
    let (after, last) = inspect(&phone)?;
    assert!(matches!(after.result,Outcome::View{contacts,..} if contacts.is_empty()));
    release(home, PHONE, "off", false).await?;
    assert!(last.while_current(&mut || Ok(())).is_err());
    assert!(inspect(&phone).is_err());
    assert!(inspect(&peer).is_ok());
    Ok(())
}
