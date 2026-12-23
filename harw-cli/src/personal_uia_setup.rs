//! Data section with the setup checks of this server, for a message that opens
//! with `/setup`. The owner approves it per device and model on the host, and
//! without that approval nothing is read. No other approval implies it, and it
//! opens nothing else. Every read here is local and changes nothing.

mod snapshot;

use std::{path::Path, sync::Arc, time::Duration};

use harw_runtime::{
    personal_data::PersonalDataSection, personal_recall::processor_route_for_config,
};
use harw_session_host::{
    AssistantAdmission, AssistantTurnTarget, HostConnection, HostError,
    uia_catalog::PersonalUiaRecord,
};
use harw_session_store::SessionStoreError;
use harw_types::ContentDigest;
use jiff::Timestamp;
use tokio::{runtime::Handle, sync::Semaphore};

use self::snapshot::{Service, Snapshot};
use crate::{
    personal_uia_memory::{MemoryRecord, RecallDirectory, SETUP_DISCLOSURE_SLOT, setup_memory},
    personal_uia_recall::ProcessorRoutePolicy,
    personal_uia_workbench::setup::recorded_health,
};

const NAME: &str = "setup";
/// A plan and a service manager can answer slowly. The owner waits for this.
const READ_TIME: Duration = Duration::from_secs(2);
/// A read that hangs keeps its slot, so later messages start no further one.
static PLAN_READ: Semaphore = Semaphore::const_new(1);
static SERVICE_READ: Semaphore = Semaphore::const_new(1);

/// What the approval covers, in the order of the section. A new category needs
/// a new approval and therefore a new version of the domain below.
pub(crate) const CATEGORIES: [&str; 8] = [
    "checks",
    "plan",
    "gateway",
    "listener",
    "model_route",
    "device_grant",
    "memory_profile",
    "health",
];
const DISCLOSURE_DOMAIN: &str = "harw.personal-uia.setup-disclosure/v1";

/// Fixed text instead of results. It names no device and no value.
const NOT_SHARED: &str = "The setup checks of this server are not shared with the model of this \
    chat, so nothing about the setup is known here. That does not mean that something is wrong. \
    Say so. The owner can see the check list in the app or on the host with `harw setup status`, \
    and can approve it for this chat on the host with `harw uia memory --device <device> \
    setup-disclosure --allow-canonical-readership`.";

/// Over the categories and never over a result, because a changed check must
/// not end the approval.
pub(crate) fn disclosure_digest() -> ContentDigest {
    let mut bytes = format!("{DISCLOSURE_DOMAIN}\0").into_bytes();
    for category in CATEGORIES {
        bytes.extend_from_slice(category.as_bytes());
        bytes.push(0);
    }
    ContentDigest::of(&bytes)
}

/// Everything one turn needs to read and later recheck its setup section.
pub(crate) struct SetupRead {
    pub(crate) connection: Arc<HostConnection>,
    pub(crate) admission: AssistantAdmission,
    pub(crate) target: AssistantTurnTarget,
    pub(crate) record: PersonalUiaRecord,
    pub(crate) directory: RecallDirectory,
    pub(crate) processor: Arc<ProcessorRoutePolicy>,
    pub(crate) route: String,
}

impl SetupRead {
    /// Blocking. There is always a section, because an owner who asked about
    /// the setup has to learn why nothing is known.
    pub(crate) fn section(self, handle: &Handle) -> PersonalDataSection {
        let granted_until = self.admission.expires_at();
        // No source is read before this.
        let Some(approval) = self.approved() else {
            return not_shared(granted_until);
        };
        let Some(body) = self.collect(handle).render() else {
            return not_shared(granted_until);
        };
        // The approval can end while the sources are read.
        if !self.is_current(&approval) {
            return not_shared(granted_until);
        }
        let expires_at = granted_until.min(approval.expires_at);
        let bound = Arc::new((self, approval));
        let held = Arc::clone(&bound);
        PersonalDataSection {
            name: NAME,
            body,
            current: Arc::new(move || {
                let (read, approval) = &*bound;
                read.is_current(approval)
            }),
            commit: Arc::new(move |append| {
                let (read, approval) = &*held;
                // The writer holds sender admission. Do not enter the host again.
                let mut stored = Ok(());
                read.held(approval, || {
                    if !read.processor_current() {
                        return Err(HostError::Revoked);
                    }
                    stored = append();
                    Ok(())
                })
                .map_err(|_| reply_denied())?;
                stored
            }),
            expires_at,
        }
    }

    /// The configuration still sends this turn to the approved processor.
    fn processor_current(&self) -> bool {
        let route = &self.target.model_route;
        self.record.is_active()
            && crate::personal_uia_lifecycle::hosted_here(&self.processor.spec().home, &self.record)
            && self
                .record
                .lifecycle
                .visible_at(self.target.instance.coordinator.epoch)
            && self.processor.load().is_ok_and(|config| {
                processor_route_for_config(
                    &config,
                    &route.provider,
                    &route.model,
                    self.target.config_revision,
                )
                .is_ok_and(|current| current == self.route)
            })
    }

    fn with_current_sender<T>(
        &self,
        effect: impl FnOnce() -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        self.connection.with_current_persistent_uia_send_target(
            &self.admission,
            &self.target,
            effect,
        )
    }

