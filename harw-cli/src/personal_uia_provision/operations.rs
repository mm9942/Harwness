//! Durable record of every confirmed creation, update or retirement. A change
//! is stored here before anything happens, so a repeated request finds its own
//! row and never acts twice. An unfinished row is never dropped and is never
//! continued without an explicit request of the same device.

use std::{fs::File, num::NonZeroU64};

use harw_protocol::uia::{
    AssistantProvisioningChange as Change, AssistantProvisioningRefusal as Refusal, DefinitionRef,
};
use harw_session_host::HostError;
use harw_types::{ContentDigest, DeviceId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::files::{self, digest};

/// Never start this name with a prefix that blocks a retirement.
const FILE: &str = "provisioning-operations-v1.json";
const ROWS: usize = 64;

/// What the reviewed change was based on. The worker compares it again.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Basis {
    Create {
        profile: String,
        definition: DefinitionRef,
        /// Display name of the installed definition.
        name: String,
    },
    Retire {
        profile: String,
        record: ContentDigest,
        inventory: ContentDigest,
    },
    Migrate {
        profile: String,
        record: ContentDigest,
        /// The definition after the change, on the next revision.
        definition: DefinitionRef,
    },
}

impl Basis {
    pub(super) fn profile(&self) -> &str {
        match self {
            Self::Create { profile, .. }
            | Self::Retire { profile, .. }
            | Self::Migrate { profile, .. } => profile,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum State {
    /// Confirmed and not finished. Parts of it can already have taken effect.
    Accepted {
        /// The confirmed change can no longer finish as reviewed, for example
        /// because new work is open. A new review may replace it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stopped: bool,
    },
    Applied {
        instance: String,
        definition: DefinitionRef,
        config_revision: NonZeroU64,
        receipt: ContentDigest,
    },
    /// Nothing was done.
    Refused { reason: Refusal },
    /// The basis changed, so this exact change was not carried out.
    Changed,
}

impl State {
    pub(super) const ACCEPTED: Self = Self::Accepted { stopped: false };

    fn finished(&self) -> bool {
        !matches!(self, Self::Accepted { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Operation {
    pub(super) device: DeviceId,
    /// Digest of the authenticated owner scope.
    pub(super) owner: ContentDigest,
    pub(super) request_id: String,
    pub(super) change: Change,
    /// The used review, so it can never start a second change.
    review: ContentDigest,
    /// Decides the identifiers of a new assistant.
    pub(super) seed: ContentDigest,
    pub(super) basis: Basis,
    accepted_at: Timestamp,
    pub(super) state: State,
}

impl Operation {
    pub(super) fn accepted(
        (device, owner): (&DeviceId, ContentDigest),
        request_id: &str,
        change: &Change,
        review: ContentDigest,
        basis: Basis,
    ) -> Result<Self, HostError> {
        let seed = digest(&(
            "harw.personal-uia.provisioning-operation/v1",
            owner,
            device,
            request_id,
            digest(change)?,
            review,
        ))?;
        Ok(Self {
            device: device.clone(),
            owner,
            request_id: request_id.to_owned(),
            change: change.clone(),
            review,
            seed,
            basis,
            accepted_at: Timestamp::now(),
            state: State::ACCEPTED,
        })
    }

    /// A row belongs to exactly one device of one owner.
    fn belongs(&self, device: &DeviceId, owner: ContentDigest) -> bool {
        self.device == *device && self.owner == owner
    }

    fn is(&self, other: &Self) -> bool {
        self.belongs(&other.device, other.owner) && self.request_id == other.request_id
    }
}

/// Whether two changes would act on the same thing. The epoch of the host is
/// left out, because an unfinished change outlives a restart.
fn same_target(left: &Change, right: &Change) -> bool {
    match (left, right) {
        (
            Change::Create {
                definition, name, ..
            },
            Change::Create {
                definition: other,
                name: other_name,
                ..
            },
        ) => definition == other && name == other_name,
        (
            Change::Retire { subject, .. } | Change::Migrate { subject, .. },
            Change::Retire { subject: other, .. } | Change::Migrate { subject: other, .. },
        ) => subject.instance.key == other.instance.key,
        _ => false,
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rows {
    version: u8,
    /// In the order in which they were accepted.
    rows: Vec<Operation>,
}

impl Rows {
    fn load(remote: &File) -> Result<Self, HostError> {
        let Some(data) = files::load::<Self>(remote, FILE)? else {
            return Ok(Self {
                version: 1,
                rows: Vec::new(),
            });
        };
        let valid = data.version == 1
            && data.rows.len() <= ROWS
            && data
                .rows
                .iter()
                .enumerate()
                .all(|(index, row)| !data.rows[..index].iter().any(|other| other.is(row)));
        valid.then_some(data).ok_or_else(files::unreadable)
    }

    fn find(
        &self,
        device: &DeviceId,
        owner: ContentDigest,
        request_id: &str,
    ) -> Option<&Operation> {
        self.rows
            .iter()
            .find(|row| row.belongs(device, owner) && row.request_id == request_id)
    }

    /// Another change already uses this review or still acts on the target.
    fn conflicts(&self, next: &Operation) -> bool {
        self.rows.iter().any(|row| {
            row.review == next.review
                || (row.owner == next.owner
                    && row.state == State::ACCEPTED
                    && same_target(&row.change, &next.change))
        })
    }

    fn add(&mut self, next: Operation) -> Result<(), HostError> {
        // Only a new review can finish a stopped change, and this is it.
        for row in &mut self.rows {
            if row.owner == next.owner
                && row.state == (State::Accepted { stopped: true })
                && same_target(&row.change, &next.change)
            {
                row.state = State::Changed;
            }
        }
        while self.rows.len() >= ROWS {
            let oldest = self
                .rows
                .iter()
                .position(|row| row.state.finished())
                .ok_or_else(|| {
                    HostError::Busy("Zu viele unfertige Änderungen an persönlichen UIAs.".into())
                })?;
            self.rows.remove(oldest);
        }
        self.rows.push(next);
        Ok(())
    }
}

/// The stored row of this device. It takes no lock and changes nothing.
pub(super) fn stored(
    remote: &File,
    device: &DeviceId,
    owner: ContentDigest,
    request_id: &str,
) -> Result<Option<Operation>, HostError> {
    Ok(Rows::load(remote)?.find(device, owner, request_id).cloned())
}

/// The request to check first: the newest unfinished one, otherwise the newest.
pub(super) fn latest(
    remote: &File,
    device: &DeviceId,
    owner: ContentDigest,
) -> Result<Option<String>, HostError> {
    let data = Rows::load(remote)?;
    let own = || {
        data.rows
            .iter()
            .rev()
            .filter(|row| row.belongs(device, owner))
    };
    Ok(own()
        .find(|row| !row.state.finished())
        .or_else(|| own().next())
        .map(|row| row.request_id.clone()))
}

/// Exclusive access for one acceptance or one result.
pub(super) struct Ledger<'a> {
    remote: &'a File,
    data: Rows,
    _lock: File,
}

impl<'a> Ledger<'a> {
    pub(super) fn open(remote: &'a File) -> Result<Self, HostError> {
        let lock = files::exclusive(remote, FILE)?;
        Ok(Self {
            remote,
            data: Rows::load(remote)?,
            _lock: lock,
        })
    }

    pub(super) fn find(
        &self,
        device: &DeviceId,
        owner: ContentDigest,
        request_id: &str,
    ) -> Option<&Operation> {
        self.data.find(device, owner, request_id)
    }

    pub(super) fn conflicts(&self, next: &Operation) -> bool {
        self.data.conflicts(next)
    }

    /// After an error the row can still be stored, so nothing may start.
    pub(super) fn accept(
        mut self,
        next: Operation,
        authorized: impl FnOnce() -> bool,
    ) -> Result<(), HostError> {
        if self.conflicts(&next)
            || self
                .find(&next.device, next.owner, &next.request_id)
                .is_some()
        {
            return Err(HostError::Revoked);
        }
        self.data.add(next)?;
        files::save(self.remote, FILE, &self.data, authorized)
    }

    /// Store the result of an accepted change. A finished row never changes.
    pub(super) fn settle(mut self, operation: &Operation, state: State) -> Result<(), HostError> {
        let row = self
            .data
            .rows
            .iter_mut()
            .find(|row| row.is(operation))
            .ok_or(HostError::NotFound)?;
        if row.state.finished() || row.state == state {
            return Ok(());
        }
        row.state = state;
        files::save(self.remote, FILE, &self.data, || true)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::{os::unix::fs::PermissionsExt as _, path::Path};

    use harw_protocol::uia::{
        AssistantDefinitionChoice, AssistantInstanceId, AssistantInstanceKey, AssistantInstanceRef,
        AssistantProvisioningSubject, AssistantScope, CoordinatorRef,
    };
    use harw_types::{NodeId, TenantId};

    use super::*;
    use crate::{
        personal_uia_provision::{open_private, setup_instance_id},
        test_support::{TestResult, ctx, some_or},
    };

    pub(in super::super) fn instance(id: &str, epoch: u64) -> TestResult<AssistantInstanceRef> {
        let node = NodeId::try_from_str("host").map_err(ctx("node"))?;
        Ok(AssistantInstanceRef {
            key: AssistantInstanceKey {
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("tenant").map_err(ctx("tenant"))?,
                    user_id: "owner".into(),
                },
                instance_id: AssistantInstanceId::parse(id).map_err(ctx("instance"))?,
            },
            coordinator: CoordinatorRef {
                node,
                key_fingerprint: [1; 32],
                epoch: some_or(NonZeroU64::new(epoch), "epoch")?,
            },
        })
    }

    pub(in super::super) fn definition() -> DefinitionRef {
        DefinitionRef {
            id: "fixture.agent.personal@1".into(),
            revision: NonZeroU64::MIN,
            digest: ContentDigest::of(b"definition"),
        }
    }

    pub(in super::super) fn create(name: &str, epoch: u64) -> TestResult<Change> {
        let definition = definition();
        Ok(Change::Create {
            definition: AssistantDefinitionChoice {
                id: definition.id,
                digest: definition.digest,
            },
            name: name.into(),
            model: None,
            coordinator: instance("speaker", epoch)?.coordinator,
        })
    }

    fn retire(id: &str) -> TestResult<Change> {
        Ok(Change::Retire {
            subject: AssistantProvisioningSubject {
                instance: instance(id, 1)?,
                definition: definition(),
                config_revision: NonZeroU64::MIN,
            },
            open_work: Vec::new(),
        })
    }

    fn migrate(id: &str) -> TestResult<(Change, Basis)> {
        let from = definition();
        let to = DefinitionRef {
            revision: some_or(from.revision.checked_add(1), "revision")?,
            digest: ContentDigest::of(b"next definition"),
            ..from.clone()
        };
        let change = Change::Migrate {
            subject: AssistantProvisioningSubject {
                instance: instance(id, 1)?,
                definition: from,
                config_revision: NonZeroU64::MIN,
            },
            target: AssistantDefinitionChoice {
                id: to.id.clone(),
                digest: to.digest,
            },
        };
        let basis = Basis::Migrate {
            profile: "default".into(),
            record: ContentDigest::of(b"record"),
            definition: to,
        };
        Ok((change, basis))
    }

    fn operation(request: &str, change: Change, review: &str) -> TestResult<Operation> {
        let device = DeviceId::try_from_str("phone").map_err(ctx("device"))?;
        Operation::accepted(
            (&device, ContentDigest::of(b"owner")),
            request,
            &change,
            ContentDigest::of(review.as_bytes()),
            Basis::Create {
                profile: "default".into(),
                definition: definition(),
                name: "Personal".into(),
            },
        )
        .map_err(ctx("operation"))
    }

    fn directory(root: &Path) -> TestResult<File> {
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))
            .map_err(ctx("private root"))?;
        open_private(root).map_err(ctx("open root"))
    }

    fn accept(remote: &File, next: &Operation) -> Result<(), HostError> {
        Ledger::open(remote)?.accept(next.clone(), || true)
    }

    fn state(remote: &File, row: &Operation) -> TestResult<Option<State>> {
        Ok(stored(remote, &row.device, row.owner, &row.request_id)
            .map_err(ctx("stored row"))?
            .map(|row| row.state))
    }

    #[test]
    fn a_repeated_request_keeps_one_row_and_one_identity() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("root"))?;
        let remote = directory(root.path())?;
        let first = operation("request-1", create("Mira", 1)?, "one")?;
        accept(&remote, &first).map_err(ctx("accept"))?;
        // The ledger refuses a second row, so the caller reports the first.
        assert!(accept(&remote, &first).is_err());
        let again = operation("request-1", create("Mira", 1)?, "one")?;
        assert_eq!(again.seed, first.seed);
        assert_eq!(
            setup_instance_id(again.seed).map_err(ctx("identity"))?,
            setup_instance_id(first.seed).map_err(ctx("identity"))?
        );
        let other = operation("request-2", create("Mira", 1)?, "one")?;
        assert_ne!(other.seed, first.seed);
        assert_eq!(Rows::load(&remote).map_err(ctx("rows"))?.rows.len(), 1);
        Ok(())
    }

    #[test]
    fn an_update_is_stored_and_blocks_a_retirement_of_the_same_assistant() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("root"))?;
        let remote = directory(root.path())?;
        let (change, basis) = migrate("assistant-1")?;
        let mut first = operation("request-1", change, "one")?;
        first.basis = basis;
        assert_eq!(first.basis.profile(), "default");
        accept(&remote, &first).map_err(ctx("accept"))?;
        let row = stored(&remote, &first.device, first.owner, "request-1")
            .map_err(ctx("stored row"))?;
        assert!(row.as_ref() == Some(&first));
        let ledger = Ledger::open(&remote).map_err(ctx("ledger"))?;
        assert!(ledger.conflicts(&operation("request-2", retire("assistant-1")?, "two")?));
        assert!(ledger.conflicts(&operation("request-3", migrate("assistant-1")?.0, "three")?));
        assert!(!ledger.conflicts(&operation("request-4", retire("assistant-2")?, "four")?));
        Ok(())
    }

    #[test]
    fn a_used_review_and_an_unfinished_target_block_another_change() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("root"))?;
        let remote = directory(root.path())?;
        let first = operation("request-1", create("Mira", 1)?, "one")?;
        accept(&remote, &first).map_err(ctx("accept"))?;
        let conflicts = |next: &Operation| -> TestResult<bool> {
            Ok(Ledger::open(&remote)
                .map_err(ctx("ledger"))?
                .conflicts(next))
        };
        assert!(conflicts(&operation(
            "request-2",
            retire("other")?,
            "one"
        )?)?);
        // The same creation after a restart is still the unfinished one.
        assert!(conflicts(&operation(
            "request-3",
            create("Mira", 2)?,
            "two"
        )?)?);
        assert!(!conflicts(&operation(
            "request-4",
            create("Nora", 1)?,
            "three"
        )?)?);
        let retiring = operation("request-5", retire("old")?, "four")?;
        accept(&remote, &retiring).map_err(ctx("accept retirement"))?;
        assert!(conflicts(&operation("request-6", retire("old")?, "five")?)?);
        Ledger::open(&remote)
            .and_then(|ledger| ledger.settle(&first, State::Changed))
            .map_err(ctx("settle"))?;
        assert!(!conflicts(&operation(
            "request-7",
            create("Mira", 1)?,
            "six"
        )?)?);
        Ok(())
    }

