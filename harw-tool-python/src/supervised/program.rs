//! Sequential lowering of the four first-party CSV operations.
//! FileRef denotes a slot in a sealed input set or a private staged output.
//! Never resolve these names relative to ambient cwd.
use std::collections::BTreeMap;

use harw_python_core::{
    ArgName, ColumnName, Expr, FileRef, FrozenPlan, NetworkScope, PlanDigest,
    PyNode, ResolvedBindings, ResourceBounds, StepId, TargetState, ValueRef,
};

use super::Reject;

pub struct Program {
    pub(super) digest: PlanDigest,
    pub(super) limits: ResourceBounds,
    pub(super) bindings: ResolvedBindings,
    pub(super) steps: Vec<(StepId, Operation)>,
}

pub enum Operation {
    LoadCsv { source: FileRef },
    Filter { data: StepId, predicate: Expr },
    GroupSum { data: StepId, by: Vec<ColumnName>, column: ColumnName },
    ExportCsv { data: StepId, target: FileRef },
}

fn key(name: &str) -> Result<ArgName, Reject> {
    name.parse().map_err(|_| Reject::Unsupported)
}

fn dataset(node: &PyNode) -> Result<StepId, Reject> {
    match node.inputs.get(&key("data")?) {
        Some(ValueRef::Step(step)) => Ok(step.clone()),
        _ => Err(Reject::Unsupported),
    }
}

pub(super) fn lower(plan: &FrozenPlan) -> Result<Program, Reject> {
    let checked = plan.checked();
    let draft = checked.draft();
    let bindings = plan.bindings();
    if bindings.network != NetworkScope::Denied || !checked.requested_artifacts().is_empty()
        || draft.outputs.iter().any(|o| o.replace_existing)
        || bindings.outputs.values().any(|s| !matches!(s, TargetState::Absent))
    {
        return Err(Reject::Unsupported);
    }
    let nodes: BTreeMap<_, _> = draft.nodes.iter().map(|n| (&n.id, n)).collect();
    let mut targets: BTreeMap<_, _> =
        draft.outputs.iter().map(|o| (&o.step, &o.target)).collect();
    let mut steps = Vec::with_capacity(nodes.len());
    // Core sorts all data and explicit depends_on edges. Serial execution
    // preserves both. Never infer an operation from a path or adapter name.
    for id in checked.execution_order() {
        let node = nodes.get(id).ok_or(Reject::Unsupported)?;
        let op = match node.operation.to_string().as_str() {
            "dataset.load_csv@1" => {
                let Some(ValueRef::File(source)) = node.inputs.get(&key("source")?) else {
                    return Err(Reject::Unsupported);
                };
                if !bindings.files.contains_key(source) {
                    return Err(Reject::Unsupported);
                }
                Operation::LoadCsv { source: source.clone() }
            }
            "dataset.filter@1" => Operation::Filter {
                data: dataset(node)?,
                predicate: node.arg::<Expr>(&key("predicate")?)
                    .map_err(|_| Reject::Unsupported)?.ok_or(Reject::Unsupported)?,
            },
            "dataset.group_sum@1" => Operation::GroupSum {
                data: dataset(node)?,
                by: node.arg::<Vec<ColumnName>>(&key("by")?)
                    .map_err(|_| Reject::Unsupported)?.ok_or(Reject::Unsupported)?,
                column: node.arg::<ColumnName>(&key("column")?)
                    .map_err(|_| Reject::Unsupported)?.ok_or(Reject::Unsupported)?,
            },
            "dataset.export_csv@1" => Operation::ExportCsv {
                data: dataset(node)?,
                target: targets.remove(id).ok_or(Reject::Unsupported)?.clone(),
            },
            _ => return Err(Reject::Unsupported),
        };
        steps.push((id.clone(), op));
    }
    if steps.len() != draft.nodes.len() || !targets.is_empty() {
        return Err(Reject::Unsupported);
    }
    Ok(Program {
        digest: plan.digest(),
        limits: draft.requested_bounds,
        bindings: bindings.clone(),
        steps,
    })
}

/// Inside the isolated worker only. These functions receive data, never
/// paths, import names, package specifications, shell commands or source.
pub trait CsvAdapter {
    type Dataset;

    fn load_csv(&mut self, bytes: &[u8]) -> Result<Self::Dataset, Reject>;
    fn filter(&mut self, data: &Self::Dataset, predicate: &Expr) -> Result<Self::Dataset, Reject>;
    fn group_sum(&mut self, data: &Self::Dataset, by: &[ColumnName], column: &ColumnName)
        -> Result<Self::Dataset, Reject>;
    fn export_csv(&mut self, data: &Self::Dataset, remaining: u64) -> Result<Vec<u8>, Reject>;
}

impl Program {
    pub fn digest(&self) -> PlanDigest { self.digest }
    pub fn limits(&self) -> ResourceBounds { self.limits }
    pub fn bindings(&self) -> &ResolvedBindings { &self.bindings }
    pub fn steps(&self) -> &[(StepId, Operation)] { &self.steps }

    /// Only immutable sealed inputs. Outputs stay private until every step
    /// succeeds. The supervisor must also interrupt long-running operations.
    pub fn dispatch<A: CsvAdapter>(
        self, adapter: &mut A, inputs: &BTreeMap<FileRef, Vec<u8>>,
        cancelled: impl Fn() -> bool,
    ) -> Result<BTreeMap<FileRef, Vec<u8>>, Reject> {
        if !inputs.keys().eq(self.bindings.files.keys()) {
            return Err(Reject::Mismatch);
        }
        for (name, data) in inputs {
            if cancelled() { return Err(Reject::Cancelled); }
            let file = self.bindings.files.get(name).ok_or(Reject::Mismatch)?;
            if u64::try_from(data.len()).ok() != Some(file.size_bytes)
                || super::ContentDigest::of(data) != file.digest
            {
                return Err(Reject::Mismatch);
            }
        }
        let mut remaining = self.limits.output_bytes.get();
        let mut datasets = BTreeMap::new();
        let mut outputs = BTreeMap::new();
        for (id, op) in self.steps {
            if cancelled() { return Err(Reject::Cancelled); }
            let data = match op {
                Operation::LoadCsv { source } => {
                    adapter.load_csv(inputs.get(&source).ok_or(Reject::Mismatch)?)?
                }
                Operation::Filter { data, predicate } => {
                    adapter.filter(datasets.get(&data).ok_or(Reject::Mismatch)?, &predicate)?
                }
                Operation::GroupSum { data, by, column } => {
                    adapter.group_sum(datasets.get(&data).ok_or(Reject::Mismatch)?, &by, &column)?
                }
                Operation::ExportCsv { data, target } => {
                    let bytes = adapter.export_csv(
                        datasets.get(&data).ok_or(Reject::Mismatch)?, remaining,
                    )?;
                    remaining = remaining.checked_sub(
                        u64::try_from(bytes.len()).map_err(|_| Reject::Stage)?
                    ).ok_or(Reject::Stage)?;
                    if outputs.insert(target, bytes).is_some() { return Err(Reject::Stage); }
                    continue;
                }
            };
            if datasets.insert(id, data).is_some() { return Err(Reject::Mismatch); }
        }
        if cancelled() { return Err(Reject::Cancelled); }
        if !outputs.keys().eq(self.bindings.outputs.keys()) { return Err(Reject::Stage); }
        Ok(outputs)
    }
}
