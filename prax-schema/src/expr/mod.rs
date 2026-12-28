//! The schema expression language: the conditions of `@@check(...)` and of
//! an index's `where:`.
//!
//! An expression is read by [`SchemaExpr::parse`] and written back by its
//! `Display`, in the schema's own syntax and with only the parentheses it
//! needs. Names are left as written: whether one is a field or an enum
//! variant depends on the model.

mod parse;
mod resolve;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};
use smol_str::SmolStr;

pub use parse::ExprError;
pub use resolve::SqlExpr;

/// An expression, as the schema writes it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SchemaExpr {
    /// A field, or a variant of the enum it is compared with.
    Name(SmolStr),
    /// `"text"`
    Text(String),
    /// `42`
    Int(i64),
    /// `true` or `false`
    Bool(bool),
    /// `a = b`, `a and b`, `a + b`
    Binary(Box<SchemaExpr>, BinaryOp, Box<SchemaExpr>),
    /// `not a`
    Not(Box<SchemaExpr>),
    /// `a is null`, `a is not null`
    IsNull {
        /// What is tested.
        expr: Box<SchemaExpr>,
        /// Whether it is `is not null`.
        negated: bool,
    },
    /// `a in [x, y]`, `a not in [x, y]`
    In {
        /// What is looked up.
        expr: Box<SchemaExpr>,
        /// The values, at least one.
        values: Vec<SchemaExpr>,
        /// Whether it is `not in`.
        negated: bool,
    },
    /// `iff(a, b)`, `lower(a)`
    Call(Function, Vec<SchemaExpr>),
}

impl SchemaExpr {
    /// The expressions this one is made of.
    fn operands(&self) -> Vec<&Self> {
        match self {
            Self::Name(_) | Self::Text(_) | Self::Int(_) | Self::Bool(_) => Vec::new(),
            Self::Binary(left, _, right) => vec![left, right],
            Self::Not(expr) | Self::IsNull { expr, .. } => vec![expr],
            Self::In { expr, values, .. } => std::iter::once(&**expr).chain(values).collect(),
            Self::Call(_, args) => args.iter().collect(),
        }
    }

    /// Whether this expression or one it is made of satisfies `test`.
    pub fn any(&self, test: &dyn Fn(&Self) -> bool) -> bool {
        test(self) || self.operands().into_iter().any(|e| e.any(test))
    }

    /// Replace each name `rename` has a new one for.
    pub fn rename(&mut self, rename: &dyn Fn(&str) -> Option<String>) {
        match self {
            Self::Name(name) => {
                if let Some(new) = rename(name) {
                    *name = new.into();
                }
            }
            Self::Text(_) | Self::Int(_) | Self::Bool(_) => {}
            Self::Binary(left, _, right) => {
                left.rename(rename);
                right.rename(rename);
            }
            Self::Not(expr) | Self::IsNull { expr, .. } => expr.rename(rename),
            Self::In { expr, values, .. } => {
                expr.rename(rename);
                values.iter_mut().for_each(|v| v.rename(rename));
            }
            Self::Call(_, args) => args.iter_mut().for_each(|a| a.rename(rename)),
        }
    }
}

/// An operator between two operands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[allow(missing_docs)]
pub enum BinaryOp {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Add,
    Sub,
}

/// A function of the expression language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Function {
    /// `iff(a, b)`: both conditions hold, or neither.
    Iff,
    /// `both_or_neither(a, b)`: both are null, or neither.
    BothOrNeither,
    /// `exactly_one(a, b)`: one is null, the other is not.
    ExactlyOne,
    /// `not_both(a, b)`: at least one is null.
    NotBoth,
    /// `is_distinct_from(a, b)`: `<>`, with null equal to null.
    IsDistinctFrom,
    /// `coalesce(a, b, ...)`
    Coalesce,
    /// `lower(a)`
    Lower,
    /// `now()`
    Now,
}
