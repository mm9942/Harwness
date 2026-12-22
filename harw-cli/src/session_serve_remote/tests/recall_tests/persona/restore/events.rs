//! Exercise the roster seen by scheduled work and assigned incident reads.
//! Both must follow the durable writer and current catalog, including edits
//! that occur between the original ingress mount and its first timer tick.

use harw_session_host::uia_catalog::LifecycleChange;

use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_work_follows_custody_and_shutdown_without_rebinding() -> TestResult {
    Box::pin(run_gateway_fixture(Exercise::EventRoster)).await
}

pub(super) async fn exercise(
    gateway: Gateway,
    remote: &Path,
    first: &PersonalUiaRecord,
    second: &PersonalUiaRecord,
) -> TestResult {
    let mount = gateway.services.events.ok_or("event drivers not mounted")?;
    let host = Arc::new(gateway.host);
    let epoch = NonZeroU64::new(host.epoch()).ok_or("missing gateway epoch")?;
    let active = || mount.active(&host);
    let both = active()?;
    assert_eq!(both.len(), 2);
    assert!(both.iter().all(|i| i.coordinator.epoch == epoch));

    let root = remote.join(STORE);
    let catalog = PersonalUiaCatalog::open(&root.join("catalog"))?;
    let paused = catalog.change_lifecycle(first, LifecycleChange::Pause, epoch, None)?;
    let remaining = active()?;
    assert_eq!(remaining.len(), 1);
    assert!(remaining[0].key == second.instance);
    let resumed = catalog.change_lifecycle(&paused, LifecycleChange::Resume, epoch, None)?;
    assert!(active()? == both);

    // Replacing an independent storage slot must never attach its timer
    // to the replacement directory, even with an unchanged catalog entry.
    let roster = load_profile(&open_private(remote)?)?;
    let slot = roster.slot(&second.instance).ok_or("sibling missing")?;
    let original = root.join(slot.relative_root(&second.instance)?);
    let moved = root.join("displaced-instance");
    fs::rename(&original, &moved)?;
    private_dir(&original)?;
    let remaining = active()?;
    assert_eq!(remaining.len(), 1);
    assert!(remaining[0].key == first.instance);
    fs::rename(&moved, &original)?;
    assert!(active()? == both);

    // Move the entire subtree while preserving all child inodes. An old
    // ingress must still refuse a different remote policy directory.
    let displaced = remote.with_file_name("original-remote");
    fs::rename(remote, &displaced)?;
    private_dir(remote)?;
    move_entries(&displaced, remote)?;
    assert!(active().is_err());
    move_entries(remote, &displaced)?;
    fs::rename(&displaced, remote)?;
    assert!(active()? == both);

    let paused = catalog.change_lifecycle(&resumed, LifecycleChange::Pause, epoch, None)?;
    catalog.change_lifecycle(&paused, LifecycleChange::Retire, epoch, None)?;
    assert_eq!(active()?.len(), 1);
    let later = RecordStore::new(&remote.join("host")).next_epoch()?;
    assert!(later > epoch.get());
    assert!(active().is_err());

    // A shutdown before the first tick joins both consumers promptly.
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let listener = tokio::spawn(std::future::pending::<()>());
    let drivers = mount.start(host, receiver, listener.abort_handle());
    stop.send_replace(true);
    tokio::time::timeout(std::time::Duration::from_secs(3), drivers.join()).await?;
    listener.abort();
    assert!(listener.await.is_err_and(|e| e.is_cancelled()));
    Ok(())
}

fn move_entries(from: &Path, to: &Path) -> TestResult {
    let names = fs::read_dir(from)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<Vec<_>, _>>()?;
    for name in names {
        fs::rename(from.join(&name), to.join(name))?;
    }
    Ok(())
}
