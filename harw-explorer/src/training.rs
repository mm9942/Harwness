//! Offline Explorer supervision over generated workspaces only.
//!
//! The host owns the read scope (one entire synthetic workspace) and tool
//! registration. Nothing here executes a tool or grants a permission.
//! The policy is the ReadWorkspace subset of ReadOnlyExplore. In particular
//! fs.grep is in-process regex search. Registry sources need a separate grant.
//! See harw-registry-defaults/src/profile.rs and harw-tool-{fs,explorer,deps}.

use crate::Relation;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

mod fixtures;
pub use fixtures::negative_actions;
#[cfg(test)]
mod tests;

/// The name and arguments of a Harw ToolCall. The trusted host supplies
/// the transient ID. Pin mode, bounds and filters in the canonical labels.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "name", content = "arguments", deny_unknown_fields)]
pub enum Call {
    #[serde(rename = "explore.tree")]
    Tree {
        path: String,
        depth: usize,
        include_ignored: bool,
    },
    #[serde(rename = "explore.find")]
    Find { query: String, limit: usize },
    #[serde(rename = "explore.relations")]
    Relations { project: String, kind: String },
    #[serde(rename = "deps.graph")]
    Graph { root: String, format: String },
    #[serde(rename = "fs.search")]
    Search {
        path: String,
        query: String,
        max_matches: usize,
    },
    #[serde(rename = "fs.grep")]
    Grep {
        path: String,
        pattern: String,
        glob: String,
        max_matches: usize,
    },
    #[serde(rename = "fs.read")]
    Read {
        path: String,
        offset: u64,
        max_bytes: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Flat,
    Packages,
    Services,
    Nested,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Split {
    Train,
    Development,
    HeldOutFamily,
    HeldOutRevision,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    Unique,
    Missing,
    Ambiguous,
}

/// The revision includes a moved provider and edits to the same consumer file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixtureId {
    pub family: Family,
    pub seed: u32,
    pub revised: bool,
    pub scenario: Scenario,
}

impl FixtureId {
    #[must_use]
    pub fn split(self) -> Split {
        match self.family {
            Family::Services => Split::Development,
            Family::Nested => Split::HeldOutFamily,
            Family::Flat | Family::Packages if self.revised => Split::HeldOutRevision,
            Family::Flat | Family::Packages => Split::Train,
        }
    }
}

/// Find the unique public function inside the named direct path dependency.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Goal {
    pub consumer: String,
    pub dependency: String,
    pub symbol: String,
}

/// Zero-based, half-open byte range in an unchanged UTF-8 fixture file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub path: String,
    pub start: usize,
    pub end: usize,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Found {
        relation: Box<Relation>,
        declaration: Span,
        definition: Span,
    },
    Abstain,
}

/// The oracle owns the source, teacher actions and answer. Do not pass this
/// object or its scenario to the learner. Only expose the current observation.
pub struct Fixture {
    id: FixtureId,
    files: BTreeMap<String, String>,
    goal: Goal,
    route: Vec<Call>,
    answer: Answer,
    edge: Relation,
    graph: Dependency,
}

impl Fixture {
    #[must_use]
    pub fn files(&self) -> &BTreeMap<String, String> {
        &self.files
    }

    #[must_use]
    pub fn teacher(&self) -> (&[Call], &Answer) {
        (&self.route, &self.answer)
    }

    /// Supply a private ordering mask independently of the public task.
    /// Evaluate paired masks (mask and !mask) to balance every position.
    #[must_use]
    pub fn start(&self, order_mask: u32) -> Navigation<'_> {
        Navigation {
            fixture: self,
            order_mask,
            step: 0,
        }
    }

    fn matches_source(&self, span: &Span) -> bool {
        !span.text.is_empty()
            && self
                .files
                .get(&span.path)
                .and_then(|s| s.get(span.start..span.end))
                == Some(span.text.as_str())
    }
}

/// One Cargo graph edge, using package names rather than directory paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dependency {
    pub package: String,
    pub dependency: String,
}

/// Opaque replay fence. The task label is intentionally private.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Turn {
    id: FixtureId,
    order_mask: u32,
    step: usize,
}

