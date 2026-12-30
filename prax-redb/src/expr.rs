//! Compiled expressions and their evaluation.

use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::HashSet;

use crate::error::{RedbError, RedbResult};
use crate::select::SelectPlan;
use crate::store::Store;
use crate::value::{Arithmetic, ColumnType, Value, encode_key_parts};

/// Comparison operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Comparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Comparison {
    fn holds(self, o: Ordering) -> bool {
        match self {
            Self::Eq => o.is_eq(),
            Self::Ne => o.is_ne(),
            Self::Lt => o.is_lt(),
            Self::Le => o.is_le(),
            Self::Gt => o.is_gt(),
            Self::Ge => o.is_ge(),
        }
    }

    /// The operator with its operands swapped.
    pub(crate) fn flip(self) -> Self {
        match self {
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Gt => Self::Lt,
            Self::Ge => Self::Le,
            same => same,
        }
    }
}

/// Scalar functions.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Function {
    Lower,
    Upper,
    Length,
    Abs,
    Coalesce,
    NullIf,
    Now,
    Uuid,
}

/// An expression with names resolved to positions and parameters bound.
#[derive(Debug)]
pub(crate) enum Expr {
    Const(Value),
    /// Column of the row `depth` queries out (0 is the current query).
    Column {
        depth: usize,
        index: usize,
        ty: ColumnType,
    },
    /// Result of an aggregate of the current query.
    Aggregate(usize, ColumnType),
    Not(Box<Expr>),
    Negate(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Compare(Comparison, Box<Expr>, Box<Expr>),
    /// `IS [NOT] DISTINCT FROM`: a comparison to which NULL is a value.
    Distinct {
        a: Box<Expr>,
        b: Box<Expr>,
        negated: bool,
    },
    /// The first of `results` whose condition in `whens` holds, or equals the
    /// `operand`: evaluated once, and compared with each in the type given
    /// for it. One more result than conditions is the `ELSE`.
    Case {
        operand: Option<(Box<Expr>, Vec<Option<ColumnType>>)>,
        whens: Vec<Expr>,
        results: Vec<Expr>,
    },
    Arithmetic(Arithmetic, Box<Expr>, Box<Expr>),
    Concat(Box<Expr>, Box<Expr>),
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    /// `IS [NOT] TRUE` / `IS [NOT] FALSE`.
    IsTruth {
        expr: Box<Expr>,
        truth: bool,
        negated: bool,
    },
    /// `IN` over constants, matched through a set of encoded values.
    InSet {
        expr: Box<Expr>,
        set: HashSet<Vec<u8>>,
        /// The non-null constants, for index lookups.
        items: Vec<Value>,
        has_null: bool,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        items: Vec<Expr>,
        negated: bool,
    },
    InQuery {
        expr: Box<Expr>,
        query: Box<Subquery>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        escape: Option<char>,
        ignore_case: bool,
        negated: bool,
    },
    /// Evaluates `expr` once, then compares it with each bound in the type
    /// given for that bound.
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        types: [Option<ColumnType>; 2],
    },
    Call(Function, Vec<Expr>),
    Cast(Box<Expr>, ColumnType),
    Exists {
        query: Box<Subquery>,
        negated: bool,
    },
    Scalar(Box<Subquery>),
    /// An operand converted for a comparison, see [`Value::convert`].
    Convert(Box<Expr>, ColumnType),
}

/// A query inside an expression. If it does not refer to the queries around
/// it, it runs once per statement.
#[derive(Debug)]
pub(crate) struct Subquery {
    plan: SelectPlan,
    constant: bool,
    value: OnceCell<Value>,
    /// Encoded values, and whether there was a NULL.
    set: OnceCell<(HashSet<Vec<u8>>, bool)>,
}

impl Subquery {
    pub(crate) fn new(plan: SelectPlan) -> Self {
        Self {
            constant: !plan.reaches_outside(0),
            plan,
            value: OnceCell::new(),
            set: OnceCell::new(),
        }
    }

    /// Evaluate to one value.
    fn value(
        &self,
        env: &Env<'_>,
        read: impl FnOnce(Vec<Vec<Value>>) -> Value,
    ) -> RedbResult<Value> {
        if let Some(v) = self.value.get() {
            return Ok(v.clone());
        }
        let v = read(self.plan.run(env.store, Some(env), Some(1))?);
        if self.constant {
            return Ok(self.value.get_or_init(|| v).clone());
        }
        Ok(v)
    }

