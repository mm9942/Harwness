use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::time::{Duration, Instant};

use harw_dod_warden_proto::{FreezeReceipt, TimedFreezeStatus, WardenAction};
use harw_fsutil::{OpenMode, open_beneath, open_dir_at, open_dir_nofollow, same_file_at};
use harw_types::dod_audit::{
    DEFENSE_AUDIT_DIR, DEFENSE_AUDIT_FILE, DefenseAudit, DefenseOutcome, MAX_DEFENSE_AUDIT_BYTES,
    TimedHoldReadback,
};
use rustix::fs::{AtFlags, Mode, OFlags, fchmod, openat, renameat, unlinkat};

use self::log_gate::{LogGate, LogStep};

#[allow(
    dead_code,
    reason = "shared with harw-sentinel; not every binary uses every method"
)]
#[path = "../../harw-sentinel/src/log_gate.rs"]
mod log_gate;

const ACCOUNT: &str = "harw-escalator";
const MAX_RECOVERY_PER_PASS: usize = 4;
const RECOVERY_INTERVAL: Duration = Duration::from_secs(5);
const MAX_PASSWD_BYTES: u64 = 1024 * 1024;

/// Publish once while the installed Escalator journal is quiescent.
pub fn publish_quiescent() -> io::Result<()> {
    let installation = Installation::open()?;
    let state = open_dir_at(installation.state_parent.as_fd(), Path::new(ACCOUNT))?;
    let owner_lock = crate::journal::open_owner_lock(&state)?;
    AuditPublisher::attach(installation, &state, &owner_lock)?.publish_current()
}

/// Run a journal owner which reconciles exact Warden receipts and publishes audit.
/// This mode requires an existing installed journal. It accepts no commands.
pub fn reconcile_installed() -> io::Result<()> {
    let installation = Installation::open()?;
    let state = open_dir_at(installation.state_parent.as_fd(), Path::new(ACCOUNT))?;
    let owner_lock = crate::journal::open_owner_lock(&state)?;
    let mut publisher = AuditPublisher::attach(installation, &state, &owner_lock)?;
    let mut after = None;
    let mut audit_pending = true;
    // Limits only the lines; every pass retries the export.
    let mut export_log = LogGate::new();
    loop {
        audit_pending |= publisher.reconcile_pass(&mut after)?;
        if audit_pending {
            match publisher.publish_current() {
                Ok(()) => {
                    audit_pending = false;
                    if let Some(unlogged) = export_log.recovered() {
                        eprintln!(
                            "harw-escalator-audit: audit export available again ({unlogged} failures not logged)"
                        );
                    }
                }
                Err(error) => {
                    publisher.confirm_current()?;
                    match export_log.hit(Instant::now()) {
                        LogStep::First => {
                            eprintln!("harw-escalator-audit: audit export unavailable: {error}");
                        }
                        LogStep::Repeat(failures) => eprintln!(
                            "harw-escalator-audit: audit export unavailable ({failures} failures since the last line): {error}"
                        ),
                        LogStep::Quiet => {}
                    }
                }
            }
        }
        std::thread::sleep(RECOVERY_INTERVAL);
    }
}

/// Read-only audit publication for the installed Escalator journal owner.
///
/// Invoke publication from the owner thread after durable journal mutations
/// and startup recovery.
pub struct AuditPublisher<'owner> {
    installation: Installation,
    journal: crate::journal::Journal<'owner>,
    state: &'owner File,
}

impl<'owner> AuditPublisher<'owner> {
    /// Attach to the installed journal using the service's lock descriptor.
    /// Keep the existing owner lock alive throughout the session.
    pub fn attach_active_owner(state: &'owner File, owner_lock: &'owner File) -> io::Result<Self> {
        Self::attach(Installation::open()?, state, owner_lock)
    }

    fn attach(
        installation: Installation,
        state: &'owner File,
        owner_lock: &'owner File,
    ) -> io::Result<Self> {
        installation.confirm_paths(state)?;
        let journal = crate::journal::Journal::attach(state, owner_lock, installation.uid)?;
        Ok(Self {
            installation,
            journal,
            state,
        })
    }

    /// Publish the current durable journal. The private journal is only read.
    pub fn publish_current(&mut self) -> io::Result<()> {
        self.confirm_current()?;
        let initial_stamp = directory_stamp(self.state)?;
        let report = self.journal.snapshot()?;
        self.confirm_current()?;
        if directory_stamp(self.state)? != initial_stamp {
            return Err(io::Error::other(
                "Escalator journal changed during audit publication",
            ));
        }
        write_report(&self.installation.output, &report)
    }

    /// Reconcile one bounded page of the exact committed journal entries.
    /// Keep a per-owner cursor to let later entries progress when a receipt is unavailable.
    pub fn reconcile_pass(&mut self, after: &mut Option<String>) -> io::Result<bool> {
        self.reconcile_bounded(after, false)
    }

