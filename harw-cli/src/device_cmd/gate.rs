//! The request list as the device commands use it: read, review, decide once
//! and follow a decision until it is in effect.
//!
//! Nothing here logs. What the user sees comes from [`Words`]; a raw error of
//! the list is never shown.

use std::{io::ErrorKind, path::Path, time::Duration};

use harw_node_listener::DeviceRegistry;
use harw_protocol::{
    device_access::{
        Approval, Choice, DecidedBy, FailureCode, Kind, MAX_ROWS, OUTCOME_UNKNOWN, Reply,
        RequestId, Row, State, Term,
    },
    uia::AssistantCapability,
};
use harw_session_host::HostError;
use harw_tui::terminal_choice::TerminalChoice;
use harw_types::{ContentDigest, PermissionTier};

use super::words::{DAY, Words};
use crate::{
    admin::enroll::approval_scan,
    device_access::{CHANGED, LocalOwner, take_worker_lock, worker_running},
};

/// How often the state of an approval is read before the command gives up.
const WAIT_READS: u32 = 90;
const WAIT_PAUSE: Duration = Duration::from_secs(1);

pub(super) const REQUESTS: &str = "harw device requests";

/// The person in front of the command.
pub(super) trait Screen {
    fn say(&self, text: &str);
    /// The chosen option, or `None` when the question was left.
    fn choose(&self, choice: &TerminalChoice) -> Result<Option<usize>, String>;
    /// One typed line without its line ending.
    fn line(&self, prompt: &str) -> Result<Option<String>, String>;
}

/// Why a call to the request list brought no result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Trouble {
    Changed,
    Missing,
    /// Refused. Nothing was decided.
    Denied,
    /// Busy or not readable. Nothing was decided.
    Unchecked,
    Unreadable,
    /// A decision that may or may not have been recorded. Never send it again.
    Uncertain,
}

fn read(error: HostError) -> Trouble {
    match error {
        HostError::NotFound => Trouble::Missing,
        _ => Trouble::Unreadable,
    }
}

/// Before a decision: propose, review and ask for an access.
pub(super) fn prepared(error: HostError) -> Trouble {
    match error {
        HostError::NotFound => Trouble::Missing,
        HostError::Busy(text) if text == CHANGED => Trouble::Changed,
        HostError::Busy(_) | HostError::Storage(_) | HostError::Driver(_) => Trouble::Unchecked,
        _ => Trouble::Denied,
    }
}

pub(super) fn decided(error: HostError) -> Trouble {
    match error {
        HostError::Storage(_) | HostError::Driver(_) => Trouble::Uncertain,
        HostError::Busy(text) if text == OUTCOME_UNKNOWN => Trouble::Uncertain,
        error => prepared(error),
    }
}

/// The complete list. A missing directory has no requests and no defaults.
#[derive(Default)]
pub(super) struct Listing {
    pub(super) revision: u64,
    pub(super) defaults: Vec<(PermissionTier, Term)>,
    pub(super) rows: Vec<Row>,
}

impl Listing {
    /// The suggested duration of `role`.
    pub(super) fn term(&self, role: PermissionTier) -> Term {
        self.defaults
            .iter()
            .find(|(of, _)| *of == role)
            .map_or(Term::Seconds(30 * DAY), |(_, term)| *term)
    }
}

/// One checked choice. Only this can be decided.
pub(super) struct Reviewed {
    pub(super) row: Row,
    pub(super) digest: ContentDigest,
    pub(super) before: Option<Approval>,
    pub(super) after: Choice,
}

/// A request after its decision, with the line that says how it stands.
pub(super) struct Settled {
    pub(super) row: Row,
    pub(super) note: String,
}

pub(super) struct Gate<'a> {
    pub(super) home: &'a Path,
    pub(super) dir: &'a Path,
    pub(super) words: Words,
    pub(super) screen: &'a dyn Screen,
    /// The key fingerprint of this server. Read only when it is needed.
    pub(super) own_key: &'a dyn Fn() -> Option<[u8; 32]>,
    reads: u32,
    pause: Duration,
}

impl<'a> Gate<'a> {
    pub(super) fn new(
        home: &'a Path,
        dir: &'a Path,
        words: Words,
        screen: &'a dyn Screen,
        own_key: &'a dyn Fn() -> Option<[u8; 32]>,
    ) -> Self {
        Self {
            home,
            dir,
            words,
            screen,
            own_key,
            reads: WAIT_READS,
            pause: WAIT_PAUSE,
        }
    }

    #[cfg(test)]
    pub(super) fn impatient(mut self) -> Self {
        self.reads = 1;
        self.pause = Duration::ZERO;
        self
    }

    pub(super) fn owner(&self) -> Result<LocalOwner, HostError> {
        LocalOwner::open(self.home, DecidedBy::Local)
    }

    /// Before the first start of the server there is no list. Any other
    /// problem with the directory is an error.
    pub(super) fn no_server_yet(&self) -> bool {
        matches!(
            self.dir.symlink_metadata(),
            Err(error) if error.kind() == ErrorKind::NotFound
        )
    }

