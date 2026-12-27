//! Typed plan builder. It stores data; it runs nothing and grants nothing.

use crate::PyError;
use crate::expr::{Predicate, Sum};
use crate::ids::{ColumnName, EnvRevisionId, FileRef, StepId};
use crate::ir::{PlanOutput, PyNode, PyPlanDraft, ResourceBounds, SchemaVersion};
use crate::operation::{ExportCsv, Filter, GroupSum, LoadCsv};

/// Entry point of the typed builder.
#[derive(Debug, Clone, Copy)]
pub struct PyPlan;

impl PyPlan {
    /// Starts a plan for an environment revision and a resource request.
    pub const fn builder(env: EnvRevisionId, bounds: ResourceBounds) -> Builder<Empty> {
        Builder(Ok((
            PyPlanDraft {
                schema_version: SchemaVersion::V1,
                requested_env: env,
                nodes: Vec::new(),
                outputs: Vec::new(),
                requested_bounds: bounds,
            },
            Empty(()),
        )))
    }
}

/// Builder state: nothing is loaded yet.
#[derive(Debug, Clone)]
pub struct Empty(());

/// Builder state: the last step produced a dataset.
#[derive(Debug, Clone)]
pub struct Dataset {
    last: StepId,
}

/// Builder state: the group columns are chosen, the aggregate is missing.
#[derive(Debug, Clone)]
pub struct Grouped {
    last: StepId,
    by: Vec<ColumnName>,
}

/// Builder state: the plan has its output.
#[derive(Debug, Clone)]
pub struct Exported(());

/// A linear plan under construction.
///
/// The state decides which steps fit, so a dataset cannot be an output:
///
/// ```compile_fail,E0599
/// use harw_python_core::{EnvRevisionId, FileRef, PyPlan, ResourceBounds};
/// fn plan(env: EnvRevisionId, bounds: ResourceBounds, file: FileRef) {
///     let _ = PyPlan::builder(env, bounds).dataset(file).build();
/// }
/// ```
///
/// Steps are named after the operation and their position: `load_csv_1`,
/// `filter_2`, `group_sum_3`, `export_csv_4`. Step ids are part of the plan
/// digest, so a plan written as JSON has the same digest only with the same ids.
///
/// The first error is kept and returned by [`build`](Builder::build).
#[derive(Debug, Clone)]
#[must_use]
pub struct Builder<S>(Result<(PyPlanDraft, S), PyError>);

impl<S> Builder<S> {
    fn then<T>(self, change: impl FnOnce(&mut PyPlanDraft, S) -> Result<T, PyError>) -> Builder<T> {
        Builder(self.0.and_then(|(mut draft, state)| {
            let state = change(&mut draft, state)?;
            Ok((draft, state))
        }))
    }
}

/// Appends one step and returns its id.
fn push(
    draft: &mut PyPlanDraft,
    name: &str,
    make: impl FnOnce(StepId) -> Result<PyNode, PyError>,
) -> Result<StepId, PyError> {
    let id = StepId::try_new(format!("{name}_{}", draft.nodes.len() + 1))?;
    draft.nodes.push(make(id.clone())?);
    Ok(id)
}

impl Builder<Empty> {
    /// Loads a CSV file of the workspace.
    pub fn dataset(self, source: FileRef) -> Builder<Dataset> {
        self.then(|draft, _| {
            let last = push(draft, "load_csv", |id| LoadCsv::node(id, source))?;
            Ok(Dataset { last })
        })
    }
}

impl Builder<Dataset> {
    /// Keeps the rows that satisfy the condition.
    pub fn filter(self, predicate: Predicate) -> Self {
        self.then(|draft, state| {
            let predicate = predicate.into_expr()?;
            let last = push(draft, "filter", |id| {
                Filter::node(id, state.last, predicate)
            })?;
            Ok(Dataset { last })
        })
    }

    /// Chooses the columns to group by.
    pub fn group_by<'a>(self, columns: impl IntoIterator<Item = &'a str>) -> Builder<Grouped> {
        self.then(|_, state| {
            let by = columns
                .into_iter()
                .map(ColumnName::try_new)
                .collect::<Result<_, _>>()?;
            Ok(Grouped {
                last: state.last,
                by,
            })
        })
    }

    /// Exports the dataset as CSV and requests it as output under `target`,
    /// which must not exist yet.
    pub fn export_csv(self, target: FileRef) -> Builder<Exported> {
        self.export(target, false)
    }

    /// Like [`export_csv`](Self::export_csv), but the plan asks to overwrite a
    /// file that already exists under `target`.
    pub fn export_csv_replacing(self, target: FileRef) -> Builder<Exported> {
        self.export(target, true)
    }

    fn export(self, target: FileRef, replace_existing: bool) -> Builder<Exported> {
        self.then(|draft, state| {
            let step = push(draft, "export_csv", |id| ExportCsv::node(id, state.last))?;
            draft.outputs.push(PlanOutput {
                step,
                target,
                replace_existing,
            });
            Ok(Exported(()))
        })
    }
}

impl Builder<Grouped> {
    /// Sums one column per group.
    pub fn aggregate(self, column: Sum) -> Builder<Dataset> {
        self.then(|draft, state| {
            let column = column.into_column()?;
            let last = push(draft, "group_sum", |id| {
                GroupSum::node(id, state.last, state.by, column)
            })?;
            Ok(Dataset { last })
        })
    }
}

impl Builder<Exported> {
    /// Returns the draft. It is as unchecked as a decoded one and has to pass
    /// [`validate`](crate::validate()).
    ///
    /// # Errors
    /// The first invalid name or number given to the builder.
    pub fn build(self) -> Result<PyPlanDraft, PyError> {
        self.0.map(|(draft, _)| draft)
    }
}
