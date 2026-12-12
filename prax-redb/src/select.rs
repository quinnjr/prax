//! Query plans: which rows to read, and what to do with them.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};
use std::ops::{Bound, ControlFlow};
use std::sync::Arc;

use crate::catalog::TableDef;
use crate::error::{RedbError, RedbResult};
use crate::expr::{Comparison, Env, Expr};
use crate::store::Store;
use crate::value::{Arithmetic, Value, encode_key, encode_key_parts, prefix_end};

/// Receives the key and the cells of each matching row.
pub(crate) type RowVisitor<'a> =
    &'a mut dyn FnMut(&[u8], Vec<Value>) -> RedbResult<ControlFlow<()>>;

/// A row and the key it is stored under.
pub(crate) type StoredRow = (Vec<u8>, Vec<Value>);

// ---------------------------------------------------------------------------
// Scans
// ---------------------------------------------------------------------------

/// Reads the rows of one table that pass a filter.
#[derive(Debug)]
pub(crate) struct Scan {
    pub(crate) table: Arc<TableDef>,
    filter: Option<Expr>,
    access: Access,
}

/// How a scan finds its rows. Always a superset of what the filter accepts.
#[derive(Debug)]
enum Access {
    Full,
    Key {
        /// The primary key, or the position of an index.
        index: Option<usize>,
        /// Allowed values of the leading key columns.
        equal: Vec<Lookup>,
        /// Bounds on the key column after those.
        range: Vec<(Comparison, Lookup)>,
    },
}

/// Values a key column is compared with.
#[derive(Debug)]
struct Lookup(Vec<Expr>);

impl Lookup {
    fn keys(&self, env: &Env<'_>) -> RedbResult<Vec<Vec<u8>>> {
        let mut keys = Vec::with_capacity(self.0.len());
        for e in &self.0 {
            let v = e.eval(env)?;
            // Comparisons with NULL never hold.
            if !v.is_null() {
                keys.push(encode_key_parts([&v]));
            }
        }
        Ok(keys)
    }
}

/// Most key prefixes tried for a combination of several `IN` lists. Beyond
/// it, the remaining key columns are only checked by the filter.
const MAX_COMBINATIONS: usize = 1024;

/// `IN` over constants.
pub(crate) fn in_set(expr: Expr, items: Vec<Value>, negated: bool) -> Expr {
    let total = items.len();
    if total == 0 {
        return Expr::Const(Value::Bool(negated));
    }
    let items: Vec<Value> = items.into_iter().filter(|v| !v.is_null()).collect();
    Expr::InSet {
        expr: Box::new(expr),
        set: items.iter().map(|v| encode_key_parts([v])).collect(),
        has_null: items.len() < total,
        items,
        negated,
    }
}

impl Scan {
    pub(crate) fn new(table: Arc<TableDef>, filter: Option<Expr>) -> Self {
        let access = choose_access(&table, filter.as_ref());
        Self {
            table,
            filter,
            access,
        }
    }

    /// Whether rows arrive in order of `column`.
    fn is_ordered_by(&self, column: usize) -> bool {
        self.table.primary_key == [column]
            && matches!(self.access, Access::Full | Access::Key { index: None, .. })
    }