    /// Roles and new devices need a server, or the worker lock in its place.
    /// The lock is held for this one call only, never during a question.
    pub(super) fn call<T>(
        &self,
        kind: Kind,
        trouble: fn(HostError) -> Trouble,
        call: impl FnOnce(&LocalOwner) -> Result<T, HostError>,
    ) -> Result<T, Trouble> {
        let owner = self.owner().map_err(prepared)?;
        let _worker = match kind {
            Kind::Role | Kind::Join => take_worker_lock(self.dir).map_err(prepared)?,
            Kind::Renewal | Kind::Access => None,
        };
        call(&owner).map_err(trouble)
    }

    pub(super) fn list(&self) -> Result<Listing, Trouble> {
        let mut listing = Listing::default();
        if self.no_server_yet() {
            return Ok(listing);
        }
        let limit = u8::try_from(MAX_ROWS).map_err(|_| Trouble::Unreadable)?;
        let owner = self.owner().map_err(read)?;
        let mut after = None;
        loop {
            let Reply::Page(page) = owner.page(after, limit).map_err(read)? else {
                return Err(Trouble::Unreadable);
            };
            listing.revision = page.revision;
            listing.defaults = page.defaults;
            listing.rows.extend(page.rows);
            after = page.more;
            if after.is_none() {
                return Ok(listing);
            }
        }
    }

    pub(super) fn row(&self, id: &RequestId) -> Result<Row, Trouble> {
        if self.no_server_yet() {
            return Err(Trouble::Missing);
        }
        match self.owner().and_then(|owner| owner.get(id.clone())) {
            Ok(Reply::Row { row, .. }) => Ok(row),
            Ok(_) => Err(Trouble::Unreadable),
            Err(error) => Err(read(error)),
        }
    }

    /// Whether the device may answer approval questions. A decision must repeat
    /// the stored value; it is never guessed.
    pub(super) fn approvals(&self, row: &Row) -> Result<bool, Trouble> {
        if row.kind == Kind::Join {
            return Ok(false);
        }
        let scan =
            approval_scan(&DeviceRegistry::new(self.dir)).map_err(|_| Trouble::Unchecked)?;
        let mut found = scan.known().filter(|record| {
            record.node_id == row.subject.node && record.device == row.subject.device
        });
        match (found.next(), found.next()) {
            (Some(record), None) => Ok(record.approve_optin),
            _ => Err(Trouble::Changed),
        }
    }

    /// The server's check of `choice`. It must not give more than was chosen.
    pub(super) fn review(&self, row: &Row, choice: &Choice) -> Result<Reviewed, Trouble> {
        let reply = self.call(row.kind, prepared, |owner| {
            owner.review(row.id.clone(), row.revision, choice.clone())
        })?;
        let Reply::Reviewed {
            row: shown,
            review,
            before,
            after,
        } = reply
        else {
            return Err(Trouble::Unchecked);
        };
        if shown != *row {
            return Err(Trouble::Changed);
        }
        if !within(choice, &after) {
            return Err(Trouble::Denied);
        }
        Ok(Reviewed {
            row: shown,
            digest: review,
            before,
            after,
        })
    }

    /// Records the reviewed choice. It is sent once. After an uncertain outcome
    /// only the request is read.
    pub(super) fn decide(&self, reviewed: Reviewed) -> Result<Row, Trouble> {
        let Reviewed {
            row, digest, after, ..
        } = reviewed;
        let sent = self.call(row.kind, decided, |owner| {
            owner.decide(row.id.clone(), row.revision, after, digest)
        });
        match sent {
            Ok(Reply::Row { row, .. }) => Ok(row),
            Ok(_) | Err(Trouble::Uncertain) => self.row(&row.id).map_err(|_| Trouble::Uncertain),
            Err(trouble) => Err(trouble),
        }
    }

    /// Follows an approved request until it is in effect, has failed, or no
    /// server is there to apply it.
    pub(super) fn settle(&self, row: Row) -> Settled {
        if row.state != State::Applying {
            return self.settled(row);
        }
        if matches!(worker_running(self.dir), Ok(false)) {
            if matches!(row.kind, Kind::Renewal | Kind::Access) {
                return self.at_start(row);
            }
            // It takes the worker lock itself. Whatever it reports, the
            // request says how far it came.
            let _ = crate::session_serve_remote::device_join::apply_waiting_at_start(
                self.home,
                self.dir,
                (self.own_key)(),
            );
            let row = self.row(&row.id).unwrap_or(row);
            if row.state == State::Applied {
                self.screen.say(&self.words.text(
                    "device_access.applied_directly",
                    "No server was running, so it was put into effect at once.",
                ));
                self.screen.say(&self.words.text(
                    "device_access.restart_needed",
                    "If an older version of the server is still running, restart it.",
                ));
                return self.settled(row);
            }
            // A server may have started in between.
            if row.state != State::Applying || needs_restart(&row) {
                return self.settled(row);
            }
            if matches!(worker_running(self.dir), Ok(false)) {
                return self.at_start(row);
            }
            return self.wait(row);
        }
        self.wait(row)
    }