    /// Give the newest pending timer one slot and advance a rotating receipt
    /// cursor by at most one other query. The active service calls this only
    /// between reviews, holding the original exclusive journal lease.
    ///
    /// # Errors
    /// Returns an error on ownership, journal validation or durability failure.
    pub fn reconcile_active(&mut self, after: &mut Option<String>) -> io::Result<bool> {
        self.reconcile_bounded(after, true)
    }

    fn reconcile_bounded(&mut self, after: &mut Option<String>, active: bool) -> io::Result<bool> {
        self.confirm_current()?;
        let entries = self.journal.entries()?;
        let start = after.as_deref().map_or(0, |previous| {
            entries.partition_point(|(name, _)| name.as_str() <= previous)
        });
        let held = |entry: &crate::journal::Entry| {
            matches!(
                &entry.authorization.action,
                WardenAction::FreezeCgroup { .. }
            ) && !entry.hold_settled
                && matches!(
                    entry.outcome,
                    DefenseOutcome::ObservedFrozen | DefenseOutcome::RecordedExecution
                )
        };
        let newest = if active {
            entries
                .iter()
                .filter(|(_, entry)| held(entry))
                .max_by_key(|(_, entry)| entry.authorization.issued_at)
        } else {
            None
        };
        let mut changed = false;
        if let Some((name, entry)) = newest {
            changed = self.refresh(name, entry, true)?;
        }
        let mut considered = 0;
        for (name, entry) in entries.iter().skip(start) {
            *after = Some(name.clone());
            if newest.is_some_and(|(first, _)| first == name) {
                continue;
            }
            let has_hold = held(entry);
            if entry.outcome != DefenseOutcome::Unresolved && !has_hold {
                continue;
            }
            considered += 1;
            changed |= self.refresh(name, entry, has_hold)?;
            if active || considered >= MAX_RECOVERY_PER_PASS {
                return Ok(changed);
            }
        }
        *after = None;
        Ok(changed)
    }

    fn refresh(
        &self,
        name: &str,
        entry: &crate::journal::Entry,
        has_hold: bool,
    ) -> io::Result<bool> {
        let (outcome, settled) = self.reconciled(entry, has_hold);
        if outcome == entry.outcome && settled == entry.hold_settled {
            return Ok(false);
        }
        self.confirm_current()?;
        self.journal
            .record_reconciliation(name, entry, outcome, settled)?;
        Ok(true)
    }

    fn reconciled(&self, entry: &crate::journal::Entry, has_hold: bool) -> (DefenseOutcome, bool) {
        use crate::warden_receipts::{ReceiptResponse, WardenReceipts};
        let warden = || -> io::Result<WardenReceipts> {
            let uid = installed_uid(&self.installation.root, "harw-warden")?;
            if uid == 0 || uid == self.installation.uid {
                return Err(refused());
            }
            Ok(WardenReceipts { uid })
        };
        if entry.outcome == DefenseOutcome::Unresolved {
            let outcome = if !entry.submission_started {
                // In the deployed approval workflow signing is after this marker.
                DefenseOutcome::Denied
            } else {
                match warden().and_then(|peer| peer.receipt(entry.authorization.clone())) {
                    Ok(ReceiptResponse::Report(FreezeReceipt::Executed)) => {
                        DefenseOutcome::RecordedExecution
                    }
                    Ok(ReceiptResponse::Report(FreezeReceipt::Failed)) => {
                        DefenseOutcome::RecordedFailure
                    }
                    _ => DefenseOutcome::Unresolved,
                }
            };
            return (outcome, entry.hold_settled);
        }
        if !has_hold {
            return (entry.outcome, entry.hold_settled);
        }
        let status = warden().and_then(|peer| peer.timed_status(entry.authorization.clone()));
        // A separate expiring observation does not change the durable
        // receipt or delay reconciliation if publication is unavailable.
        let slot = TimedHoldReadback::slot(entry.record_digest());
        let output = &self.installation.output;
        if let Ok(ReceiptResponse::Report(TimedFreezeStatus::Active { thaw_at })) = &status {
            let sample = TimedHoldReadback {
                record_digest: entry.record_digest(),
                kernel_id: entry.authorization.target.kernel_id.get(),
                checked_unix: jiff::Timestamp::now().as_second(),
                thaw_at_unix: thaw_at.as_second(),
            };
            if let Ok(bytes) = serde_json::to_vec(&sample) {
                let _ = write_projection(output, &slot, ".hold.tmp", &bytes);
            }
        } else {
            let _ = unlinkat(output, slot.as_str(), AtFlags::empty());
        }
        let settled = matches!(
            status,
            Ok(ReceiptResponse::Report(
                TimedFreezeStatus::Released
                    | TimedFreezeStatus::Dropped
                    | TimedFreezeStatus::Settled
            ))
        );
        (entry.outcome, entry.hold_settled || settled)
    }

    fn confirm_current(&self) -> io::Result<()> {
        self.installation.confirm_paths(self.state)?;
        self.journal.confirm_owner()
    }
}