    fn contains(&self, v: &Value, env: &Env<'_>) -> RedbResult<Option<bool>> {
        if self.constant && self.set.get().is_none() {
            let rows = self.plan.run(env.store, Some(env), None)?;
            let has_null = rows.iter().any(|row| row[0].is_null());
            let values = rows.iter().filter(|row| !row[0].is_null());
            let set = values.map(encode_key_parts).collect();
            let _ = self.set.set((set, has_null));
        }
        if let Some((set, has_null)) = self.set.get() {
            return Ok(match (v.is_null(), set.is_empty() && !has_null) {
                (_, true) => Some(false),
                (true, _) => None,
                (false, _) if set.contains(&encode_key_parts([v])) => Some(true),
                _ if *has_null => None,
                _ => Some(false),
            });
        }
        let rows = self.plan.run(env.store, Some(env), None)?;
        let items = rows
            .into_iter()
            .map(|mut row| Ok(row.pop().unwrap_or(Value::Null)));
        contains(v, items)
    }
}

/// What an expression is evaluated against.
#[derive(Clone, Copy)]
pub(crate) struct Env<'a> {
    pub(crate) store: &'a dyn Store,
    pub(crate) row: &'a [Value],
    pub(crate) aggregates: &'a [Value],
    pub(crate) outer: Option<&'a Env<'a>>,
}

impl<'a> Env<'a> {
    pub(crate) fn new(store: &'a dyn Store, row: &'a [Value]) -> Self {
        Self {
            store,
            row,
            aggregates: &[],
            outer: None,
        }
    }
}

impl Expr {
    /// Whether the value is the same for every row of the current query, and
    /// cheap enough to compute up front as an index lookup key.
    pub(crate) fn is_row_independent(&self) -> bool {
        match self {
            Self::Const(_) => true,
            Self::Column { depth, .. } => *depth > 0,
            Self::Negate(e) | Self::Cast(e, _) | Self::Convert(e, _) => e.is_row_independent(),
            Self::Arithmetic(_, a, b) | Self::Concat(a, b) => {
                a.is_row_independent() && b.is_row_independent()
            }
            _ => false,
        }
    }

    /// The static type, [`ColumnType::Any`] if unknown. Values must really
    /// have it (unless it was impossible to convert them), because
    /// [`Self::converted`] relies on it.
    pub(crate) fn ty(&self) -> ColumnType {
        match self {
            Self::Const(_) => ColumnType::Any,
            Self::Column { ty, .. } | Self::Aggregate(_, ty) => *ty,
            Self::Cast(_, ty) | Self::Convert(_, ty) => *ty,
            Self::Negate(_) | Self::Arithmetic(..) => ColumnType::Decimal,
            Self::Concat(..) => ColumnType::Text,
            Self::Scalar(query) => query.plan.output[0].ty(),
            Self::Call(function, args) => match function {
                Function::Lower | Function::Upper | Function::Now | Function::Uuid => {
                    ColumnType::Text
                }
                Function::Length => ColumnType::Int,
                Function::Abs => ColumnType::Decimal,
                Function::Coalesce => {
                    ColumnType::common(args.iter().map(Self::ty)).unwrap_or(ColumnType::Any)
                }
                Function::NullIf => args[0].ty(),
            },
            Self::Case { results, .. } => {
                ColumnType::common(results.iter().map(Self::ty)).unwrap_or(ColumnType::Any)
            }
            Self::Not(_)
            | Self::And(_)
            | Self::Or(_)
            | Self::Compare(..)
            | Self::Distinct { .. }
            | Self::IsNull { .. }
            | Self::IsTruth { .. }
            | Self::InSet { .. }
            | Self::InList { .. }
            | Self::InQuery { .. }
            | Self::Like { .. }
            | Self::Between { .. }
            | Self::Exists { .. } => ColumnType::Bool,
        }
    }

    /// Convert to `ty` for a comparison. Expressions that already have a
    /// comparable type are left alone, so that indexes still apply.
    pub(crate) fn converted(self, ty: Option<ColumnType>) -> Self {
        match (self, ty) {
            (e, None) => e,
            (Self::Const(v), Some(ty)) => Self::Const(v.convert(ty)),
            (e, Some(ty)) if e.ty() == ty || (e.ty().is_numeric() && ty.is_numeric()) => e,
            (e, Some(ty)) => Self::Convert(Box::new(e), ty),
        }
    }

    /// Compare two expressions in their common type.
    pub(crate) fn compare(op: Comparison, a: Self, b: Self) -> Self {
        let ty = ColumnType::common([a.ty(), b.ty()]);
        Self::Compare(op, Box::new(a.converted(ty)), Box::new(b.converted(ty)))
    }

