//! Counters that move when other columns of their row change.
//!
//! Declared with `@increment_on_change([passwordHash, status])` in a schema
//! or `#[prax(increment_on_change(password_hash, status))]` on a derived
//! model. Every typed update of the model then adds the counter to its own
//! `SET` list, so the comparison and the increment happen in the statement
//! that makes the change, under the row lock it takes.

use crate::dialect::SqlDialect;
use crate::error::{QueryError, QueryResult};
use crate::filter::FilterValue;
use crate::inputs::WriteOp;

/// A column that is incremented when an update changes one it watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeCounter {
    /// The counter's column.
    pub column: &'static str,
    /// The columns it watches.
    pub watches: &'static [&'static str],
}

impl ChangeCounter {
    /// The writes among `updates` this counter has to compare: none when the
    /// update sets the counter itself, which it may do to any value.
    fn watched<'a>(
        &'a self,
        updates: &'a [(String, WriteOp)],
    ) -> impl Iterator<Item = &'a (String, WriteOp)> {
        let sets_itself = updates.iter().any(|(col, _)| same_column(col, self.column));
        updates.iter().filter(move |(col, _)| {
            !sets_itself && self.watches.iter().any(|w| same_column(col, w))
        })
    }
}

/// Whether a caller's spelling of a column, quoted or not, names `column`.
fn same_column(written: &str, column: &str) -> bool {
    written
        .trim_matches(['"', '`', '[', ']'])
        .eq_ignore_ascii_case(column)
}

/// Refuse `updates` that would move a counter where the database has no way
/// to say so: leaving the counter behind silently is what it exists to stop.
pub(crate) fn check_supported(
    counters: &[ChangeCounter],
    updates: &[(String, WriteOp)],
    dialect: &dyn SqlDialect,
) -> QueryResult<()> {
    for counter in counters {
        if counter.watched(updates).next().is_some() && dialect.distinct_sql("a", "b").is_none() {
            return Err(QueryError::unsupported(format!(
                "`{}` counts changes of other columns, and this database cannot compare and \
                 increment in one update",
                counter.column
            )));
        }
    }
    Ok(())
}

/// How a `SET` list spells its columns.
pub(crate) struct SetStyle<'a> {
    pub dialect: &'a dyn SqlDialect,
    /// Quote the columns.
    pub quoted: bool,
    /// The table, as written in the statement, to read current values from.
    /// An upsert needs it: PostgreSQL has two rows in scope there and calls a
    /// bare column ambiguous.
    pub row: Option<&'a str>,
}

