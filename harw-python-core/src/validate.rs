//! Bounded validation of a draft against a catalog and the host's limits.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use crate::PyError;
use crate::ids::{ArgName, FileRef, OperationId, StepId};
use crate::ir::{
    ArgType, ExecutionBounds, GraphBounds, OperationCatalog, OperationContract, PyNode,
    PyPlanDraft, ResourceBounds,
};
use crate::value::{ArgValue, ArtifactRef, Expr, Literal, ValueRef, ValueType};

/// Deepest expression nesting that any configuration can allow.
///
/// The JSON parser stops at 128 levels and an expression level costs two, so
/// this leaves room for a store that wraps the draft.
pub const MAX_EXPRESSION_DEPTH: u32 = 48;

/// A draft that satisfies the schema, the catalog and the limits it was
/// checked with.
///
/// It carries no authority, and it is not bound to real content yet: files
/// are still requests. Only [`validate`] creates one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedDraft {
    draft: PyPlanDraft,
    contracts: BTreeMap<OperationId, OperationContract>,
    files: BTreeSet<FileRef>,
    artifacts: BTreeSet<ArtifactRef>,
    order: Vec<StepId>,
}

impl CheckedDraft {
    /// The draft as it was checked.
    #[must_use]
    pub const fn draft(&self) -> &PyPlanDraft {
        &self.draft
    }

    /// The contract of every used operation, as the catalog stated it.
    #[must_use]
    pub const fn contracts(&self) -> &BTreeMap<OperationId, OperationContract> {
        &self.contracts
    }

    /// The workspace files the plan asks to read.
    #[must_use]
    pub const fn requested_files(&self) -> &BTreeSet<FileRef> {
        &self.files
    }

    /// The stored artifacts the plan asks to read, with the content the draft
    /// claims for them. The host has to compare each one with its store.
    #[must_use]
    pub const fn requested_artifacts(&self) -> &BTreeSet<ArtifactRef> {
        &self.artifacts
    }

    /// Step ids so that every step comes after the ones it waits for. Steps
    /// that could swap are ordered by id, so equal graphs get equal orders.
    #[must_use]
    pub fn execution_order(&self) -> &[StepId] {
        &self.order
    }
}

/// Checks a draft.
///
/// The work is bounded by `bounds.graph`; nothing is executed or opened.
///
/// # Errors
/// The first [`PyError`] found.
pub fn validate<C: OperationCatalog + ?Sized>(
    draft: PyPlanDraft,
    catalog: &C,
    bounds: &ExecutionBounds,
) -> Result<CheckedDraft, PyError> {
    let limits = &bounds.graph;
    if draft.nodes.is_empty() {
        return Err(PyError::EmptyPlan);
    }
    at_most("steps", draft.nodes.len(), limits.max_steps)?;
    at_most("outputs", draft.outputs.len(), limits.max_outputs)?;
    check_resources(&draft.requested_bounds, &bounds.resources)?;

    let mut nodes = BTreeMap::new();
    for node in &draft.nodes {
        if nodes.insert(&node.id, node).is_some() {
            return Err(PyError::DuplicateStep {
                step: node.id.clone(),
            });
        }
    }
    let contracts = used_contracts(&draft.nodes, catalog)?;

    let mut files = BTreeSet::new();
    let mut artifacts = BTreeSet::new();
    let mut waits_for = BTreeMap::new();
    for node in &draft.nodes {
        let contract = contract_of(node, &contracts)?;
        check_inputs(node, contract, &nodes, &contracts, &mut files)?;
        claim_artifacts(node, &mut artifacts)?;
        check_args(node, contract, limits)?;
        waits_for.insert(&node.id, dependencies(node, &nodes)?);
    }
    let order = execution_order(&waits_for, limits)?;
    check_outputs(&draft, &nodes, &contracts, &files)?;
    // Last, because encoding recurses and the expression depth is known now.
    check_encoded_size(&draft, limits)?;

    Ok(CheckedDraft {
        draft,
        contracts,
        files,
        artifacts,
        order,
    })
}