/// Navigation actions point to a member of this turn's frontier. An empty
/// frontier means submit an answer. History contains only accepted actions.
pub struct Observation<'a> {
    pub turn: Turn,
    pub goal: &'a Goal,
    pub history: &'a [Call],
    pub candidates: Vec<Call>,
    pub graph: Option<&'a Dependency>,
    pub relation: Option<&'a Relation>,
    pub reads: BTreeMap<&'a str, &'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejection {
    StaleTurn,
    BadPointer,
    WrongAction,
    WrongPhase,
    InvalidSource,
    WrongAnswer,
}

pub struct Navigation<'a> {
    fixture: &'a Fixture,
    order_mask: u32,
    step: usize,
}

impl<'a> Navigation<'a> {
    #[must_use]
    pub fn observe(&self) -> Observation<'a> {
        let f = self.fixture;
        let history = &f.route[..self.step];
        let mut candidates = Vec::new();
        if let Some(expected) = f.route.get(self.step) {
            candidates.push(expected.clone());
            // Same-tool distractors use only the goal or public constants.
            let mut other = expected.clone();
            let consumer = &f.goal.consumer;
            match &mut other {
                Call::Tree { path, .. }
                | Call::Graph { root: path, .. }
                | Call::Search { path, .. }
                | Call::Grep { path, .. } => path.clone_from(consumer),
                Call::Find { query, .. } => *query = "Cargo.lock".into(),
                Call::Relations { kind, .. } => *kind = "member".into(),
                Call::Read { path, .. } => {
                    *path = if path.ends_with("Cargo.toml") {
                        format!("{consumer}/src/lib.rs")
                    } else {
                        format!("{consumer}/Cargo.toml")
                    };
                }
            }
            candidates.push(other);
            if (self.order_mask >> self.step) & 1 != 0 {
                candidates.reverse();
            }
        }
        let reads = history
            .iter()
            .filter_map(|call| match call {
                Call::Read { path, .. } => f.files.get(path).map(|s| (path.as_str(), s.as_str())),
                _ => None,
            })
            .collect();
        Observation {
            turn: Turn {
                id: f.id,
                order_mask: self.order_mask,
                step: self.step,
            },
            goal: &f.goal,
            history,
            reads,
            graph: history
                .iter()
                .any(|c| matches!(c, Call::Graph { .. }))
                .then_some(&f.graph),
            relation: history
                .iter()
                .any(|c| matches!(c, Call::Relations { .. }))
                .then_some(&f.edge),
            candidates,
        }
    }

    fn check(&self, turn: Turn) -> Result<(), Rejection> {
        if turn.id != self.fixture.id || turn.order_mask != self.order_mask || turn.step != self.step
        {
            return Err(Rejection::StaleTurn);
        }
        Ok(())
    }

    /// Only the exact canonical name and full arguments can advance the
    /// trace. A registered tool alone never authorizes an arbitrary path.
    pub fn submit(&mut self, turn: Turn, wire: Value) -> Result<(), Rejection> {
        self.check(turn)?;
        let expected = self
            .fixture
            .route
            .get(self.step)
            .ok_or(Rejection::WrongPhase)?;
        if serde_json::to_value(expected).map_err(|_| Rejection::WrongAction)? != wire {
            return Err(Rejection::WrongAction);
        }
        self.step += 1;
        Ok(())
    }

    /// A learner can return a zero-based pointer instead of generating JSON.
    pub fn select(&mut self, turn: Turn, index: usize) -> Result<(), Rejection> {
        self.check(turn)?;
        let state = self.observe();
        let chosen = state.candidates.get(index).ok_or(Rejection::BadPointer)?;
        if self.fixture.route.get(self.step) != Some(chosen) {
            return Err(Rejection::WrongAction);
        }
        self.step += 1;
        Ok(())
    }

    /// Only report complete answers. Ambiguous or absent definitions have
    /// exactly one valid outcome, abstention without any evidence.
    pub fn finish(&self, turn: Turn, answer: &Answer) -> Result<(), Rejection> {
        self.check(turn)?;
        if self.step != self.fixture.route.len() {
            return Err(Rejection::WrongPhase);
        }
        if let Answer::Found {
            declaration,
            definition,
            ..
        } = answer
            && !(self.fixture.matches_source(declaration)
                && self.fixture.matches_source(definition))
        {
            return Err(Rejection::InvalidSource);
        }
        if answer != &self.fixture.answer {
            return Err(Rejection::WrongAnswer);
        }
        Ok(())
    }
}