    /// `a IS [NOT] DISTINCT FROM b`, in their common type.
    pub(crate) fn distinct(a: Self, b: Self, negated: bool) -> Self {
        let ty = ColumnType::common([a.ty(), b.ty()]);
        Self::Distinct {
            a: Box::new(a.converted(ty)),
            b: Box::new(b.converted(ty)),
            negated,
        }
    }

    /// Whether this refers to a query more than `level` queries out.
    pub(crate) fn reaches_outside(&self, level: usize) -> bool {
        let any = |parts: &[Self]| parts.iter().any(|e| e.reaches_outside(level));
        match self {
            Self::Const(_) | Self::Aggregate(..) => false,
            Self::Column { depth, .. } => *depth > level,
            Self::Not(e)
            | Self::Negate(e)
            | Self::Cast(e, _)
            | Self::Convert(e, _)
            | Self::IsNull { expr: e, .. }
            | Self::IsTruth { expr: e, .. }
            | Self::InSet { expr: e, .. } => e.reaches_outside(level),
            Self::And(parts) | Self::Or(parts) | Self::Call(_, parts) => any(parts),
            Self::Case {
                operand,
                whens,
                results,
            } => {
                let operand = operand.as_ref();
                operand.is_some_and(|(e, _)| e.reaches_outside(level)) || any(whens) || any(results)
            }
            Self::Compare(_, a, b)
            | Self::Distinct { a, b, .. }
            | Self::Arithmetic(_, a, b)
            | Self::Concat(a, b)
            | Self::Like {
                expr: a,
                pattern: b,
                ..
            } => a.reaches_outside(level) || b.reaches_outside(level),
            Self::Between {
                expr, low, high, ..
            } => {
                expr.reaches_outside(level)
                    || low.reaches_outside(level)
                    || high.reaches_outside(level)
            }
            Self::InList { expr, items, .. } => expr.reaches_outside(level) || any(items),
            Self::InQuery { expr, query, .. } => {
                expr.reaches_outside(level) || query.plan.reaches_outside(level + 1)
            }
            Self::Exists { query, .. } | Self::Scalar(query) => {
                query.plan.reaches_outside(level + 1)
            }
        }
    }

    /// Whether a row passes this expression used as a filter.
    pub(crate) fn accepts(&self, env: &Env<'_>) -> RedbResult<bool> {
        Ok(self.eval(env)?.truth()? == Some(true))
    }