/// The `SET` list for `updates` and the counters they move, with its
/// parameters, numbered from `next`.
///
/// Counters come first: MySQL assigns from left to right, and would compare
/// with the new value after it.
pub(crate) fn set_clause(
    updates: &[(String, WriteOp)],
    counters: &[ChangeCounter],
    style: &SetStyle<'_>,
    mut next: usize,
) -> (String, Vec<FilterValue>) {
    let dialect = style.dialect;
    let name = |column: &str| {
        if style.quoted {
            dialect.quote_ident(column)
        } else {
            column.to_string()
        }
    };
    let current = |column: &str| match style.row {
        Some(row) => format!("{row}.{}", name(column)),
        None => name(column),
    };
    let mut parts = Vec::with_capacity(updates.len() + counters.len());
    let mut params = Vec::with_capacity(updates.len());
    let mut value_of = |column: &str, op: &WriteOp| {
        let (sql, value) = op.value_sql(&current(column), &dialect.placeholder(next));
        if let Some(value) = value {
            params.push(value);
            next += 1;
        }
        sql
    };

    for counter in counters {
        if dialect.distinct_sql("a", "b").is_none() {
            // Refused by `check_supported` if the counter would move.
            break;
        }
        let changed: Vec<String> = counter
            .watched(updates)
            .filter_map(|(column, op)| {
                let (old, new) = (current(column), value_of(column, op));
                let is_json = matches!(
                    op,
                    WriteOp::Set(
                        FilterValue::Json(_) | FilterValue::List(_) | FilterValue::Array(_)
                    )
                );
                if is_json {
                    dialect.distinct_sql(&dialect.json_sql(&old), &dialect.json_sql(&new))
                } else {
                    dialect.distinct_sql(&old, &new)
                }
            })
            .collect();
        if !changed.is_empty() {
            let old = current(counter.column);
            parts.push(format!(
                "{} = CASE WHEN {} THEN {old} + 1 ELSE {old} END",
                name(counter.column),
                changed.join(" OR "),
            ));
        }
    }
    for (column, op) in updates {
        let value = value_of(column, op);
        parts.push(format!("{} = {value}", name(column)));
    }
    (parts.join(", "), params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dialect::{Cql, Mssql, Mysql, Postgres, Sqlite};

    const EPOCH: ChangeCounter = ChangeCounter {
        column: "epoch",
        watches: &["hash", "status"],
    };

    fn set(column: &str, value: &str) -> (String, WriteOp) {
        (
            column.into(),
            WriteOp::Set(FilterValue::String(value.into())),
        )
    }

    fn render(updates: &[(String, WriteOp)], dialect: &dyn SqlDialect) -> (String, usize) {
        let style = SetStyle {
            dialect,
            quoted: false,
            row: None,
        };
        let (sql, params) = set_clause(updates, &[EPOCH], &style, 1);
        (sql, params.len())
    }

    /// The counter is compared before anything is assigned, in each
    /// database's own spelling, with a parameter of its own.
    #[test]
    fn a_watched_write_moves_the_counter() {
        let updates = [set("hash", "x"), set("name", "n")];
        for (dialect, expected) in [
            (
                &Postgres as &dyn SqlDialect,
                "epoch = CASE WHEN hash IS DISTINCT FROM $1 THEN epoch + 1 ELSE epoch END, \
                 hash = $2, name = $3",
            ),
            (
                &Sqlite,
                "epoch = CASE WHEN hash IS NOT ?1 THEN epoch + 1 ELSE epoch END, \
                 hash = ?2, name = ?3",
            ),
            (
                &Mysql,
                "epoch = CASE WHEN NOT (hash <=> ?) THEN epoch + 1 ELSE epoch END, \
                 hash = ?, name = ?",
            ),
            (
                &Mssql,
                "epoch = CASE WHEN EXISTS (SELECT hash EXCEPT SELECT @P1) THEN epoch + 1 \
                 ELSE epoch END, hash = @P2, name = @P3",
            ),
        ] {
            assert_eq!(render(&updates, dialect), (expected.to_string(), 3));
        }
    }

    /// MySQL compares JSON with JSON, not with a string that spells it.
    #[test]
    fn json_is_compared_as_json() {
        for value in [
            FilterValue::Json(serde_json::json!({"a": 1})),
            FilterValue::List(vec![FilterValue::Int(1)]),
        ] {
            let updates = [("hash".to_string(), WriteOp::Set(value))];
            assert_eq!(
                render(&updates, &Mysql).0,
                "epoch = CASE WHEN NOT (JSON_EXTRACT(hash, '$') <=> JSON_EXTRACT(?, '$')) \
                 THEN epoch + 1 ELSE epoch END, hash = ?"
            );
            let on_postgres = render(&updates, &Postgres).0;
            assert!(on_postgres.contains("hash IS DISTINCT FROM $1 THEN"));
        }
    }

    /// Two watched columns move it once; `NULL` takes no parameter.
    #[test]
    fn several_watched_writes_move_the_counter_once() {
        let updates = [("hash".to_string(), WriteOp::Unset), set("\"Status\"", "s")];
        assert_eq!(
            render(&updates, &Postgres),
            (
                "epoch = CASE WHEN hash IS DISTINCT FROM NULL OR \"Status\" IS DISTINCT FROM $1 \
                 THEN epoch + 1 ELSE epoch END, hash = NULL, \"Status\" = $2"
                    .to_string(),
                2
            )
        );
    }

    /// Nothing is added when nothing watched is written, or when the update
    /// sets the counter itself.
    #[test]
    fn other_writes_leave_the_counter_alone() {
        assert_eq!(render(&[set("name", "n")], &Postgres).0, "name = $1");
        let explicit = [
            set("hash", "x"),
            ("epoch".to_string(), WriteOp::Increment(FilterValue::Int(1))),
        ];
        assert_eq!(
            render(&explicit, &Postgres).0,
            "hash = $1, epoch = epoch + $2"
        );
    }

    /// An upsert reads the existing row by its table's name.
    #[test]
    fn an_upsert_names_the_row_it_reads() {
        let style = SetStyle {
            dialect: &Postgres,
            quoted: true,
            row: Some("\"users\""),
        };
        let updates = [("hash".to_string(), WriteOp::Increment(FilterValue::Int(2)))];
        assert_eq!(
            set_clause(&updates, &[EPOCH], &style, 4).0,
            "\"epoch\" = CASE WHEN \"users\".\"hash\" IS DISTINCT FROM \"users\".\"hash\" + $4 \
             THEN \"users\".\"epoch\" + 1 ELSE \"users\".\"epoch\" END, \
             \"hash\" = \"users\".\"hash\" + $5"
        );
    }

    /// A database that cannot do it refuses, and only where it matters.
    #[test]
    fn a_database_without_the_comparison_refuses() {
        assert!(check_supported(&[EPOCH], &[set("hash", "x")], &Cql).is_err());
        assert!(check_supported(&[EPOCH], &[set("name", "x")], &Cql).is_ok());
        assert!(check_supported(&[EPOCH], &[set("hash", "x")], &Postgres).is_ok());
    }
}
