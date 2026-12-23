//! An opt-in view over one already admitted activity. The foreground
//! command wins at every await point. No task, answer or retry is sent.

use std::{
    num::NonZeroU64,
    time::{Duration, Instant},
};

use harw_protocol::uia::{
    AssistantWorkListAction, AssistantWorkListResult, AssistantWorkRow as WorkRow,
};
use harw_tui::hosted::personal::{ActivityUpdate, View, slots::work_list as text};
use tokio::sync::{mpsc, watch};

use super::super::{optional, projection_deadline, selection_review};
use super::tasks::Following;
use super::{
    CHANGED, Capability, Chat, Command, Observation, OptionRow, Report, UNAVAILABLE, Watch, digest,
    label,
};

type Updates = watch::Sender<ActivityUpdate>;
pub(super) const READ_INTERVAL: Duration = Duration::from_secs(30);
pub(super) const READ_TIMEOUT: Duration = Duration::from_secs(20);

fn binding(
    selection: &str,
    grant: NonZeroU64,
    driver: bool,
    selector: &str,
) -> Result<String, String> {
    digest(&(
        "harw.cli.personal.follow-activity.v1",
        selection,
        grant,
        driver,
        selector,
    ))
}

fn work_binding(selection: &str, grant: NonZeroU64, work: &str) -> Result<String, String> {
    digest(&("harw.cli.personal.follow-work.v1", selection, grant, work))
}

/// One read of whichever activity is followed.
enum Followed {
    Reference(Box<(Watch, Observation)>, Instant),
    Work(Box<WorkRow>, Instant),
}

impl Chat {
    fn follow_review(&self) -> Result<String, String> {
        let row = self.require(Capability::ReadConversation)?;
        self.require(Capability::ObserveActivity)?;
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?;
        let current = self.store.state().current()?;
        let watch = current.watch.as_ref().ok_or(CHANGED)?;
        binding(
            &selection_review(row)?,
            grant.grant_revision,
            watch.driver,
            &watch.document,
        )
    }

    pub(in crate::attach_cmd::hosted::personal) fn offer_follow(
        &self,
        report: &mut Report,
    ) -> Result<(), String> {
        if self.permissions.is_none() || self.require(Capability::ReadConversation).is_err() {
            return Ok(());
        }
        let review = self.follow_review()?;
        let enable = self.following.as_ref() != Some(&review);
        report.view.options.push(OptionRow {
            label: if enable {
                self.label("personal.follow_job", "Show live job status in chat")
            } else {
                self.label("personal.unfollow_job", "Stop showing job status in chat")
            }
            .into(),
            command: Command::FollowActivity { enable, review },
            confirmation: None,
        });
        Ok(())
    }

    pub(in crate::attach_cmd::hosted::personal) fn set_following(
        &mut self,
        enable: bool,
        review: String,
    ) -> Result<(), String> {
        if self.follow_review()? != review || enable == (self.following.as_ref() == Some(&review)) {
            return Err(CHANGED.into());
        }
        self.following = enable.then_some(review);
        self.work.following = None;
        Ok(())
    }

    fn work_review(&self, work: &str) -> Result<String, String> {
        let row = self.require(Capability::ReadConversation)?;
        self.require(Capability::ObserveActivity)?;
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?;
        work_binding(&selection_review(row)?, grant.grant_revision, work)
    }

    /// The followed entry is still bound to this selection and grant.
    fn followed_work(&self) -> Option<&Following> {
        self.work.following.as_ref().filter(|row| {
            self.work_review(&row.work)
                .is_ok_and(|review| review == row.binding)
        })
    }

    pub(super) fn follows_work(&self, work: &str) -> bool {
        self.followed_work().is_some_and(|row| row.work == work)
    }

    /// Kept in memory only. It replaces a followed reference.
    pub(super) fn set_following_work(&mut self, work: String, enable: bool) -> Result<(), String> {
        let binding = self.work_review(&work)?;
        if enable == self.follows_work(&work) {
            return Err(CHANGED.into());
        }
        self.following = None;
        self.work.following = enable.then_some(Following { work, binding });
        Ok(())
    }

    pub(in crate::attach_cmd::hosted::personal) fn activity_stream(
        &mut self,
        view: &mut View,
    ) -> Option<Updates> {
        let current = match &self.following {
            Some(expected) => self.follow_review().as_ref().ok() == Some(expected),
            None => {
                self.work.following.as_ref()?;
                self.followed_work().is_some()
            }
        };
        if !current {
            self.following = None;
            self.work.following = None;
            return None;
        }
        if !view.latest || self.store.state().current().ok()?.pending.is_some() {
            return None;
        }
        let (sender, receiver) = watch::channel(ActivityUpdate::Checking);
        view.activity = Some(receiver);
        Some(sender)
    }

    async fn follow_read(&self) -> Result<(Watch, Observation, Instant), String> {
        let current = self.store.state().current()?;
        let watch = current.watch.clone().ok_or(CHANGED)?;
        let next = self.read_observation(&watch).await?;
        let until = self.follow_rights().await?;
        if Some(self.follow_review()?) != self.following {
            return Err(CHANGED.into());
        }
        Ok((watch, next, until))
    }

    /// Never project a job seen under a superseding device grant.
    async fn follow_rights(&self) -> Result<Instant, String> {
        let start = Instant::now();
        let rights = optional(self.client.permissions(&self.selection).await)
            .map_err(|_| CHANGED)?
            .ok_or(UNAVAILABLE)?;
        self.verify().await?;
        let until = projection_deadline(start, rights.checked_at, rights.expires_at)?;
        rights
            .operator_routes(self.selected()?)
            .map_err(|_| CHANGED)?;
        self.require_grant(rights.grant_revision)?;
        if !rights.capabilities.contains(&Capability::ObserveActivity)
            || !rights.capabilities.contains(&Capability::ReadConversation)
        {
            return Err(CHANGED.into());
        }
        Ok(until.min(start + READ_INTERVAL + READ_TIMEOUT))
    }