fn at_most(what: &'static str, count: usize, limit: u32) -> Result<(), PyError> {
    let limit = u64::from(limit);
    if u64::try_from(count).is_ok_and(|count| count <= limit) {
        Ok(())
    } else {
        Err(PyError::LimitExceeded { what, limit })
    }
}

fn check_resources(requested: &ResourceBounds, allowed: &ResourceBounds) -> Result<(), PyError> {
    // Destructured so that a new field cannot be forgotten here.
    let ResourceBounds {
        wall_time_ms,
        cpu_time_ms,
        memory_bytes,
        output_bytes,
        max_processes,
        max_parallel_steps,
    } = *requested;
    let pairs = [
        ("wall time", wall_time_ms.get(), allowed.wall_time_ms.get()),
        ("cpu time", cpu_time_ms.get(), allowed.cpu_time_ms.get()),
        ("memory", memory_bytes.get(), allowed.memory_bytes.get()),
        (
            "output size",
            output_bytes.get(),
            allowed.output_bytes.get(),
        ),
        (
            "number of processes",
            max_processes.get().into(),
            allowed.max_processes.get().into(),
        ),
        (
            "number of parallel steps",
            max_parallel_steps.get().into(),
            allowed.max_parallel_steps.get().into(),
        ),
    ];
    for (what, requested, allowed) in pairs {
        if requested > allowed {
            return Err(PyError::ResourceExceeded {
                what,
                requested,
                allowed,
            });
        }
    }
    Ok(())
}

fn used_contracts<C: OperationCatalog + ?Sized>(
    nodes: &[PyNode],
    catalog: &C,
) -> Result<BTreeMap<OperationId, OperationContract>, PyError> {
    let mut contracts = BTreeMap::new();
    for node in nodes {
        let operation = &node.operation;
        if contracts.contains_key(operation) {
            continue;
        }
        let contract = catalog
            .contract(operation)
            .ok_or_else(|| unknown_operation(node))?;
        if contract.id() != operation {
            return Err(PyError::CatalogMismatch {
                operation: operation.clone(),
            });
        }
        contracts.insert(operation.clone(), contract.clone());
    }
    Ok(contracts)
}

fn unknown_operation(node: &PyNode) -> PyError {
    PyError::UnknownOperation {
        step: node.id.clone(),
        operation: node.operation.clone(),
    }
}

fn contract_of<'a>(
    node: &PyNode,
    contracts: &'a BTreeMap<OperationId, OperationContract>,
) -> Result<&'a OperationContract, PyError> {
    contracts
        .get(&node.operation)
        .ok_or_else(|| unknown_operation(node))
}

fn check_inputs(
    node: &PyNode,
    contract: &OperationContract,
    nodes: &BTreeMap<&StepId, &PyNode>,
    contracts: &BTreeMap<OperationId, OperationContract>,
    files: &mut BTreeSet<FileRef>,
) -> Result<(), PyError> {
    for (name, value) in &node.inputs {
        let spec = contract
            .inputs()
            .get(name)
            .ok_or_else(|| unknown_parameter(node, name))?;
        let found = match value {
            ValueRef::Literal(literal) => ValueType::Scalar(literal.scalar_type()),
            ValueRef::File(file) => {
                files.insert(file.clone());
                ValueType::File
            }
            ValueRef::Artifact(_) => ValueType::Artifact,
            ValueRef::Step(step) => contract_of(find_step(node, step, nodes)?, contracts)?.output(),
            ValueRef::Live(_) => {
                return Err(PyError::LiveObjectRefused {
                    step: node.id.clone(),
                });
            }
        };
        if !spec.accepts.contains(&found) {
            return Err(type_mismatch(node, name));
        }
    }
    let missing = contract
        .inputs()
        .values()
        .find(|spec| spec.required && !node.inputs.contains_key(&spec.name));
    match missing {
        Some(spec) => Err(missing_parameter(node, &spec.name)),
        None => Ok(()),
    }
}