    pub(crate) fn eval(&self, env: &Env<'_>) -> RedbResult<Value> {
        Ok(match self {
            Self::Const(v) => v.clone(),
            Self::Column { depth, index, .. } => {
                let mut scope = env;
                for _ in 0..*depth {
                    scope = scope
                        .outer
                        .ok_or_else(|| RedbError::Syntax("unresolved outer column".into()))?;
                }
                scope.row[*index].clone()
            }
            Self::Aggregate(i, _) => env.aggregates[*i].clone(),
            Self::Not(e) => Value::from_truth(e.eval(env)?.truth()?.map(|b| !b)),
            Self::Negate(e) => Value::Int(0).arithmetic(Arithmetic::Sub, e.eval(env)?)?,
            Self::And(parts) => Value::from_truth(junction(parts, env, false)?),
            Self::Or(parts) => Value::from_truth(junction(parts, env, true)?),
            Self::Compare(op, a, b) => {
                let (a, b) = (a.eval(env)?, b.eval(env)?);
                if a.is_null() || b.is_null() {
                    return Ok(Value::Null);
                }
                Value::Bool(op.holds(a.compare(&b)))
            }
            Self::Distinct { a, b, negated } => {
                let (a, b) = (a.eval(env)?, b.eval(env)?);
                let distinct = match (a.is_null(), b.is_null()) {
                    (false, false) => !a.compare(&b).is_eq(),
                    (a, b) => a != b,
                };
                Value::Bool(distinct != *negated)
            }
            Self::Case {
                operand,
                whens,
                results,
            } => {
                let operand = match operand {
                    Some((e, types)) => Some((e.eval(env)?, types)),
                    None => None,
                };
                let mut taken = results.get(whens.len());
                for (i, when) in whens.iter().enumerate() {
                    let holds = match &operand {
                        None => when.accepts(env)?,
                        Some((value, types)) => {
                            let value = match types[i] {
                                Some(ty) => value.clone().convert(ty),
                                None => value.clone(),
                            };
                            let when = when.eval(env)?;
                            !value.is_null() && !when.is_null() && value.compare(&when).is_eq()
                        }
                    };
                    if holds {
                        taken = results.get(i);
                        break;
                    }
                }
                match taken {
                    Some(result) => result.eval(env)?,
                    None => Value::Null,
                }
            }
            Self::Between {
                expr,
                low,
                high,
                types,
            } => {
                let v = expr.eval(env)?;
                let mut result = Some(true);
                for (op, bound, ty) in [
                    (Comparison::Ge, low, types[0]),
                    (Comparison::Le, high, types[1]),
                ] {
                    let v = match ty {
                        Some(ty) => v.clone().convert(ty),
                        None => v.clone(),
                    };
                    let bound = bound.eval(env)?;
                    if v.is_null() || bound.is_null() {
                        result = None;
                    } else if !op.holds(v.compare(&bound)) {
                        return Ok(Value::Bool(false));
                    }
                }
                Value::from_truth(result)
            }
            Self::Arithmetic(op, a, b) => a.eval(env)?.arithmetic(*op, b.eval(env)?)?,
            Self::Concat(a, b) => {
                let (a, b) = (a.eval(env)?, b.eval(env)?);
                match (a.cast(ColumnType::Text)?, b.cast(ColumnType::Text)?) {
                    (Value::Text(a), Value::Text(b)) => Value::Text(a + &b),
                    _ => Value::Null,
                }
            }
            Self::IsNull { expr, negated } => Value::Bool(expr.eval(env)?.is_null() != *negated),
            Self::IsTruth {
                expr,
                truth,
                negated,
            } => Value::Bool((expr.eval(env)?.truth()? == Some(*truth)) != *negated),
            Self::InSet {
                expr,
                set,
                has_null,
                negated,
                ..
            } => {
                let v = expr.eval(env)?;
                let found = if v.is_null() {
                    None
                } else if set.contains(&encode_key_parts([&v])) {
                    Some(true)
                } else if *has_null {
                    None
                } else {
                    Some(false)
                };
                Value::from_truth(found.map(|f| f != *negated))
            }
            Self::InList {
                expr,
                items,
                negated,
            } => {
                let v = expr.eval(env)?;
                let items = items.iter().map(|i| i.eval(env));
                Value::from_truth(contains(&v, items)?.map(|f| f != *negated))
            }
            Self::InQuery {
                expr,
                query,
                negated,
            } => {
                let v = expr.eval(env)?;
                Value::from_truth(query.contains(&v, env)?.map(|f| f != *negated))
            }
            Self::Like {
                expr,
                pattern,
                escape,
                ignore_case,
                negated,
            } => {
                let (text, pattern) = (expr.eval(env)?, pattern.eval(env)?);
                if text.is_null() || pattern.is_null() {
                    return Ok(Value::Null);
                }
                let (Value::Text(text), Value::Text(pattern)) = (
                    text.cast(ColumnType::Text)?,
                    pattern.cast(ColumnType::Text)?,
                ) else {
                    return Ok(Value::Null);
                };
                Value::Bool(like(&text, &pattern, *escape, *ignore_case)? != *negated)
            }
            Self::Call(function, args) => call(*function, args, env)?,
            Self::Cast(e, ty) => e.eval(env)?.cast(*ty)?,
            Self::Exists { query, negated } => {
                query.value(env, |rows| Value::Bool(rows.is_empty() == *negated))?
            }
            Self::Scalar(query) => query.value(env, |mut rows| {
                rows.pop()
                    .and_then(|mut row| row.pop())
                    .unwrap_or(Value::Null)
            })?,
            Self::Convert(e, ty) => e.eval(env)?.convert(*ty),
        })
    }
}

/// AND (`stop` = false) / OR (`stop` = true) with NULL as unknown.
fn junction(parts: &[Expr], env: &Env<'_>, stop: bool) -> RedbResult<Option<bool>> {
    let mut result = Some(!stop);
    for part in parts {
        match part.eval(env)?.truth()? {
            Some(b) if b == stop => return Ok(Some(stop)),
            Some(_) => {}
            None => result = None,
        }
    }
    Ok(result)
}

fn contains(v: &Value, items: impl Iterator<Item = RedbResult<Value>>) -> RedbResult<Option<bool>> {
    let mut result = Some(false);
    for item in items {
        let item = item?;
        if v.is_null() || item.is_null() {
            result = None;
        } else if v.compare(&item).is_eq() {
            return Ok(Some(true));
        }
    }
    Ok(result)
}