struct Installation {
    uid: u32,
    root: File,
    var: File,
    state_parent: File,
    run: File,
    output_parent: File,
    output: File,
}

impl Installation {
    fn open() -> io::Result<Self> {
        let root = File::from(open_dir_nofollow(Path::new("/"))?);
        check_root(&root)?;
        let uid = rustix::process::geteuid().as_raw();
        if uid == 0
            || uid != rustix::process::getuid().as_raw()
            || uid != installed_uid(&root, ACCOUNT)?
        {
            return Err(refused());
        }
        let var = root_dir(&root, "var")?;
        let state_parent = root_dir(&var, "lib")?;
        let run = root_dir(&root, "run")?;
        let output_parent = root_dir(&run, ACCOUNT)?;
        let output = open_dir_at(output_parent.as_fd(), output_leaf()?)?;
        Ok(Self {
            uid,
            root,
            var,
            state_parent,
            run,
            output_parent,
            output,
        })
    }

    fn confirm_paths(&self, state: &File) -> io::Result<()> {
        for dir in [
            &self.root,
            &self.var,
            &self.state_parent,
            &self.run,
            &self.output_parent,
        ] {
            check_root(dir)?;
        }
        let meta = self.output.metadata()?;
        if meta.uid() != self.uid
            || meta.mode() & 0o7777 != 0o2750
            || !same_file_at(self.root.as_fd(), Path::new("var"), &self.var)?
            || !same_file_at(self.var.as_fd(), Path::new("lib"), &self.state_parent)?
            || !same_file_at(self.state_parent.as_fd(), Path::new(ACCOUNT), state)?
            || !same_file_at(self.root.as_fd(), Path::new("run"), &self.run)?
            || !same_file_at(self.run.as_fd(), Path::new(ACCOUNT), &self.output_parent)?
            || !same_file_at(self.output_parent.as_fd(), output_leaf()?, &self.output)?
        {
            return Err(refused());
        }
        Ok(())
    }
}

fn output_leaf() -> io::Result<&'static Path> {
    let leaf = Path::new(DEFENSE_AUDIT_DIR)
        .file_name()
        .ok_or_else(refused)?;
    Ok(Path::new(leaf))
}

fn directory_stamp(file: &File) -> io::Result<(i64, i64)> {
    let metadata = file.metadata()?;
    Ok((metadata.ctime(), metadata.ctime_nsec()))
}

fn check_root(dir: &File) -> io::Result<()> {
    let meta = dir.metadata()?;
    if meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(refused());
    }
    Ok(())
}

fn root_dir(parent: &File, name: &str) -> io::Result<File> {
    let dir = open_dir_at(parent.as_fd(), Path::new(name))?;
    check_root(&dir)?;
    Ok(dir)
}

fn installed_uid(root: &File, account_name: &str) -> io::Result<u32> {
    let etc = root_dir(root, "etc")?;
    let name = Path::new("passwd");
    let file = open_beneath(etc.as_fd(), name, OpenMode::read_only())?;
    check_root(&file)?;
    let mut passwd = String::new();
    file.take(MAX_PASSWD_BYTES + 1)
        .read_to_string(&mut passwd)?;
    if passwd.len() as u64 > MAX_PASSWD_BYTES {
        return Err(refused());
    }
    let mut accounts = passwd.lines().filter_map(|line| {
        let (name, fields) = line.split_once(':')?;
        (name == account_name).then_some(fields)
    });
    let account = accounts.next().ok_or_else(refused)?;
    if accounts.next().is_some() {
        return Err(refused());
    }
    account
        .split(':')
        .nth(1)
        .and_then(|uid| uid.parse().ok())
        .ok_or_else(refused)
}

fn write_report(directory: &File, report: &DefenseAudit) -> io::Result<()> {
    let bytes = serde_json::to_vec(report)?;
    if !report.validate_at(report.written_unix) || bytes.len() as u64 > MAX_DEFENSE_AUDIT_BYTES {
        return Err(refused());
    }
    write_projection(directory, DEFENSE_AUDIT_FILE, ".outcomes.tmp", &bytes)
}

fn write_projection(directory: &File, name: &str, temporary: &str, bytes: &[u8]) -> io::Result<()> {
    match unlinkat(directory, temporary, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => (),
        Err(error) => return Err(error.into()),
    }
    let private = Mode::RUSR | Mode::WUSR;
    let mut file = File::from(openat(
        directory,
        temporary,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        private,
    )?);
    file.write_all(bytes)?;
    let dir = directory.metadata()?;
    let meta = file.metadata()?;
    if meta.uid() != dir.uid() || meta.gid() != dir.gid() || meta.nlink() != 1 {
        return Err(refused());
    }
    fchmod(&file, private | Mode::RGRP)?;
    file.sync_all()?;
    renameat(directory, temporary, directory, name)?;
    directory.sync_all()
}

fn refused() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Escalator audit installation refused",
    )
}
