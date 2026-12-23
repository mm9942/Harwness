//! An in-process test gateway cannot re-exec the Rust test harness as harw.
//! Replace only the final spawn, after the normal launch reservation.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{Mutex, MutexGuard, mpsc},
    time::Duration,
};

use harw_job_runtime::detached::{LOCAL_CYCLE_TICKET, detach_command};
use harw_types::{ContentDigest, WorkId};
use tokio::{process::Child, sync::watch};

// The gateway runs on another thread. Only an explicitly registered temporary
// home may use the local executable, even if the whole test suite inherited it.
static SLOTS: Mutex<BTreeMap<PathBuf, Slot>> = Mutex::new(BTreeMap::new());

fn slots() -> MutexGuard<'static, BTreeMap<PathBuf, Slot>> {
    SLOTS.lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn fixture_enabled(home: &Path) -> bool {
    home.canonicalize()
        .is_ok_and(|home| slots().contains_key(&home))
}

#[derive(Clone, Copy)]
enum Stage {
    Pending,
    Spawned,
    Released,
    Failed(io::ErrorKind),
}

struct Slot {
    binary: PathBuf,
    profile: String,
    workspace: PathBuf,
    work: WorkId,
    calls: usize,
    stage: watch::Sender<Stage>,
    hold: Option<mpsc::Receiver<()>>,
    child: Option<Child>,
}

pub(crate) struct Fixture {
    home: PathBuf,
    stage: watch::Receiver<Stage>,
}

impl Fixture {
    pub(crate) fn install(home: &Path, workspace: &Path, work: &WorkId) -> io::Result<Self> {
        let binary = std::env::var_os("HARW_DETACHED_TEST_BIN")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| io::Error::other("set HARW_DETACHED_TEST_BIN to the built harw CLI"))?;
        let binary = PathBuf::from(binary).canonicalize()?;
        if !binary.is_file() {
            return Err(io::Error::other("the fixture CLI must be a regular file"));
        }
        Self::register(home, workspace, work, binary)
    }

    fn register(home: &Path, workspace: &Path, work: &WorkId, binary: PathBuf) -> io::Result<Self> {
        let home = home.canonicalize()?;
        let (sender, stage) = watch::channel(Stage::Pending);
        let slot = Slot {
            binary,
            profile: harw_home::active_profile_name(&home),
            workspace: workspace.canonicalize()?,
            work: work.clone(),
            calls: 0,
            stage: sender,
            hold: None,
            child: None,
        };
        let mut slots = slots();
        if slots.contains_key(&home) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        slots.insert(home.clone(), slot);
        Ok(Self { home, stage })
    }

    pub(crate) fn count(&self) -> usize {
        slots()[&self.home].calls
    }

    /// Keep the confirmation pending until the client drops its future.
    /// Drop the returned sender to release the gateway.
    pub(crate) fn hold_reply(&self) -> mpsc::Sender<()> {
        let (release, hold) = mpsc::channel();
        let mut slots = slots();
        let slot = slots.get_mut(&self.home).expect("registered fixture");
        assert!(slot.calls == 0 && slot.hold.is_none());
        slot.hold = Some(hold);
        release
    }

    pub(crate) async fn started(&self) -> io::Result<()> {
        self.wait_for_spawn(false).await
    }

    async fn wait_for_spawn(&self, released: bool) -> io::Result<()> {
        let mut stage = self.stage.clone();
        loop {
            let current = *stage.borrow_and_update();
            match current {
                Stage::Released => return Ok(()),
                Stage::Spawned if !released => return Ok(()),
                Stage::Failed(kind) => return Err(kind.into()),
                _ => stage.changed().await.map_err(io::Error::other)?,
            }
        }
    }

    pub(crate) async fn wait(&self) -> io::Result<ExitStatus> {
        self.wait_for_spawn(true).await?;
        let mut child = slots()
            .get_mut(&self.home)
            .and_then(|slot| slot.child.take())
            .ok_or_else(|| io::Error::other("fixture worker already collected"))?;
        child.wait().await
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        slots().remove(&self.home);
    }
}

