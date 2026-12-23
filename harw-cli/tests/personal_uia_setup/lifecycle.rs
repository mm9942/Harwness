use super::*;

#[tokio::test]
async fn pause_and_retirement_fence_stale_grants_but_keep_revocation_available() -> TestResult {
    let temp = tempfile::tempdir()?;
    let home = &temp.path().join("home");
    let (socket, instance) = owner_phone(home).await?;
    let selection = ["--device", PHONE, "--instance", instance.as_str()];
    let action = |name| [&["lifecycle", name][..], &selection].concat();
    let grant = [&messaging_grant(&instance)[..], &["--until-revoked"]].concat();
    confirmed(home, &grant).await?;
    let renewal = uia(home, &grant).await?;
    let token = renewal["confirmation"].as_str().ok_or("renewal")?;
    let paused = confirmed(home, &action("pause")).await?;
    assert_eq!(paused["lifecycle"]["state"], "paused");
    refused(home, &grant, "not active").await?;
    let old = uia(home, &action("resume")).await?;
    assert_eq!(old["revision"], paused["revision"]);
    confirmed(home, &action("resume")).await?;
    refused(
        home,
        &[&grant[..], &["--confirm", token]].concat(),
        "Bestätigung ungültig",
    )
    .await?;
    confirmed(home, &action("pause")).await?;
    let replay = [
        &action("resume")[..],
        &["--confirm", old["confirmation"].as_str().ok_or("resume")?],
    ]
    .concat();
    refused(home, &replay, "Bestätigung ungültig").await?;
    confirmed(home, &action("retire")).await?;
    refused(home, &action("resume"), "transition").await?;
    let revoked = confirmed(home, &[&["revoke-personal"][..], &selection].concat()).await?;
    assert_eq!(revoked["grant_revision"], 2);
    let status = uia(home, &action("status")).await?;
    assert_eq!(status["lifecycle"]["state"], "retired");
    assert_eq!(status["runtime_verified"], false);
    socket.abort();
    Ok(())
}

#[tokio::test]
async fn moved_storage_requires_recipient_and_epoch_and_keeps_the_same_owner() -> TestResult {
    let temp = tempfile::tempdir()?;
    let source = &temp.path().join("source");
    let destination = &temp.path().join("destination");
    let create = ["lifecycle", "receiver", "--create"];
    for home in [source, destination] {
        fs::DirBuilder::new().mode(0o700).create(home)?;
    }
    let old = uia(source, &create).await?;
    let new = uia(destination, &create).await?;
    assert_ne!(old["receiver_id"], new["receiver_id"]);
    let (socket, instance) = owner_phone(source).await?;
    let selection = ["--device", PHONE, "--instance", instance.as_str()];
    let action = |name| [&["lifecycle", name][..], &selection].concat();
    confirmed(source, &action("pause")).await?;
    let recipient = new["receiver_id"].as_str().ok_or("receiver")?;
    let release = [&action("release")[..], &["--recipient", recipient]].concat();
    let released = confirmed(source, &release).await?;
    assert_eq!(released["lifecycle"]["recipient"], recipient);
    refused(source, &action("resume"), "transition").await?;
    refused(source, &action("accept"), "transition").await?;
    socket.abort();
    // Transfer one authoritative volume. The receiver's local secret and
    // AuthHub endpoint do not travel with the profile.
    fs::rename(source.join("profiles"), destination.join("profiles"))?;
    let socket = coordinator(destination, "")?;
    refused(destination, &action("accept"), "transition").await?;
    let profile = harw_home::profile_dir(destination, "default")?;
    let host = profile.join("session-host/remote/host");
    RecordStore::new(&host).next_epoch()?;
    let accepted = confirmed(destination, &action("accept")).await?;
    assert_eq!(accepted["lifecycle"]["state"], "paused");
    assert_eq!(accepted["host"], recipient);
    assert_eq!(accepted["coordinator"], released["coordinator"]);
    assert_eq!(accepted["minimum_epoch"], accepted["epoch"]);
    let active = confirmed(destination, &action("resume")).await?;
    assert_eq!(active["lifecycle"]["state"], "active");
    assert_eq!(active["instance_id"], instance);
    let grant = [&messaging_grant(&instance)[..], &["--until-revoked"]].concat();
    confirmed(destination, &grant).await?;
    fs::rename(
        destination.join(".personal-uia-receiver"),
        destination.join("missing"),
    )?;
    refused(destination, &grant, "nicht mehr aktiv").await?;
    socket.abort();
    Ok(())
}