/// Collects the stored artifacts of a step. One version has one content.
fn claim_artifacts(node: &PyNode, claimed: &mut BTreeSet<ArtifactRef>) -> Result<(), PyError> {
    for value in node.inputs.values() {
        let ValueRef::Artifact(artifact) = value else {
            continue;
        };
        let differs = |other: &ArtifactRef| {
            other.id == artifact.id && other.version == artifact.version && other != artifact
        };
        if claimed.iter().any(differs) {
            return Err(PyError::ArtifactConflict {
                step: node.id.clone(),
                artifact: artifact.id.clone(),
            });
        }
        claimed.insert(artifact.clone());
    }
    Ok(())
}

/// Checks the length of the compact JSON form without keeping it.
fn check_encoded_size(draft: &PyPlanDraft, limits: &GraphBounds) -> Result<(), PyError> {
    struct Counter(usize);

    impl io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let too_long = || PyError::LimitExceeded {
        what: "draft bytes",
        limit: limits.max_draft_bytes.into(),
    };
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, draft).map_err(|_| too_long())?;
    at_most("draft bytes", counter.0, limits.max_draft_bytes)
}

fn check_args(
    node: &PyNode,
    contract: &OperationContract,
    limits: &GraphBounds,
) -> Result<(), PyError> {
    let mut size = 0;
    for value in node.inputs.values() {
        size += input_size(value);
    }
    for (name, value) in &node.args {
        let spec = contract
            .args()
            .get(name)
            .ok_or_else(|| unknown_parameter(node, name))?;
        size += match (spec.ty, value) {
            (ArgType::Scalar(ty), ArgValue::Literal(literal)) if literal.scalar_type() == ty => {
                literal_size(literal)
            }
            (ArgType::Column, ArgValue::Column(column)) => column.as_str().len(),
            (ArgType::Columns, ArgValue::Columns(columns)) => {
                let distinct: BTreeSet<_> = columns.iter().collect();
                if columns.is_empty() || distinct.len() != columns.len() {
                    return Err(type_mismatch(node, name));
                }
                columns.iter().map(|column| column.as_str().len()).sum()
            }
            (ArgType::Predicate, ArgValue::Expr(expr)) => {
                let mut check = ExprCheck {
                    node,
                    name,
                    max_nodes: limits.max_expression_nodes,
                    max_depth: limits.max_expression_depth.min(MAX_EXPRESSION_DEPTH),
                    nodes: 0,
                    size: 0,
                };
                check.condition(expr, 1)?;
                check.size
            }
            _ => return Err(type_mismatch(node, name)),
        };
    }
    at_most("argument bytes of one step", size, limits.max_arg_bytes)?;
    let missing = contract
        .args()
        .values()
        .find(|spec| spec.required && !node.args.contains_key(&spec.name));
    match missing {
        Some(spec) => Err(missing_parameter(node, &spec.name)),
        None => Ok(()),
    }
}

fn input_size(value: &ValueRef) -> usize {
    match value {
        ValueRef::Literal(literal) => literal_size(literal),
        ValueRef::File(file) => file.as_str().len(),
        ValueRef::Artifact(artifact) => {
            artifact.id.as_str().len() + artifact.media_type.as_str().len()
        }
        ValueRef::Step(step) => step.as_str().len(),
        ValueRef::Live(object) => object.as_str().len(),
    }
}

fn literal_size(literal: &Literal) -> usize {
    match literal {
        Literal::Bool(_) => 1,
        Literal::Int(_) | Literal::Float(_) => 8,
        Literal::Text(text) => text.len(),
    }
}

fn unknown_parameter(node: &PyNode, name: &ArgName) -> PyError {
    PyError::UnknownParameter {
        step: node.id.clone(),
        name: name.clone(),
    }
}

fn missing_parameter(node: &PyNode, name: &ArgName) -> PyError {
    PyError::MissingParameter {
        step: node.id.clone(),
        name: name.clone(),
    }
}

fn type_mismatch(node: &PyNode, name: &ArgName) -> PyError {
    PyError::TypeMismatch {
        step: node.id.clone(),
        name: name.clone(),
    }
}

