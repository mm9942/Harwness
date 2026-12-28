use harw_job_core::{
    JobScopeId, NamespaceError, NamespaceGeneration, NamespacePath, NamespaceSegment,
    RuntimeNamespace,
};
use std::{collections::BTreeMap, fmt, num::NonZeroUsize, sync::Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespaceRegistryError {
    InvalidPath(NamespaceError),
    StaleNamespace,
    AlreadyActive,
    StillDraining,
    DescendantsStillDraining,
    CapacityExhausted,
    GenerationExhausted,
    Poisoned,
}
impl fmt::Display for NamespaceRegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath(error) => write!(f, "{error}"),
            Self::StaleNamespace => f.write_str("namespace is not current"),
            Self::AlreadyActive => f.write_str("namespace already active"),
            Self::StillDraining => f.write_str("namespace is still draining"),
            Self::DescendantsStillDraining => {
                f.write_str("namespace descendants are still draining")
            }
            Self::CapacityExhausted => f.write_str("namespace registry capacity exhausted"),
            Self::GenerationExhausted => f.write_str("namespace generation exhausted"),
            Self::Poisoned => f.write_str("namespace registry state unavailable"),
        }
    }
}
impl std::error::Error for NamespaceRegistryError {}
impl From<NamespaceError> for NamespaceRegistryError {
    fn from(error: NamespaceError) -> Self {
        Self::InvalidPath(error)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Active,
    Draining,
    Retired,
}

#[derive(Debug)]
struct Row {
    identity: RuntimeNamespace,
    state: State,
}
type Address = (JobScopeId, NamespacePath);

/// The runtime-owner's logical namespace directory. A short synchronous mutex
/// provides atomic check-and-update for registration and subtree retirement;
/// it is never held across an await and no work or callbacks run under it.
#[derive(Debug)]
pub struct NamespaceRegistry {
    rows: Mutex<BTreeMap<Address, Row>>,
    capacity: NonZeroUsize,
}
impl NamespaceRegistry {
    #[must_use]
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            rows: Mutex::new(BTreeMap::new()),
            capacity,
        }
    }
    /// Register a root for an already admitted authority scope.
    pub fn register_root(
        &self,
        scope: JobScopeId,
        segment: NamespaceSegment,
    ) -> Result<RuntimeNamespace, NamespaceRegistryError> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| NamespaceRegistryError::Poisoned)?;
        self.register(&mut rows, scope, NamespacePath::root(segment))
    }
    /// Register a direct child only below this exact live parent incarnation.
    pub fn register_child(
        &self,
        parent: &RuntimeNamespace,
        segment: NamespaceSegment,
    ) -> Result<RuntimeNamespace, NamespaceRegistryError> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| NamespaceRegistryError::Poisoned)?;
        if !current(&rows, parent) {
            return Err(NamespaceRegistryError::StaleNamespace);
        }
        self.register(
            &mut rows,
            parent.scope().clone(),
            parent.path().child(segment)?,
        )
    }
    fn register(
        &self,
        rows: &mut BTreeMap<Address, Row>,
        scope: JobScopeId,
        path: NamespacePath,
    ) -> Result<RuntimeNamespace, NamespaceRegistryError> {
        let key = (scope.clone(), path.clone());
        let generation = match rows.get(&key) {
            Some(row) if row.state == State::Active => {
                return Err(NamespaceRegistryError::AlreadyActive);
            }
            Some(row) if row.state == State::Draining => {
                return Err(NamespaceRegistryError::StillDraining);
            }
            Some(row) => row
                .identity
                .generation()
                .next()
                .ok_or(NamespaceRegistryError::GenerationExhausted)?,
            None if rows.len() >= self.capacity.get() => {
                return Err(NamespaceRegistryError::CapacityExhausted);
            }
            None => NamespaceGeneration::INITIAL,
        };
        let identity = RuntimeNamespace::new(scope, path, generation);
        rows.insert(
            key,
            Row {
                identity: identity.clone(),
                state: State::Active,
            },
        );
        Ok(identity)
    }
    /// Check exact live identity, not merely path ancestry.
    pub fn is_current(&self, namespace: &RuntimeNamespace) -> Result<bool, NamespaceRegistryError> {
        let rows = self
            .rows
            .lock()
            .map_err(|_| NamespaceRegistryError::Poisoned)?;
        Ok(current(&rows, namespace))
    }
    /// Fence the exact active namespace and its descendants immediately.
    /// Return active/draining identities deepest-first for the trusted manager
    /// to cancel and drain. Replacement cannot be registered until explicit
    /// confirmation, not merely after this logical fence.
    pub fn retire_subtree(
        &self,
        root: &RuntimeNamespace,
    ) -> Result<Vec<RuntimeNamespace>, NamespaceRegistryError> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| NamespaceRegistryError::Poisoned)?;
        if !current(&rows, root) {
            return Err(NamespaceRegistryError::StaleNamespace);
        }
        let mut retired = Vec::new();
        for row in rows.values_mut() {
            if row.state != State::Retired
                && (&row.identity == root || root.is_ancestor_path_of(&row.identity))
            {
                row.state = State::Draining;
                retired.push(row.identity.clone());
            }
        }
        retired.sort_by_key(|namespace| std::cmp::Reverse(namespace.path().depth()));
        Ok(retired)
    }

    /// Confirm one exact draining generation after the runtime owner has
    /// independently proved its work stopped. Children must settle before
    /// their parent; this method itself neither signals nor verifies processes.
    pub fn confirm_drained(
        &self,
        namespace: &RuntimeNamespace,
    ) -> Result<(), NamespaceRegistryError> {
        let mut rows = self
            .rows
            .lock()
            .map_err(|_| NamespaceRegistryError::Poisoned)?;
        let key = (namespace.scope().clone(), namespace.path().clone());
        if !rows
            .get(&key)
            .is_some_and(|row| row.state == State::Draining && &row.identity == namespace)
        {
            return Err(NamespaceRegistryError::StaleNamespace);
        }
        if rows
            .values()
            .any(|row| row.state != State::Retired && namespace.is_ancestor_path_of(&row.identity))
        {
            return Err(NamespaceRegistryError::DescendantsStillDraining);
        }
        let row = rows
            .get_mut(&key)
            .ok_or(NamespaceRegistryError::StaleNamespace)?;
        row.state = State::Retired;
        Ok(())
    }
}
fn current(rows: &BTreeMap<Address, Row>, namespace: &RuntimeNamespace) -> bool {
    rows.get(&(namespace.scope().clone(), namespace.path().clone()))
        .is_some_and(|row| row.state == State::Active && &row.identity == namespace)
}
