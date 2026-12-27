use super::{NamespaceGeneration, NamespacePath};
use crate::JobScopeId;
use serde::{Deserialize, Serialize};

/// The exact scoped address of one namespace incarnation. An authority adapter
/// must validate and grant access; constructing a value never grants authority.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeNamespace {
    scope: JobScopeId,
    path: NamespacePath,
    generation: NamespaceGeneration,
}
impl RuntimeNamespace {
    #[must_use]
    pub fn new(scope: JobScopeId, path: NamespacePath, generation: NamespaceGeneration) -> Self {
        Self {
            scope,
            path,
            generation,
        }
    }
    #[must_use]
    pub fn scope(&self) -> &JobScopeId {
        &self.scope
    }
    #[must_use]
    pub fn path(&self) -> &NamespacePath {
        &self.path
    }
    #[must_use]
    pub fn generation(&self) -> NamespaceGeneration {
        self.generation
    }
    /// A structural same-scope ancestor relation, not evidence that either
    /// generation is live or that the caller may delegate/execute anything.
    #[must_use]
    pub fn is_ancestor_path_of(&self, other: &Self) -> bool {
        self.scope == other.scope && self.path.is_ancestor_of(&other.path)
    }
}