/// Walks one expression. The depth check comes first, so the recursion is
/// bounded by [`MAX_EXPRESSION_DEPTH`].
struct ExprCheck<'a> {
    node: &'a PyNode,
    name: &'a ArgName,
    max_nodes: u32,
    max_depth: u32,
    nodes: usize,
    size: usize,
}

impl ExprCheck<'_> {
    fn enter(&mut self, depth: u32) -> Result<(), PyError> {
        if depth > self.max_depth {
            return Err(PyError::LimitExceeded {
                what: "expression depth",
                limit: self.max_depth.into(),
            });
        }
        self.nodes += 1;
        at_most("expression nodes", self.nodes, self.max_nodes)
    }

    fn invalid(&self, reason: &'static str) -> PyError {
        PyError::InvalidExpression {
            step: self.node.id.clone(),
            name: self.name.clone(),
            reason,
        }
    }

    /// An expression that is true or false for a row.
    fn condition(&mut self, expr: &Expr, depth: u32) -> Result<(), PyError> {
        self.enter(depth)?;
        match expr {
            Expr::Eq { left, right } => {
                self.operand(left, depth + 1)?;
                self.operand(right, depth + 1)
            }
            Expr::And(parts) | Expr::Or(parts) => {
                if parts.len() < 2 {
                    return Err(self.invalid("`and` and `or` need at least two conditions"));
                }
                parts
                    .iter()
                    .try_for_each(|part| self.condition(part, depth + 1))
            }
            Expr::IsNull(column) => {
                self.size += column.as_str().len();
                Ok(())
            }
            Expr::Column(_) | Expr::Literal(_) => {
                Err(self.invalid("a column or a literal is not a condition; compare it"))
            }
        }
    }

    /// One side of a comparison.
    fn operand(&mut self, expr: &Expr, depth: u32) -> Result<(), PyError> {
        self.enter(depth)?;
        match expr {
            Expr::Column(column) => {
                self.size += column.as_str().len();
                Ok(())
            }
            Expr::Literal(literal) => {
                self.size += literal_size(literal);
                Ok(())
            }
            Expr::Eq { .. } | Expr::And(_) | Expr::Or(_) | Expr::IsNull(_) => {
                Err(self.invalid("a comparison takes a column or a literal on each side"))
            }
        }
    }
}

fn find_step<'a>(
    node: &PyNode,
    step: &StepId,
    nodes: &BTreeMap<&StepId, &'a PyNode>,
) -> Result<&'a PyNode, PyError> {
    nodes
        .get(step)
        .copied()
        .ok_or_else(|| PyError::MissingStep {
            step: node.id.clone(),
            missing: step.clone(),
        })
}

/// The steps `node` waits for, through data or explicitly.
fn dependencies<'a>(
    node: &'a PyNode,
    nodes: &BTreeMap<&StepId, &PyNode>,
) -> Result<BTreeSet<&'a StepId>, PyError> {
    let data = node.inputs.values().filter_map(|value| match value {
        ValueRef::Step(step) => Some(step),
        ValueRef::Literal(_) | ValueRef::File(_) | ValueRef::Artifact(_) | ValueRef::Live(_) => {
            None
        }
    });
    let mut found = BTreeSet::new();
    for step in data.chain(&node.depends_on) {
        find_step(node, step, nodes)?;
        found.insert(step);
    }
    Ok(found)
}