    async fn follow_step(&self) -> Result<Followed, String> {
        if self.following.is_some() {
            let (watch, next, until) = self.follow_read().await?;
            return Ok(Followed::Reference(Box::new((watch, next)), until));
        }
        let work = self.followed_work().ok_or(CHANGED)?.work.clone();
        let action = AssistantWorkListAction::Detail { work };
        let (reply, until) = self
            .read_work(action, READ_TIMEOUT)
            .await?
            .ok_or(UNAVAILABLE)?;
        let AssistantWorkListResult::Detail { detail } = reply.result else {
            return Err(CHANGED.into());
        };
        let rights = self.follow_rights().await?;
        self.followed_work().ok_or(CHANGED)?;
        Ok(Followed::Work(Box::new(detail.row), until.min(rights)))
    }

    /// The host derives the state again for each read, so unlike an imported
    /// reference it has no watermark on this device.
    fn work_update(&self, row: &WorkRow, until: Instant) -> Result<ActivityUpdate, String> {
        let valid_until = self.valid_until.ok_or(CHANGED)?.min(until);
        if Instant::now() >= valid_until {
            return Err(CHANGED.into());
        }
        let line = format!(
            "{} · {} · v{} · {}",
            text::kind(self.language, row.kind),
            text::state(self.language, row.state),
            row.revision,
            row.updated_at,
        );
        Ok(ActivityUpdate::Status { line, valid_until })
    }

    /// Keep a durable monotonic watermark only after the two current reads.
    /// No write on identical status, interrupted I/O or a changed authority.
    fn apply_observation(
        &mut self,
        mut watch: Watch,
        next: Observation,
        until: Instant,
    ) -> Result<ActivityUpdate, String> {
        let (kind, state, revision, updated) = match &next {
            Observation::Cycle(row) => (
                self.label("personal.job", "Job"),
                row.state,
                row.job_revision,
                row.updated_at,
            ),
            Observation::Driver(row) => ("WorkDriver", row.state, row.job_revision, row.updated_at),
        };
        let valid_until = self.valid_until.ok_or(CHANGED)?.min(until);
        if Instant::now() >= valid_until {
            return Err(CHANGED.into());
        }
        if watch.last.as_ref() != Some(&next) {
            watch.last = Some(next);
            self.store.edit(|store| {
                store.current_mut()?.watch = Some(watch);
                Ok(())
            })?;
        }
        let line = format!(
            "F8 · {kind} · {} · v{revision} · {updated}",
            label(self, state)
        );
        Ok(ActivityUpdate::Status { line, valid_until })
    }

    pub(in crate::attach_cmd::hosted::personal) async fn next_command(
        &mut self,
        commands: &mut mpsc::Receiver<Command>,
        updates: Option<Updates>,
    ) -> Option<Command> {
        let Some(updates) = updates else {
            return commands.recv().await;
        };
        loop {
            let read = tokio::select! {
                biased;
                command = commands.recv() => return command,
                () = updates.closed() => return commands.recv().await,
                observed = tokio::time::timeout(READ_TIMEOUT, self.follow_step()) => observed,
            };
            let next = read
                .map_err(|_| UNAVAILABLE.to_owned())
                .and_then(|row| row)
                .and_then(|step| match step {
                    Followed::Reference(row, until) => {
                        let (watch, observation) = *row;
                        self.apply_observation(watch, observation, until)
                    }
                    Followed::Work(row, until) => self.work_update(&row, until),
                });
            let update = match next {
                Ok(value) => value,
                Err(error) => {
                    self.following = None;
                    self.work.following = None;
                    if error != UNAVAILABLE {
                        self.retire();
                        let _ = updates.send(ActivityUpdate::Revoked);
                    } else {
                        let _ = updates.send(ActivityUpdate::Unavailable);
                    }
                    return commands.recv().await;
                }
            };
            if updates.send(update).is_err() {
                return commands.recv().await;
            }
            tokio::select! {
                biased;
                command = commands.recv() => return command,
                () = updates.closed() => return commands.recv().await,
                () = tokio::time::sleep(READ_INTERVAL) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tracking_binds_principal_grant_kind_and_admitted_selector() -> Result<(), String> {
        let first = NonZeroU64::MIN;
        let second = NonZeroU64::new(2).ok_or("grant")?;
        let exact = binding("selected", first, false, "selector")?;
        assert_ne!(exact, binding("replaced", first, false, "selector")?);
        assert_ne!(exact, binding("selected", second, false, "selector")?);
        assert_ne!(exact, binding("selected", first, true, "selector")?);
        assert_ne!(exact, binding("selected", first, false, "other")?);
        Ok(())
    }

    #[test]
    fn a_followed_entry_binds_selection_grant_and_handle() -> Result<(), String> {
        let first = NonZeroU64::MIN;
        let second = NonZeroU64::new(2).ok_or("grant")?;
        let exact = work_binding("selected", first, "w-1")?;
        assert_eq!(exact, work_binding("selected", first, "w-1")?);
        assert_ne!(exact, work_binding("replaced", first, "w-1")?);
        assert_ne!(exact, work_binding("selected", second, "w-1")?);
        assert_ne!(exact, work_binding("selected", first, "w-2")?);
        assert_ne!(exact, binding("selected", first, false, "w-1")?);
        Ok(())
    }
}