    /// Only an approval for exactly this content, device, grant and processor.
    fn permits(&self, row: &MemoryRecord) -> bool {
        row.permits(
            &self.record,
            self.admission.member(),
            self.admission.grant_revision(),
            self.admission.expires_at(),
            &self.route,
            Timestamp::now(),
        ) && row.fact_digest == disclosure_digest()
    }

    /// Missing, revoked, outdated and unreadable approvals are the same here.
    fn approved(&self) -> Option<MemoryRecord> {
        if !self.processor_current() {
            return None;
        }
        self.with_current_sender(|| {
            self.directory.with_current_disclosure(
                &self.admission.member().device,
                SETUP_DISCLOSURE_SLOT,
                |row| {
                    if !self.permits(row) {
                        return Err(HostError::Revoked);
                    }
                    Ok(())
                },
            )
        })
        .ok()
    }

    /// Hold exactly this approval through one effect. This does not enter the
    /// host.
    fn held(
        &self,
        expected: &MemoryRecord,
        effect: impl FnOnce() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        self.directory
            .with_current_disclosure(
                &self.admission.member().device,
                SETUP_DISCLOSURE_SLOT,
                |row| {
                    if row != expected || !self.permits(row) {
                        return Err(HostError::Revoked);
                    }
                    effect()
                },
            )
            .map(|_| ())
    }

    /// The approval, processor and sender count, never the results. Each of
    /// them carries its own time, and a check that changes meanwhile must not
    /// refuse the owner's reply.
    fn is_current(&self, expected: &MemoryRecord) -> bool {
        self.processor_current()
            && self
                .with_current_sender(|| self.held(expected, || Ok(())))
                .is_ok()
    }

    /// Every source fails on its own. The slow ones run without any lock, and
    /// only the two stores of this assistant are read under the live sender.
    fn collect(&self, handle: &Handle) -> Snapshot {
        let home: &Path = &self.processor.spec().home;
        let mut snapshot = Snapshot::default();
        snapshot.checks(&crate::setup_cmd::inspect(Some(home)));
        let (plan_home, service_home) = (home.to_owned(), home.to_owned());
        let (plan, service) = handle.block_on(async {
            tokio::join!(
                // The error text can name a path, so it is dropped.
                bounded(&PLAN_READ, move || {
                    crate::setup_cmd::progress(&plan_home).ok()
                }),
                bounded(&SERVICE_READ, move || Service::read(&service_home)),
            )
        });
        snapshot.plan(plan.as_ref().map(Option::as_ref));
        snapshot.gateway(service.as_ref());
        snapshot.listener();
        snapshot.model_route(self.processor_current());
        snapshot.device_grant(self.admission.expires_at());
        let memory = self.with_current_sender(|| {
            Ok(setup_memory(
                (home, &self.directory),
                &self.record,
                &self.admission,
                &self.route,
            ))
        });
        snapshot.memory(memory.ok().flatten().as_ref());
        let health =
            self.with_current_sender(|| recorded_health(home, &self.record, &self.admission));
        snapshot.health(health.ok().flatten().as_ref());
        snapshot
    }
}

/// One blocking read within the common time. `None` when it did not finish,
/// also because an earlier one still hangs.
async fn bounded<T: Send + 'static>(
    slot: &'static Semaphore,
    read: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let run = async {
        let permit = slot.acquire().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _held = permit;
            read()
        })
        .await
        .ok()
    };
    tokio::time::timeout(READ_TIME, run).await.ok().flatten()
}

/// Nothing in it needs an approval, so nothing can withdraw it.
fn not_shared(expires_at: Timestamp) -> PersonalDataSection {
    PersonalDataSection {
        name: NAME,
        body: NOT_SHARED.to_owned(),
        current: Arc::new(|| true),
        commit: Arc::new(|append| append()),
        expires_at,
    }
}

fn reply_denied() -> SessionStoreError {
    SessionStoreError::Io(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "setup disclosure unavailable",
    ))
}

#[cfg(test)]
mod tests {
    use harw_core::turn_loop::TurnControl;

    use super::*;

    #[test]
    fn the_approval_covers_the_fixed_categories_and_no_result() {
        let mut expected = b"harw.personal-uia.setup-disclosure/v1\0".to_vec();
        expected.extend_from_slice(
            b"checks\0plan\0gateway\0listener\0model_route\0device_grant\0memory_profile\0health\0",
        );
        assert!(disclosure_digest() == ContentDigest::of(&expected));
    }

    #[test]
    fn without_an_approval_a_note_replaces_the_checks_and_never_ends_the_turn() {
        let note = not_shared(Timestamp::MAX);
        assert_eq!(note.name, "setup");
        assert!((1..=TurnControl::MAX_PERSONAL_DATA_BYTES).contains(&note.body.len()));
        assert!(!note.body.contains(|c: char| c.is_ascii_digit() || c == '{'));
        assert!(note.body.contains("--device <device> setup-disclosure"));
        assert!((note.current)() && note.expires_at == Timestamp::MAX);
        assert!((note.commit)(&mut || Ok(())).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_read_is_unknown_and_starts_no_second_one() {
        static SLOT: Semaphore = Semaphore::const_new(1);
        let hanging = SLOT.try_acquire();
        assert!(hanging.is_ok());
        assert_eq!(bounded(&SLOT, || 1).await, None);
        drop(hanging);
        assert_eq!(bounded(&SLOT, || 1).await, Some(1));
    }
}