    /// Visit matching rows, optionally in reverse key order.
    pub(crate) fn visit(
        &self,
        store: &dyn Store,
        outer: Option<&Env<'_>>,
        reverse: bool,
        visit: RowVisitor<'_>,
    ) -> RedbResult<()> {
        let rows = self.table.row_table();
        let mut offer = |key: &[u8], data: &[u8]| {
            let row = self.table.decode(data)?;
            if let Some(filter) = &self.filter {
                let mut env = Env::new(store, &row);
                env.outer = outer;
                if !filter.accepts(&env)? {
                    return Ok(ControlFlow::Continue(()));
                }
            }
            visit(key, row)
        };

        let Access::Key {
            index,
            equal,
            range,
        } = &self.access
        else {
            let everything = (Bound::Unbounded, Bound::Unbounded);
            return store.scan(&rows, everything, reverse, &mut offer);
        };

        // Key expressions only refer to outer queries, so the current row
        // is never read here.
        let mut env = Env::new(store, &[]);
        env.outer = outer;

        // One key prefix per combination of allowed values, in key order
        // and without duplicates.
        let mut prefixes = BTreeSet::from([Vec::new()]);
        let mut complete = true;
        for lookup in equal {
            let keys = lookup.keys(&env)?;
            if prefixes.len() > 1 && prefixes.len().saturating_mul(keys.len()) > MAX_COMBINATIONS {
                complete = false;
                break;
            }
            prefixes = prefixes
                .iter()
                .flat_map(|p| keys.iter().map(move |k| [p.as_slice(), k].concat()))
                .collect();
        }
        let mut bounds = Vec::with_capacity(range.len());
        for (op, lookup) in range.iter().filter(|_| complete) {
            let Some(key) = lookup.keys(&env)?.pop() else {
                return Ok(());
            };
            bounds.push((*op, key));
        }

        let source = match index {
            Some(i) => self.table.index_table(&self.table.indexes[*i]),
            None => rows.clone(),
        };
        let mut prefixes: Vec<Vec<u8>> = prefixes.into_iter().collect();
        if reverse {
            prefixes.reverse();
        }
        let mut stopped = false;
        for prefix in prefixes {
            let Some((start, end)) = key_range(&prefix, &bounds) else {
                continue;
            };
            let range = (
                Bound::Included(start.as_slice()),
                end.as_deref().map_or(Bound::Unbounded, Bound::Excluded),
            );
            store.scan(&source, range, reverse, &mut |key, data| {
                let flow = if index.is_some() {
                    let row = store.get(&rows, data)?.ok_or_else(|| {
                        RedbError::Corrupt(format!("index {source} points at a missing row"))
                    })?;
                    offer(data, &row)?
                } else {
                    offer(key, data)?
                };
                stopped = flow.is_break();
                Ok(flow)
            })?;
            if stopped {
                break;
            }
        }
        Ok(())
    }

    /// Every matching row. Writes collect their targets first, so a
    /// statement never sees its own changes.
    pub(crate) fn collect(&self, store: &dyn Store) -> RedbResult<Vec<StoredRow>> {
        let mut out = Vec::new();
        self.visit(store, None, false, &mut |key, row| {
            out.push((key.to_vec(), row));
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(out)
    }
}

/// Start (inclusive) and end (exclusive) of the keys under `prefix` whose
/// next column satisfies `bounds`; `None` if there can be none.
fn key_range(
    prefix: &[u8],
    bounds: &[(Comparison, Vec<u8>)],
) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let mut start = prefix.to_vec();
    let mut end = prefix_end(prefix);
    let lower_end = |end: &mut Option<Vec<u8>>, new: Option<Vec<u8>>| {
        if let Some(new) = new
            && end.as_ref().is_none_or(|e| new < *e)
        {
            *end = Some(new);
        }
    };
    for (op, key) in bounds {
        let key = [prefix, key].concat();
        match op {
            Comparison::Gt => start = start.max(prefix_end(&key)?),
            Comparison::Ge => start = start.max(key),
            Comparison::Lt => lower_end(&mut end, Some(key)),
            Comparison::Le => lower_end(&mut end, prefix_end(&key)),
            Comparison::Eq | Comparison::Ne => {}
        }
    }
    (end.as_ref().is_none_or(|e| start < *e)).then_some((start, end))
}

/// A filter condition usable as a key lookup on `column`.
struct Condition<'a> {
    column: usize,
    op: Comparison,
    values: Vec<&'a Expr>,
    constants: &'a [Value],
}

impl Condition<'_> {
    fn lookup(&self) -> Lookup {
        let constants = self.constants.iter().cloned().map(Expr::Const);
        let values = self.values.iter().filter_map(|e| copy_key(e));
        Lookup(constants.chain(values).collect())
    }
}

/// Copy a row-independent expression (see [`Expr::is_row_independent`]).
fn copy_key(e: &Expr) -> Option<Expr> {
    let copy = |e: &Expr| copy_key(e).map(Box::new);
    Some(match e {
        Expr::Const(v) => Expr::Const(v.clone()),
        Expr::Column { depth, index, ty } => Expr::Column {
            depth: *depth,
            index: *index,
            ty: *ty,
        },
        Expr::Negate(e) => Expr::Negate(copy(e)?),
        Expr::Cast(e, ty) => Expr::Cast(copy(e)?, *ty),
        Expr::Convert(e, ty) => Expr::Convert(copy(e)?, *ty),
        Expr::Arithmetic(op, a, b) => Expr::Arithmetic(*op, copy(a)?, copy(b)?),
        Expr::Concat(a, b) => Expr::Concat(copy(a)?, copy(b)?),
        _ => return None,
    })
}

