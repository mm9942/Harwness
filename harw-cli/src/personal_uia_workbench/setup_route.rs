//! Real encrypted owner snapshot and withdrawal while the socket waits.
use super::*;
use crate::personal_uia_workbench::setup::fixture as read;

#[test]
fn proposal_requires_its_own_exact_approval_and_remains_bound_to_the_grant() -> TestResult {
    use crate::personal_uia_workbench::{setup::Transfer, verify_setup_handoff};
    use harw_protocol::uia::AssistantSetupProposal;
    let root = tempfile::tempdir()?;
    let (owner, origin, other, expiry, _) = enroll(root.path())?;
    let source = ContentDigest::of(b"local home protection receipt");
    let proposal = AssistantSetupProposal::SelectUia {
        reference: ContentDigest::of(b"installed UIA change"),
        expires_at: Timestamp::from_second(Timestamp::now().as_second() + 180)?,
        replaces_selection: true,
        personal_context_on_next_start: false,
    };
    let transfer = Transfer(source, Some(proposal.clone()), false);
    let historical = setup_handoff(&owner.home, &origin, source, None, || true)?;
    let proof = setup_handoff(&owner.home, &origin, transfer.clone(), None, || true)?;
    let publish = |target: &Target, approval, live: bool| {
        setup_handoff(
            &owner.home,
            target,
            transfer.clone(),
            Some((approval, expiry)),
            || live,
        )
    };
    assert_ne!(proof, historical);
    assert!(read(&owner.home, &origin)?.handoff.is_none());
    assert!(publish(&origin, historical, true).is_err());
    assert!(publish(&other, proof, true).is_err());
    assert!(publish(&origin, proof, false).is_err());
    assert!(read(&owner.home, &origin)?.handoff.is_none());
    publish(&origin, proof, true)?;
    verify_setup_handoff(&owner.home, &origin, transfer.clone(), proof, expiry)?;
    let view = read(&owner.home, &origin)?;
    let note = view.handoff.ok_or("handoff")?;
    assert!(note.proposal == Some(proposal));
    let json = serde_json::to_string(&note)?;
    for denied in [
        source.to_string(),
        proof.to_string(),
        historical.to_string(),
    ] {
        assert!(!json.contains(&denied));
    }
    assert!(note.health.is_none());
    confirm(&owner, &other, &["enable"])?;
    let sibling = read(&owner.home, &other)?.handoff.ok_or("handoff")?;
    assert!(sibling.proposal.is_none());
    let live = read(&owner.home, &origin)?;
    confirm(&owner, &origin, &["disable"])?;
    assert!(live.witness.while_current(&mut || Ok(())).is_err());
    confirm(&owner, &origin, &["enable"])?;
    let renewed = read(&owner.home, &origin)?.handoff.ok_or("handoff")?;
    assert!(renewed.proposal.is_none());
    assert!(verify_setup_handoff(&owner.home, &origin, transfer.clone(), proof, expiry).is_err());
    Ok(())
}

#[test]
fn setup_route_rechecks_note_and_enrollment_before_releasing_any_private_bytes() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, other, expiry, _) = enroll(root.path())?;
    let source = ContentDigest::of(b"local bootstrap receipt");
    let fake = ContentDigest::of(b"fake");
    invoke(
        &owner,
        &origin,
        &["create", "--id", &format!("setup-{fake}")],
        crate::personal_uia_workbench::setup_summary(fake).as_bytes(),
    )?;
    assert!(read(&owner.home, &other).is_err());
    let empty = read(&owner.home, &origin)?;
    assert!(empty.handoff.is_none());
    let proof = setup_handoff(&owner.home, &origin, source, None, || true)?;
    let check = || {
        crate::personal_uia_workbench::verify_setup_handoff(
            &owner.home,
            &origin,
            source,
            proof,
            expiry,
        )
    };
    assert!(check().is_err());
    setup_handoff(&owner.home, &origin, source, Some((proof, expiry)), || true)?;
    check()?;
    let mut sends = 0;
    let mut send = || {
        sends += 1;
        Ok(())
    };
    assert!(empty.witness.while_current(&mut send).is_err());
    let projection = read(&owner.home, &origin)?;
    let handoff = projection.handoff.ok_or("handoff")?;
    assert!(handoff.health.is_none());
    let public = serde_json::to_string(&handoff)?;
    assert!(!public.contains(&source.to_string()) && !public.contains("Einrichtung"));
    projection.witness.while_current(&mut send)?;
    let call = |tail: &[&str]| invoke(&owner, &origin, tail, b"");
    call(&[
        "delete",
        "--id",
        &format!("setup-{source}"),
        "--revision",
        "1",
    ])?;
    assert!(check().is_err());
    assert!(projection.witness.while_current(&mut send).is_err());
    let after = read(&owner.home, &origin)?;
    assert!(after.handoff.is_none());
    let approval = call(&["disable"])?;
    let token = approval["confirmation"].as_str().ok_or("missing token")?;
    call(&["disable", "--confirm", token])?;
    assert!(after.witness.while_current(&mut send).is_err());
    assert!(read(&owner.home, &origin).is_err());
    assert_eq!(sends, 1);
    Ok(())
}