/// Orders the graph with Kahn's algorithm and checks its shape.
fn execution_order(
    waits_for: &BTreeMap<&StepId, BTreeSet<&StepId>>,
    limits: &GraphBounds,
) -> Result<Vec<StepId>, PyError> {
    let mut consumers: BTreeMap<&StepId, Vec<&StepId>> = BTreeMap::new();
    let mut open = BTreeMap::new();
    for (&step, producers) in waits_for {
        at_most("inputs of one step", producers.len(), limits.max_fan_in)?;
        open.insert(step, producers.len());
        for &producer in producers {
            consumers.entry(producer).or_default().push(step);
        }
    }
    for users in consumers.values() {
        at_most("users of one step", users.len(), limits.max_fan_out)?;
    }

    let mut ready: BTreeSet<_> = open
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(step, _)| *step)
        .collect();
    let mut depths: BTreeMap<&StepId, usize> = BTreeMap::new();
    let mut order = Vec::with_capacity(waits_for.len());
    while let Some(step) = ready.pop_first() {
        open.remove(step);
        order.push(step.clone());
        let depth = depths.get(step).copied().unwrap_or(1);
        at_most("steps on one path", depth, limits.max_depth)?;
        for &user in consumers.get(step).into_iter().flatten() {
            let user_depth = depths.entry(user).or_insert(1);
            *user_depth = (*user_depth).max(depth + 1);
            if let Some(count) = open.get_mut(user) {
                *count -= 1;
                if *count == 0 {
                    ready.insert(user);
                }
            }
        }
    }
    match open.keys().next() {
        Some(&step) => Err(PyError::Cycle { step: step.clone() }),
        None => Ok(order),
    }
}

fn check_outputs(
    draft: &PyPlanDraft,
    nodes: &BTreeMap<&StepId, &PyNode>,
    contracts: &BTreeMap<OperationId, OperationContract>,
    files: &BTreeSet<FileRef>,
) -> Result<(), PyError> {
    if draft.outputs.is_empty() {
        return Err(PyError::NoOutputs);
    }
    let mut paths = PathClaims::default();
    for file in files {
        paths.add(file);
    }
    let mut used: BTreeSet<&StepId> = BTreeSet::new();
    for output in &draft.outputs {
        let step = &output.step;
        let node = nodes
            .get(step)
            .ok_or_else(|| PyError::MissingOutputStep { step: step.clone() })?;
        if contract_of(node, contracts)?.output() != ValueType::Artifact {
            return Err(PyError::OutputNotArtifact { step: step.clone() });
        }
        if !used.insert(step) {
            return Err(PyError::DuplicateOutputStep { step: step.clone() });
        }
        if paths.collides(&output.target) {
            return Err(PyError::OutputConflict {
                target: output.target.clone(),
            });
        }
        paths.add(&output.target);
    }
    for node in &draft.nodes {
        for value in node.inputs.values() {
            if let ValueRef::Step(step) = value {
                used.insert(step);
            }
        }
    }
    for node in &draft.nodes {
        if contract_of(node, contracts)?.output() == ValueType::Artifact && !used.contains(&node.id)
        {
            return Err(PyError::UnusedArtifact {
                step: node.id.clone(),
            });
        }
    }
    Ok(())
}

/// Paths already taken, compared without case, because some file systems
/// ignore it.
///
/// Unicode normalization is not covered: a precomposed and a decomposed `é`
/// count as different here. Whoever publishes the files has to refuse to
/// replace one that was not reviewed.
#[derive(Default)]
struct PathClaims {
    files: BTreeSet<String>,
    directories: BTreeSet<String>,
}

impl PathClaims {
    fn add(&mut self, path: &FileRef) {
        let path = caseless(path);
        self.directories.extend(parents(&path).map(str::to_owned));
        self.files.insert(path);
    }

    /// Same file, a file where a directory is needed, or the reverse.
    fn collides(&self, path: &FileRef) -> bool {
        let path = caseless(path);
        self.files.contains(&path)
            || self.directories.contains(&path)
            || parents(&path).any(|parent| self.files.contains(parent))
    }
}

/// Folds each character alone. `str::to_lowercase` depends on the context and
/// keeps letters such as `ſ` and the final `ς` apart from `s` and `σ`.
fn caseless(path: &FileRef) -> String {
    path.as_str()
        .chars()
        // First, because the capital `ẞ` is its own uppercase form.
        .flat_map(char::to_lowercase)
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect()
}

/// Every proper parent directory of a relative path.
fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').filter_map(|(at, _)| path.get(..at))
}