fn conditions(filter: &Expr) -> Vec<Condition<'_>> {
    let parts = match filter {
        Expr::And(parts) => parts.as_slice(),
        single => std::slice::from_ref(single),
    };
    let mut out = Vec::new();
    for part in parts {
        match part {
            Expr::And(_) => out.extend(conditions(part)),
            Expr::Compare(op, a, b) if *op != Comparison::Ne => {
                for (op, column, value) in [(*op, a, b), (op.flip(), b, a)] {
                    if let Expr::Column {
                        depth: 0, index, ..
                    } = **column
                        && value.is_row_independent()
                    {
                        out.push(Condition {
                            column: index,
                            op,
                            values: vec![value],
                            constants: &[],
                        });
                    }
                }
            }
            Expr::InSet {
                expr,
                items,
                negated: false,
                ..
            } => {
                if let Expr::Column {
                    depth: 0, index, ..
                } = **expr
                {
                    out.push(Condition {
                        column: index,
                        op: Comparison::Eq,
                        values: Vec::new(),
                        constants: items,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

fn choose_access(table: &TableDef, filter: Option<&Expr>) -> Access {
    let conditions = filter.map(conditions).unwrap_or_default();
    let mut best = (0, Access::Full);
    let keys = std::iter::once((None, &table.primary_key, true)).chain(
        table
            .indexes
            .iter()
            .enumerate()
            .map(|(i, index)| (Some(i), &index.columns, index.unique)),
    );
    for (index, columns, unique) in keys {
        let mut equal = Vec::new();
        for column in columns {
            let Some(c) = conditions
                .iter()
                .find(|c| c.column == *column && c.op == Comparison::Eq)
            else {
                break;
            };
            equal.push(c.lookup());
        }
        let range: Vec<_> = columns
            .get(equal.len())
            .map(|next| {
                conditions
                    .iter()
                    .filter(|c| c.column == *next)
                    .map(|c| (c.op, c.lookup()))
                    .collect()
            })
            .unwrap_or_default();
        if equal.is_empty() && range.is_empty() {
            continue;
        }
        // Prefer a whole unique key, then more equal columns, then a range;
        // break ties in favour of the primary key, which needs no second
        // read per row.
        let whole = unique && equal.len() == columns.len();
        let score = usize::from(whole) * 1_000_000
            + equal.len() * 1_000
            + usize::from(!range.is_empty()) * 10
            + usize::from(index.is_none());
        if score > best.0 {
            best = (
                score,
                Access::Key {
                    index,
                    equal,
                    range,
                },
            );
        }
    }
    best.1
}

// ---------------------------------------------------------------------------
// Aggregates
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AggregateKind {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

/// One aggregate call. Without an argument it counts rows.
#[derive(Debug)]
pub(crate) struct Aggregate {
    pub(crate) kind: AggregateKind,
    pub(crate) argument: Option<Expr>,
    pub(crate) distinct: bool,
}

struct Accumulator<'a> {
    spec: &'a Aggregate,
    seen: HashSet<Vec<u8>>,
    count: i64,
    value: Value,
}

impl<'a> Accumulator<'a> {
    fn new(spec: &'a Aggregate) -> Self {
        Self {
            spec,
            seen: HashSet::new(),
            count: 0,
            value: Value::Null,
        }
    }

    /// Take in a row. Returns whether it holds the new minimum or maximum.
    fn add(&mut self, env: &Env<'_>) -> RedbResult<bool> {
        let Some(argument) = &self.spec.argument else {
            self.count += 1;
            return Ok(false);
        };
        let v = argument.eval(env)?;
        if v.is_null() || (self.spec.distinct && !self.seen.insert(encode_key_parts([&v]))) {
            return Ok(false);
        }
        self.count += 1;
        let replace = |wanted: Ordering| self.value.is_null() || v.compare(&self.value) == wanted;
        match self.spec.kind {
            AggregateKind::Count => {}
            AggregateKind::Sum | AggregateKind::Avg => {
                let start = match self.value {
                    Value::Null => Value::Int(0),
                    _ => std::mem::replace(&mut self.value, Value::Null),
                };
                self.value = start.arithmetic(Arithmetic::Add, v)?;
            }
            AggregateKind::Min => {
                if replace(Ordering::Less) {
                    self.value = v;
                    return Ok(true);
                }
            }
            AggregateKind::Max => {
                if replace(Ordering::Greater) {
                    self.value = v;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn finish(self) -> RedbResult<Value> {
        match (self.spec.kind, self.value) {
            (AggregateKind::Count, _) => Ok(Value::Int(self.count)),
            (AggregateKind::Avg, Value::Int(sum)) => {
                Ok(Value::Real(sum as f64 / self.count as f64))
            }
            (AggregateKind::Avg, sum) => sum.arithmetic(Arithmetic::Div, Value::Int(self.count)),
            (_, value) => Ok(value),
        }
    }
}

// ---------------------------------------------------------------------------
// SELECT
// ---------------------------------------------------------------------------

/// One `ORDER BY` key.
#[derive(Debug)]
pub(crate) struct SortKey {
    pub(crate) expr: Expr,
    pub(crate) descending: bool,
    pub(crate) nulls_first: bool,
}

/// A compiled `SELECT`.
#[derive(Debug)]
pub(crate) struct SelectPlan {
    pub(crate) scan: Option<Scan>,
    /// Filter of a query without a table.
    pub(crate) condition: Option<Expr>,
    pub(crate) columns: Arc<[String]>,
    pub(crate) output: Vec<Expr>,
    pub(crate) grouped: bool,
    pub(crate) group_by: Vec<Expr>,
    pub(crate) aggregates: Vec<Aggregate>,
    pub(crate) having: Option<Expr>,
    pub(crate) order_by: Vec<SortKey>,
    pub(crate) distinct: bool,
    pub(crate) limit: Option<usize>,
    pub(crate) offset: usize,
}

impl SelectPlan {
    /// Whether this refers to a query more than `level` queries out.
    pub(crate) fn reaches_outside(&self, level: usize) -> bool {
        let filter = self.scan.as_ref().and_then(|s| s.filter.as_ref());
        self.output
            .iter()
            .chain(&self.group_by)
            .chain(filter)
            .chain(&self.condition)
            .chain(&self.having)
            .chain(self.order_by.iter().map(|k| &k.expr))
            .chain(self.aggregates.iter().filter_map(|a| a.argument.as_ref()))
            .any(|e| e.reaches_outside(level))
    }

    /// Run the query and return its output rows, at most `max` of them.
    pub(crate) fn run(
        &self,
        store: &dyn Store,
        outer: Option<&Env<'_>>,
        max: Option<usize>,
    ) -> RedbResult<Vec<Vec<Value>>> {
        let limit = match (self.limit, max) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if limit == Some(0) {
            return Ok(Vec::new());
        }
        let wanted = limit.map(|l| l.saturating_add(self.offset));

        let mut out = Vec::new();
        if self.grouped {
            self.run_grouped(store, outer, &mut out)?;
        } else {
            self.run_plain(store, outer, wanted, &mut out)?;
        }

        if !out.is_empty() && !out[0].0.is_empty() {
            out.sort_by(|a, b| self.compare_keys(&a.0, &b.0));
        }
        let mut seen = HashSet::new();
        Ok(out
            .into_iter()
            .map(|(_, row)| row)
            .filter(|row| !self.distinct || seen.insert(encode_key_parts(row)))
            .skip(self.offset)
            .take(limit.unwrap_or(usize::MAX))
            .collect())
    }

    fn compare_keys(&self, a: &[Value], b: &[Value]) -> Ordering {
        for ((a, b), key) in a.iter().zip(b).zip(&self.order_by) {
            let order = match (a.is_null(), b.is_null()) {
                (true, true) => Ordering::Equal,
                (true, false) if key.nulls_first => Ordering::Less,
                (true, false) => Ordering::Greater,
                (false, true) if key.nulls_first => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) if key.descending => b.compare(a),
                (false, false) => a.compare(b),
            };
            if order.is_ne() {
                return order;
            }
        }
        Ordering::Equal
    }

    /// Evaluate the sort keys and output columns of one row.
    fn emit(&self, env: &Env<'_>, sort: bool) -> RedbResult<(Vec<Value>, Vec<Value>)> {
        let keys = if sort {
            let keys = self.order_by.iter().map(|k| k.expr.eval(env));
            keys.collect::<RedbResult<_>>()?
        } else {
            Vec::new()
        };
        let row = self.output.iter().map(|e| e.eval(env));
        Ok((keys, row.collect::<RedbResult<_>>()?))
    }

    fn run_plain(
        &self,
        store: &dyn Store,
        outer: Option<&Env<'_>>,
        wanted: Option<usize>,
        out: &mut Vec<(Vec<Value>, Vec<Value>)>,
    ) -> RedbResult<()> {
        let Some(scan) = &self.scan else {
            let mut env = Env::new(store, &[]);
            env.outer = outer;
            let passes = match &self.condition {
                Some(c) => c.accepts(&env)?,
                None => true,
            };
            if passes {
                out.push(self.emit(&env, false)?);
            }
            return Ok(());
        };

        // A scan in primary-key order needs no sort. The key is unique, so
        // any further sort keys cannot matter.
        let natural = match self.order_by.first() {
            Some(SortKey {
                expr: Expr::Column {
                    depth: 0, index, ..
                },
                descending,
                ..
            }) if scan.is_ordered_by(*index) => Some(*descending),
            _ => None,
        };
        let sort = !self.order_by.is_empty() && natural.is_none();
        let stop_at = wanted.filter(|_| !sort && !self.distinct);
        let reverse = natural.unwrap_or(false);
        scan.visit(store, outer, reverse, &mut |_, row| {
            let mut env = Env::new(store, &row);
            env.outer = outer;
            out.push(self.emit(&env, sort)?);
            Ok(if stop_at.is_some_and(|n| out.len() >= n) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })
    }

    fn run_grouped(
        &self,
        store: &dyn Store,
        outer: Option<&Env<'_>>,
        out: &mut Vec<(Vec<Value>, Vec<Value>)>,
    ) -> RedbResult<()> {
        let mut groups: Vec<(Vec<Value>, Vec<Accumulator<'_>>)> = Vec::new();
        let start = || self.aggregates.iter().map(Accumulator::new).collect();

        if let Some(scan) = &self.scan {
            let counts_all = self.group_by.is_empty()
                && scan.filter.is_none()
                && self.aggregates.iter().all(|a| a.argument.is_none());
            if counts_all {
                // COUNT(*) over a whole table is stored by redb.
                let count = store.len(&scan.table.row_table())?;
                let mut accumulators: Vec<Accumulator<'_>> = start();
                for a in &mut accumulators {
                    a.count = i64::try_from(count).unwrap_or(i64::MAX);
                }
                groups.push((vec![Value::Null; scan.table.columns.len()], accumulators));
            } else {
                // Like SQLite, read columns that are not grouped from the row
                // with the minimum or maximum.
                let extreme = self
                    .aggregates
                    .iter()
                    .position(|a| matches!(a.kind, AggregateKind::Min | AggregateKind::Max));
                let mut positions = std::collections::HashMap::new();
                scan.visit(store, outer, false, &mut |_, row| {
                    let mut env = Env::new(store, &row);
                    env.outer = outer;
                    let mut key = Vec::new();
                    for e in &self.group_by {
                        encode_key(&mut key, &e.eval(&env)?);
                    }
                    let i = *positions.entry(key).or_insert_with(|| {
                        groups.push((row.clone(), start()));
                        groups.len() - 1
                    });
                    let (shown, accumulators) = &mut groups[i];
                    for (j, a) in accumulators.iter_mut().enumerate() {
                        if a.add(&env)? && extreme == Some(j) {
                            shown.clone_from(&row);
                        }
                    }
                    Ok(ControlFlow::Continue(()))
                })?;
                if groups.is_empty() && self.group_by.is_empty() {
                    groups.push((vec![Value::Null; scan.table.columns.len()], start()));
                }
            }
        } else {
            return Err(RedbError::Unsupported(
                "aggregates without a FROM clause".into(),
            ));
        }

        for (row, accumulators) in groups {
            let aggregates = accumulators
                .into_iter()
                .map(Accumulator::finish)
                .collect::<RedbResult<Vec<_>>>()?;
            let env = Env {
                store,
                row: &row,
                aggregates: &aggregates,
                outer,
            };
            let passes = match &self.having {
                Some(h) => h.accepts(&env)?,
                None => true,
            };
            if passes {
                out.push(self.emit(&env, true)?);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(i: i64) -> Vec<u8> {
        encode_key_parts([&Value::Int(i)])
    }

    #[test]
    fn key_ranges_follow_the_operators() {
        let contains = |bounds: &[(Comparison, Vec<u8>)], i: i64| {
            key_range(&[], bounds).is_some_and(|(start, end)| {
                let key = int(i);
                key >= start && end.is_none_or(|e| key < e)
            })
        };
        let gt = [(Comparison::Gt, int(5))];
        assert!(!contains(&gt, 5) && contains(&gt, 6) && contains(&gt, 51));
        let ge = [(Comparison::Ge, int(5))];
        assert!(!contains(&ge, 4) && contains(&ge, 5));
        let lt = [(Comparison::Lt, int(5))];
        assert!(contains(&lt, 4) && !contains(&lt, 5));
        let le = [(Comparison::Le, int(5))];
        assert!(contains(&le, 5) && !contains(&le, 6));
        let both = [(Comparison::Gt, int(1)), (Comparison::Lt, int(3))];
        assert!(!contains(&both, 1) && contains(&both, 2) && !contains(&both, 3));
        let empty = [(Comparison::Gt, int(3)), (Comparison::Lt, int(1))];
        assert!(key_range(&[], &empty).is_none());
    }
}
