//! Private re-entry points of an admitted assistant team job. The child
//! reopens the durable record and rechecks authority before doing any work.

use std::{
    io,
    path::Path,
    process::{Command, CommandArgs, Stdio},
    sync::mpsc,
    thread,
};

use harw_types::{ContentDigest, DeviceId, WorkId};

use super::{LOCAL_CYCLE_TICKET, detach_command};

/// Only worker identifiers and the location of existing job inputs cross
/// this boundary. The caller still owns admission and the workspace binding.
pub enum TeamEntry<'a> {
    /// Repeat a stored request in the issuing CLI's working directory.
    Run { spec: &'a Path },
    /// Resolve a contribution by digest in the verified project.
    Contribution {
        instance: &'a str,
        team: &'a str,
        digest: ContentDigest,
        project: &'a Path,
    },
    /// Claim one job addressed to an assistant on this machine.
    PeerWork { instance: &'a str, work: &'a WorkId },
    /// Deliver an outbox entry. A missing project permits only lookup or stop.
    PeerDelivery {
        instance: &'a str,
        work: &'a WorkId,
        project: Option<&'a Path>,
    },
}

/// A fixed self-invocation. Callers can inspect its arguments and directory,
/// but cannot substitute an executable, append flags or install an environment.
pub struct TeamWorker(Command);

impl TeamWorker {
    /// Prepare one isolated process group with closed standard streams.
    ///
    /// # Errors
    /// Returns an error if the running executable cannot be resolved.
    pub fn prepare(
        home: &Path,
        profile: &str,
        device: &DeviceId,
        entry: TeamEntry<'_>,
    ) -> io::Result<Self> {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("--home")
            .arg(home)
            .args(["--profile", profile, "uia", "team", "--device"])
            .arg(device.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env_remove(LOCAL_CYCLE_TICKET);
        match entry {
            TeamEntry::Run { spec } => {
                command.args(["run", "--spec"]).arg(spec);
            }
            TeamEntry::Contribution {
                instance,
                team,
                digest,
                project,
            } => {
                command
                    .arg("work")
                    .arg(format!("--instance={instance}"))
                    .arg(format!("--team={team}"))
                    .arg("--contribution")
                    .arg(digest.to_string())
                    .current_dir(project);
            }
            TeamEntry::PeerWork { instance, work } => {
                peer(&mut command, "work", instance, work, home);
            }
            TeamEntry::PeerDelivery {
                instance,
                work,
                project,
            } => {
                let directory = project.filter(|root| root.is_dir()).unwrap_or(home);
                peer(&mut command, "deliver", instance, work, directory);
            }
        }
        detach_command(&mut command);
        Ok(Self(command))
    }

    /// Arguments excluding the executable, for checking the CLI contract.
    #[must_use]
    pub fn get_args(&self) -> CommandArgs<'_> {
        self.0.get_args()
    }

    /// The directory used for plan checks. None inherits the issuer's directory.
    #[must_use]
    pub fn get_current_dir(&self) -> Option<&Path> {
        self.0.get_current_dir()
    }

    /// Return once the OS has started the worker. Reap it while the parent
    /// lives. A short-lived CLI can exit before the worker finishes.
    ///
    /// # Errors
    /// Returns an error if the reaper could not start or the child could
    /// not be started. The admitted job remains in its existing store.
    pub fn start(mut self) -> io::Result<()> {
        let (started, result) = mpsc::channel();
        let _reaper = thread::Builder::new()
            .name("harw-team-worker-reaper".into())
            .spawn(move || match self.0.spawn() {
                Ok(mut child) => {
                    let _ = started.send(Ok(()));
                    let _ = child.wait();
                }
                Err(error) => {
                    let _ = started.send(Err(error));
                }
            })?;
        result
            .recv()
            .map_err(|_| io::Error::other("team worker start unconfirmed"))?
    }
}

fn peer(
    command: &mut Command,
    action: &'static str,
    instance: &str,
    work: &WorkId,
    directory: &Path,
) {
    command
        .args(["peer", action])
        .arg(format!("--instance={instance}"))
        .arg(format!("--work-id={}", work.as_str()))
        .current_dir(directory);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_worker_does_not_report_a_successful_start() -> io::Result<()> {
        let empty = tempfile::tempdir()?;
        let prepared = TeamWorker(Command::new(empty.path().join("missing-executable")));
        assert!(prepared.start().is_err());
        Ok(())
    }

    #[test]
    fn team_entries_keep_their_own_directory_and_never_inherit_a_cycle_ticket() -> io::Result<()> {
        let home = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        let device = DeviceId::from_str("local-device");
        let work = WorkId::from_str("-peer-work");
        let digest = ContentDigest::of(b"private task");
        let prepare = |entry| TeamWorker::prepare(home.path(), "owner", &device, entry);
        let run = prepare(TeamEntry::Run {
            spec: Path::new("request.json"),
        })?;
        assert_eq!(run.get_current_dir(), None);
        let contribution = prepare(TeamEntry::Contribution {
            instance: "assistant",
            team: "-review",
            digest,
            project: project.path(),
        })?;
        assert_eq!(contribution.get_current_dir(), Some(project.path()));
        assert!(contribution.get_args().any(|arg| arg == "--team=-review"));
        let worker = prepare(TeamEntry::PeerWork {
            instance: "-assistant",
            work: &work,
        })?;
        assert_eq!(worker.get_current_dir(), Some(home.path()));
        assert!(worker.get_args().any(|arg| arg == "--instance=-assistant"));
        assert!(worker.get_args().any(|arg| arg == "--work-id=-peer-work"));
        let delivery = prepare(TeamEntry::PeerDelivery {
            instance: "assistant",
            work: &work,
            project: Some(project.path()),
        })?;
        assert_eq!(delivery.get_current_dir(), Some(project.path()));
        let without_root = prepare(TeamEntry::PeerDelivery {
            instance: "assistant",
            work: &work,
            project: None,
        })?;
        assert_eq!(without_root.get_current_dir(), Some(home.path()));
        for prepared in [run, contribution, worker, delivery, without_root] {
            assert_eq!(
                prepared.0.get_program(),
                std::env::current_exe()?.as_os_str()
            );
            assert!(
                prepared
                    .0
                    .get_envs()
                    .any(|(key, value)| key == LOCAL_CYCLE_TICKET && value.is_none())
            );
        }
        Ok(())
    }
}