    #[test]
    fn a_stopped_change_can_be_replaced_by_a_new_review() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("root"))?;
        let remote = directory(root.path())?;
        let first = operation("request-1", retire("old")?, "one")?;
        accept(&remote, &first).map_err(ctx("accept"))?;
        Ledger::open(&remote)
            .and_then(|ledger| ledger.settle(&first, State::Accepted { stopped: true }))
            .map_err(ctx("stop"))?;
        let second = operation("request-2", retire("old")?, "two")?;
        accept(&remote, &second).map_err(ctx("accept the new review"))?;
        assert!(state(&remote, &first)? == Some(State::Changed));
        assert!(state(&remote, &second)? == Some(State::ACCEPTED));
        Ok(())
    }

    #[test]
    fn a_finished_row_never_changes_and_stays_private_to_its_device() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("root"))?;
        let remote = directory(root.path())?;
        let row = operation("request-1", create("Mira", 1)?, "one")?;
        accept(&remote, &row).map_err(ctx("accept"))?;
        assert!(state(&remote, &row)? == Some(State::ACCEPTED));
        for next in [State::Changed, State::ACCEPTED] {
            Ledger::open(&remote)
                .and_then(|ledger| ledger.settle(&row, next))
                .map_err(ctx("settle"))?;
            assert!(state(&remote, &row)? == Some(State::Changed));
        }
        let tablet = DeviceId::try_from_str("tablet").map_err(ctx("device"))?;
        let find = |device: &DeviceId, owner| {
            stored(&remote, device, owner, "request-1").map_err(ctx("lookup"))
        };
        assert!(find(&tablet, row.owner)?.is_none());
        assert!(find(&row.device, ContentDigest::of(b"other"))?.is_none());
        assert!(find(&row.device, row.owner)?.is_some());
        Ok(())
    }

    #[test]
    fn only_finished_rows_make_room() -> TestResult {
        let mut data = Rows {
            version: 1,
            rows: Vec::new(),
        };
        for index in 0..ROWS {
            data.add(operation(
                &format!("request-{index}"),
                create(&format!("Name {index}"), 1)?,
                &format!("review-{index}"),
            )?)
            .map_err(ctx("fill"))?;
        }
        let next = operation("next", create("Next", 1)?, "next")?;
        assert!(matches!(data.add(next.clone()), Err(HostError::Busy(_))));
        assert_eq!(data.rows.len(), ROWS);
        data.rows[5].state = State::Changed;
        data.add(next).map_err(ctx("make room"))?;
        assert_eq!(data.rows.len(), ROWS);
        assert!(!data.rows.iter().any(|row| row.request_id == "request-5"));
        assert!(data.rows.iter().any(|row| row.request_id == "request-0"));
        Ok(())
    }

    #[test]
    fn the_newest_unfinished_request_is_named_first() -> TestResult {
        let root = tempfile::tempdir().map_err(ctx("root"))?;
        let remote = directory(root.path())?;
        let device = DeviceId::try_from_str("phone").map_err(ctx("device"))?;
        let owner = ContentDigest::of(b"owner");
        let newest = || latest(&remote, &device, owner).map_err(ctx("latest"));
        assert!(newest()?.is_none());
        let first = operation("request-1", create("Mira", 1)?, "one")?;
        let second = operation("request-2", create("Nora", 1)?, "two")?;
        accept(&remote, &first).map_err(ctx("first"))?;
        accept(&remote, &second).map_err(ctx("second"))?;
        assert_eq!(newest()?.as_deref(), Some("request-2"));
        for (row, expected) in [(&second, "request-1"), (&first, "request-2")] {
            Ledger::open(&remote)
                .and_then(|ledger| ledger.settle(row, State::Changed))
                .map_err(ctx("settle"))?;
            assert_eq!(newest()?.as_deref(), Some(expected));
        }
        Ok(())
    }
}
