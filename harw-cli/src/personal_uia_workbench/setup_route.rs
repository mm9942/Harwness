//! Real encrypted owner snapshot and withdrawal while the socket waits.
use super::*;
use crate::personal_uia_workbench::setup::fixture as read;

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
