//! Typed row expressions. They build [`Expr`] data and evaluate nothing.
//!
//! A bad column name or number is kept as an error and reported by
//! [`Builder::build`](crate::Builder::build), so that a chain needs only one
//! check.

use crate::PyError;
use crate::ids::ColumnName;
use crate::value::{Expr, FiniteF64, Literal};

/// A column that can be compared. Created by [`col`].
#[derive(Debug, Clone)]
pub struct Col(Result<ColumnName, PyError>);

/// Names a column.
#[must_use]
pub fn col(name: &str) -> Col {
    Col(ColumnName::try_new(name).map_err(PyError::from))
}

impl Col {
    /// The column equals a constant.
    #[must_use]
    pub fn eq(self, value: impl IntoLiteral) -> Predicate {
        Predicate(self.0.and_then(|column| {
            Ok(Expr::Eq {
                left: Box::new(Expr::Column(column)),
                right: Box::new(Expr::Literal(value.into_literal()?)),
            })
        }))
    }

    /// The column has no value in this row.
    #[must_use]
    pub fn is_null(self) -> Predicate {
        Predicate(self.0.map(Expr::IsNull))
    }
}

/// A condition on a row.
#[derive(Debug, Clone)]
pub struct Predicate(Result<Expr, PyError>);

impl Predicate {
    /// Both conditions hold. Chained calls give one flat list, so
    /// `a.and(b).and(c)` and `a.and(b.and(c))` are the same plan.
    #[must_use]
    pub fn and(self, other: Self) -> Self {
        self.join(other, Expr::And, |expr| match expr {
            Expr::And(parts) => Ok(parts),
            other => Err(other),
        })
    }

    /// At least one condition holds. Flat like [`and`](Self::and).
    #[must_use]
    pub fn or(self, other: Self) -> Self {
        self.join(other, Expr::Or, |expr| match expr {
            Expr::Or(parts) => Ok(parts),
            other => Err(other),
        })
    }

    /// The expression as plan data.
    ///
    /// # Errors
    /// The first invalid name or number in the condition.
    pub fn into_expr(self) -> Result<Expr, PyError> {
        self.0
    }

    fn join(
        self,
        other: Self,
        wrap: fn(Vec<Expr>) -> Expr,
        parts: fn(Expr) -> Result<Vec<Expr>, Expr>,
    ) -> Self {
        let list = |expr| parts(expr).unwrap_or_else(|single| vec![single]);
        Self(self.0.and_then(|left| {
            let mut all = list(left);
            all.extend(list(other.0?));
            Ok(wrap(all))
        }))
    }
}

/// The sum of one column per group. Created by [`sum`].
#[derive(Debug, Clone)]
pub struct Sum(Result<ColumnName, PyError>);

/// Sums a column.
#[must_use]
pub fn sum(column: &str) -> Sum {
    Sum(ColumnName::try_new(column).map_err(PyError::from))
}

impl Sum {
    /// The summed column.
    ///
    /// # Errors
    /// [`PyError::InvalidId`] if the name is invalid.
    pub fn into_column(self) -> Result<ColumnName, PyError> {
        self.0
    }
}

/// Rust values that can be constants of a plan.
pub trait IntoLiteral {
    /// Converts the value without changing its type.
    ///
    /// # Errors
    /// [`PyError::InvalidNumber`] for a float that is not finite.
    fn into_literal(self) -> Result<Literal, PyError>;
}

impl IntoLiteral for &str {
    fn into_literal(self) -> Result<Literal, PyError> {
        Ok(Literal::Text(self.to_owned()))
    }
}

impl IntoLiteral for i64 {
    fn into_literal(self) -> Result<Literal, PyError> {
        Ok(Literal::Int(self))
    }
}

impl IntoLiteral for bool {
    fn into_literal(self) -> Result<Literal, PyError> {
        Ok(Literal::Bool(self))
    }
}

impl IntoLiteral for f64 {
    fn into_literal(self) -> Result<Literal, PyError> {
        FiniteF64::new(self).map(Literal::Float)
    }
}