    fn wait(&self, mut row: Row) -> Settled {
        self.screen.say(&self.words.text(
            "device_access.waiting_applied",
            "Waiting until the server has put it into effect …",
        ));
        for _ in 0..self.reads {
            // An unreadable list says nothing about the request.
            if let Ok(now) = self.row(&row.id) {
                row = now;
            }
            if row.state != State::Applying || needs_restart(&row) {
                return self.settled(row);
            }
            std::thread::sleep(self.pause);
        }
        let note = self.words.with(
            "device_access.waiting_timeout",
            "The server has not put it into effect yet. Look again later with: {command}",
            &[("command", REQUESTS)],
        );
        Settled { row, note }
    }

    fn at_start(&self, row: Row) -> Settled {
        let note = self.words.with(
            "device_access.apply_at_start",
            "{name}: the approval is recorded. It takes effect when the server starts.",
            &[("name", &Words::name(&row))],
        );
        Settled { row, note }
    }

    fn settled(&self, row: Row) -> Settled {
        let note = if needs_restart(&row) {
            self.words.failure(&row, FailureCode::RestartRequired)
        } else {
            self.words.result(&row)
        };
        Settled { row, note }
    }

    /// The text for `trouble` with the request `name`.
    pub(super) fn explain(&self, trouble: Trouble, name: &str) -> String {
        let words = self.words;
        match trouble {
            Trouble::Changed => words.text(
                "device_access.note_changed",
                "The request changed. This is the new state; nothing was sent.",
            ),
            Trouble::Missing => words.text(
                "device_access.request_missing",
                "There is no request with this ID.",
            ),
            Trouble::Denied => words.text(
                "device_access.note_denied",
                "The server does not allow this choice. Nothing was decided.",
            ),
            Trouble::Unchecked => words.text(
                "device_access.note_unchecked",
                "The choice could not be checked right now. Nothing was decided.",
            ),
            Trouble::Unreadable => words.with(
                "device_access.list_unreadable",
                "The requests for device access cannot be read. Nothing was changed. Check the server with: {command}",
                &[("command", "harw node status")],
            ),
            Trouble::Uncertain => words.with(
                "device_access.result_unread",
                "{name}: it is not known whether the decision took effect. It is not sent again. Look at the list of devices.",
                &[("name", name)],
            ),
        }
    }
}

fn needs_restart(row: &Row) -> bool {
    row.state == State::Applying
        && row
            .decision
            .as_ref()
            .is_some_and(|decision| decision.failure == Some(FailureCode::RestartRequired))
}

/// Whether the server's version gives no more than what was chosen.
fn within(asked: &Choice, after: &Choice) -> bool {
    match (asked, after) {
        (Choice::Refuse, Choice::Refuse) => true,
        (Choice::Approve(asked), Choice::Approve(after)) => {
            let assistant = match (&asked.assistant, &after.assistant) {
                (_, None) => true,
                (None, Some(_)) => false,
                (Some(asked), Some(after)) => {
                    asked.instance == after.instance
                        && after
                            .permissions
                            .iter()
                            .all(|permission| asked.permissions.contains(permission))
                }
            };
            asked.term == after.term
                && asked.role == after.role
                && asked.approvals == after.approvals
                && assistant
        }
        (Choice::Refuse, Choice::Approve(_)) | (Choice::Approve(_), Choice::Refuse) => false,
    }
}

/// Rights that only an owner device with approval rights may have.
pub(super) fn owner_only(permission: AssistantCapability) -> bool {
    matches!(
        permission,
        AssistantCapability::Configure
            | AssistantCapability::ManageLifecycle
            | AssistantCapability::DelegateTasks
            | AssistantCapability::ManageDevices
    )
}

/// The best approval that `row` allows, and the rights left out of it.
pub(super) struct Offer {
    pub(super) approval: Approval,
    pub(super) withheld: Vec<AssistantCapability>,
    /// The device is an owner device, whose access has no end.
    pub(super) endless: bool,
}

/// `None` when the request can only be refused.
pub(super) fn offer(row: &Row, approvals: bool) -> Option<Offer> {
    let role = match row.kind {
        Kind::Renewal | Kind::Access => {
            row.assistant.as_ref()?;
            None
        }
        Kind::Role | Kind::Join => {
            Some(row.requested_role.filter(|role| *role != PermissionTier::Owner)?)
        }
    };
    let endless = role.or(row.current_role) == Some(PermissionTier::Owner);
    let mut withheld = Vec::new();
    let assistant = row.assistant.clone().map(|mut assistant| {
        assistant.permissions.retain(|permission| {
            let kept = (endless && approvals) || !owner_only(*permission);
            if !kept {
                withheld.push(*permission);
            }
            kept
        });
        assistant
    });
    Some(Offer {
        approval: Approval {
            term: if endless {
                Term::UntilRevoked
            } else {
                row.proposed
            },
            role,
            approvals,
            // A new device never gets an assistant in the same step.
            assistant: assistant
                .filter(|assistant| row.kind != Kind::Join && !assistant.permissions.is_empty()),
        },
        withheld,
        endless,
    })
}