fn call(function: Function, args: &[Expr], env: &Env<'_>) -> RedbResult<Value> {
    let text = |f: fn(&str) -> Value| {
        Ok(match args[0].eval(env)?.cast(ColumnType::Text)? {
            Value::Text(s) => f(&s),
            other => other,
        })
    };
    match function {
        Function::Lower => text(|s| Value::Text(s.to_lowercase())),
        Function::Upper => text(|s| Value::Text(s.to_uppercase())),
        Function::Length => match args[0].eval(env)? {
            Value::Blob(b) => Ok(Value::Int(b.len() as i64)),
            _ => text(|s| Value::Int(s.chars().count() as i64)),
        },
        Function::Abs => {
            // Adding zero rejects text.
            let v = Value::Int(0).arithmetic(Arithmetic::Add, args[0].eval(env)?)?;
            if v.compare(&Value::Int(0)).is_lt() {
                Value::Int(0).arithmetic(Arithmetic::Sub, v)
            } else {
                Ok(v)
            }
        }
        Function::Coalesce => {
            for arg in args {
                let v = arg.eval(env)?;
                if !v.is_null() {
                    return Ok(v);
                }
            }
            Ok(Value::Null)
        }
        Function::NullIf => {
            let (a, b) = (args[0].eval(env)?, args[1].eval(env)?);
            let equal = !b.is_null() && a.compare(&b).is_eq();
            Ok(if equal { Value::Null } else { a })
        }
        // The same text format parameters of this type are bound in.
        Function::Now => {
            Ok(prax_query::filter::FilterValue::from(time::OffsetDateTime::now_utc()).into())
        }
        Function::Uuid => Ok(Value::Text(uuid::Uuid::new_v4().to_string())),
    }
}

/// SQL LIKE: `%` matches any run of characters, `_` any single one.
fn like(text: &str, pattern: &str, escape: Option<char>, ignore_case: bool) -> RedbResult<bool> {
    let same = |a: char, b: char| a == b || (ignore_case && a.to_lowercase().eq(b.to_lowercase()));
    enum Token {
        Any,
        One,
        Char(char),
    }
    let mut tokens = Vec::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        tokens.push(if Some(c) == escape {
            Token::Char(chars.next().ok_or_else(|| {
                RedbError::Type("LIKE pattern ends with its escape character".into())
            })?)
        } else {
            match c {
                '%' => Token::Any,
                '_' => Token::One,
                c => Token::Char(c),
            }
        });
    }
    // Greedy match, backtracking only to the most recent `%`.
    let text: Vec<char> = text.chars().collect();
    let (mut t, mut p) = (0, 0);
    let mut retry: Option<(usize, usize)> = None;
    while t < text.len() {
        match tokens.get(p) {
            Some(Token::Any) => {
                retry = Some((t, p + 1));
                p += 1;
                continue;
            }
            Some(Token::One) => {
                t += 1;
                p += 1;
                continue;
            }
            Some(Token::Char(c)) if same(*c, text[t]) => {
                t += 1;
                p += 1;
                continue;
            }
            _ => {}
        }
        let Some((start, after)) = retry else {
            return Ok(false);
        };
        retry = Some((start + 1, after));
        t = start + 1;
        p = after;
    }
    Ok(tokens[p..].iter().all(|t| matches!(t, Token::Any)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_matches_sql_patterns() {
        let yes = |t, p| assert!(like(t, p, Some('\\'), false).unwrap(), "{t:?} LIKE {p:?}");
        let no = |t, p| {
            assert!(
                !like(t, p, Some('\\'), false).unwrap(),
                "{t:?} NOT LIKE {p:?}"
            )
        };
        yes("", "");
        yes("", "%");
        yes("abc", "abc");
        yes("abc", "a%");
        yes("abc", "%c");
        yes("abc", "%b%");
        yes("abc", "_b_");
        yes("aXbXc", "a%b%c");
        yes("aab", "%ab");
        yes("100%", "100\\%");
        yes("a_b", "a\\_b");
        yes("é", "_");
        no("", "_");
        no("abc", "ab");
        no("abc", "ABC");
        no("1000", "100\\%");
        no("axb", "a\\_b");
        assert!(like("a", "a\\", Some('\\'), false).is_err());
        assert!(like("a\\", "a\\", None, false).unwrap());
        assert!(like("a%b", "AX%B", Some('X'), true).unwrap());
        assert!(!like("acb", "AX%B", Some('X'), true).unwrap());
    }
}