impl Slot {
    fn command(
        &self,
        home: &Path,
        profile: &str,
        cwd: &Path,
        work: &WorkId,
        ticket: ContentDigest,
    ) -> io::Result<Command> {
        if profile != self.profile || cwd != self.workspace || work != &self.work {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut command = Command::new(&self.binary);
        command
            .env_clear()
            .env("HOME", home)
            .env(LOCAL_CYCLE_TICKET, ticket.to_string())
            .arg("--home")
            .arg(home)
            .args(["--profile", profile, "__local-intent-cycle", work.as_str()])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        detach_command(&mut command);
        Ok(command)
    }
}

pub(super) fn spawn(
    home: &Path,
    profile: &str,
    cwd: &Path,
    work: &WorkId,
    ticket: ContentDigest,
) -> io::Result<()> {
    let (stage, hold) = {
        let mut slots = slots();
        let slot = slots.get_mut(home).ok_or(io::ErrorKind::PermissionDenied)?;
        slot.calls += 1;
        if slot.calls != 1 {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let child = slot
            .command(home, profile, cwd, work, ticket)
            .and_then(|command| {
                tokio::process::Command::from(command)
                    .kill_on_drop(true)
                    .spawn()
            });
        match child {
            Ok(child) => slot.child = Some(child),
            Err(error) => {
                slot.stage.send_replace(Stage::Failed(error.kind()));
                return Err(error);
            }
        }
        (slot.stage.clone(), slot.hold.take())
    };
    // launch_once runs on a blocking thread. Hold no registry lock while
    // waiting. Even on a fixture timeout the real child has already started.
    if let Some(hold) = hold {
        stage.send_replace(Stage::Spawned);
        if matches!(
            hold.recv_timeout(Duration::from_secs(20)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            stage.send_replace(Stage::Failed(io::ErrorKind::TimedOut));
            return Ok(());
        }
    }
    stage.send_replace(Stage::Released);
    Ok(())
}

#[test]
fn fixture_worker_command_keeps_the_ticket_out_of_argv_and_pins_the_scope() -> io::Result<()> {
    use std::ffi::OsStr;

    let home = tempfile::tempdir()?;
    let workspace = tempfile::tempdir()?;
    let cwd = workspace.path().canonicalize()?;
    let work = WorkId::from_str("approved-work");
    let ticket = ContentDigest::of(b"fixture launch credential");
    let binary = home.path().join("local-cli");
    let fixture = Fixture::register(home.path(), &cwd, &work, binary.clone())?;
    let slots = slots();
    let slot = &slots[&fixture.home];
    let command = slot.command(&fixture.home, &slot.profile, &cwd, &work, ticket)?;
    assert_eq!(command.get_program(), binary.as_os_str());
    assert_eq!(command.get_current_dir(), Some(cwd.as_path()));
    assert_eq!(
        command.get_args().collect::<Vec<_>>(),
        [
            OsStr::new("--home"),
            fixture.home.as_os_str(),
            OsStr::new("--profile"),
            OsStr::new(&slot.profile),
            OsStr::new("__local-intent-cycle"),
            OsStr::new(work.as_str()),
        ]
    );
    assert_eq!(command.get_envs().count(), 2);
    assert!(command.get_envs().any(|(key, value)| {
        key == LOCAL_CYCLE_TICKET && value.is_some_and(|value| value == ticket.to_string().as_str())
    }));
    assert!(
        slot.command(&fixture.home, &slot.profile, &fixture.home, &work, ticket)
            .is_err()
    );
    let other = WorkId::from_str("another-work");
    assert!(
        slot.command(&fixture.home, &slot.profile, &cwd, &other, ticket)
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn fixture_launch_is_scoped_and_a_failed_spawn_never_holds_the_reply() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let workspace = tempfile::tempdir()?;
    let work = WorkId::from_str("approved-work");
    let binary = home.path().join("local-cli");
    let register = || Fixture::register(home.path(), workspace.path(), &work, binary.clone());
    let fixture = register()?;
    assert!(register().is_err());
    assert!(fixture_enabled(home.path()));
    assert!(!fixture_enabled(workspace.path()));
    assert_eq!(fixture.count(), 0);
    let _hold = fixture.hold_reply();
    let wrong = format!("{}-other", slots()[&fixture.home].profile);
    let attempt = || {
        spawn(
            &fixture.home,
            &wrong,
            workspace.path(),
            &work,
            ContentDigest::of(b"fixture launch credential"),
        )
    };
    assert_eq!(
        attempt().unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        fixture.started().await.unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        fixture.wait().await.unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(fixture.count(), 1);
    assert_eq!(attempt().unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fixture.count(), 2);
    drop(fixture);
    assert!(!fixture_enabled(home.path()));
    Ok(())
}
