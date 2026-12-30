//! SQL generation for migrations.

use crate::checks::CheckDiff;
use crate::dialect::SqlBackend;
use crate::dialect::SupportsGeneratedColumns;
use crate::diff::{
    EnumAlterDiff, EnumDiff, ExtensionDiff, FieldAlterDiff, FieldDiff, ForeignKeyDiff, IndexDiff,
    ModelAlterDiff, ModelDiff, SchemaDiff, ViewDependency, ViewDiff,
};
use crate::procedure::{DatabaseType as ProcedureDbType, ProcedureSqlGenerator};
use crate::timescale::sql as timescale_sql;
use crate::txscan::{ViewQuery, view_query};
use prax_schema::ast::{IndexOrder, NullsOrder, Schema, SortOrder};
use std::collections::HashSet;

/// The `down` side of a generated migration: the inverse of each `up`
/// statement, or the `up` statements that have no safe inverse.
///
/// Inverses are recorded in `up` order and emitted reversed, so rollback
/// undoes the migration in exactly the reverse order it was applied. When
/// any `up` statement is irreversible the migration gets no `down` at all:
/// a partial `down` would "succeed" while leaving part of the migration in
/// place.
#[derive(Debug, Default)]
struct DownPlan {
    inverses: Vec<String>,
    irreversible: Vec<String>,
}

impl DownPlan {
    /// Record the inverse of the `up` statement just emitted: an empty one
    /// when undoing the others is enough.
    fn undo(&mut self, inverse: impl Into<String>) {
        let inverse = inverse.into();
        if !inverse.is_empty() {
            self.inverses.push(inverse);
        }
    }

    /// Record an `up` statement that has no safe inverse.
    fn irreversible(&mut self, up: &str) {
        self.irreversible.push(statement_summary(up));
    }

    /// Record a paired `up` statement: `Some` inverse, or `None` when the
    /// statement cannot be undone.
    fn record(&mut self, step: &Paired) {
        match &step.down {
            Some(inverse) => self.undo(inverse.clone()),
            None => self.irreversible(&step.up),
        }
    }

    /// The `down` SQL (empty when anything is irreversible) and the
    /// irreversible statements.
    fn finish(self, separator: &str) -> (String, Vec<String>) {
        if !self.irreversible.is_empty() {
            return (String::new(), self.irreversible);
        }
        let mut inverses = self.inverses;
        inverses.reverse();
        (inverses.join(separator), Vec::new())
    }
}

/// A generated `up` statement and its inverse (`None`: no safe inverse).
#[derive(Debug, Clone)]
struct Paired {
    up: String,
    down: Option<String>,
}

impl Paired {
    fn reversible(up: String, down: String) -> Self {
        Self {
            up,
            down: Some(down),
        }
    }

    fn irreversible(up: String) -> Self {
        Self { up, down: None }
    }
}

/// Whether every column of dropped foreign key `fk` is kept by `alter` (its
/// table's alter), so the down can add it back.
fn foreign_key_columns_kept(fk: &ForeignKeyDiff, alter: &ModelAlterDiff) -> bool {
    !fk.columns.iter().any(|c| alter.drop_fields.contains(c))
}

/// A one-line summary of a statement for the irreversible list: its first
/// line, trimmed.
fn statement_summary(sql: &str) -> String {
    let first = sql.trim().lines().next().unwrap_or_default().trim();
    if sql.trim().lines().nth(1).is_some() {
        format!("{first} …")
    } else {
        first.to_string()
    }
}

/// The procedure and trigger changes with no safe inverse: drops (the old
/// definition is gone) and alters (the old definition cannot be restored
/// uniformly across dialects). Creates are undone by dropping them.
fn record_procedures(
    proc_diff: &crate::procedure::ProcedureDiff,
    proc_up: &str,
    proc_down: &str,
    down: &mut DownPlan,
) {
    let irreversible: Vec<String> = proc_diff
        .drop
        .iter()
        .map(|name| format!("DROP FUNCTION/PROCEDURE {name}"))
        .chain(
            proc_diff
                .alter
                .iter()
                .map(|a| format!("ALTER FUNCTION/PROCEDURE {}", a.new.qualified_name())),
        )
        .chain(
            proc_diff
                .drop_triggers
                .iter()
                .map(|name| format!("DROP TRIGGER {name}")),
        )
        .chain(
            proc_diff
                .alter_triggers
                .iter()
                .map(|a| format!("ALTER TRIGGER {}", a.new.name)),
        )
        .collect();
    if !irreversible.is_empty() {
        for stmt in &irreversible {
            down.irreversible(stmt);
        }
        return;
    }
    if !proc_up.is_empty() && !proc_down.is_empty() {
        down.undo(proc_down.to_string());
    }
}

/// Whether a TimescaleDB `down` line marks its change irreversible.
fn is_irreversible_marker(line: &str) -> bool {
    line.starts_with("-- irreversible:")
}

/// SQL generator for PostgreSQL.
/// The `ALTER COLUMN` steps of a nullability and default change, in the
/// PostgreSQL syntax DuckDB shares, each with its inverse: `DROP NOT NULL`
/// and `SET NOT NULL` undo each other, a new default is undone by the old one
/// (or `DROP DEFAULT`), and a removed default (`old_default` set,
/// `new_default` not) is dropped and restored by setting the old one.
fn nullability_and_default_steps(table: &str, field: &FieldAlterDiff) -> Vec<Paired> {
    let column = &field.column_name;
    let alter =
        |action: &str| format!("ALTER TABLE \"{table}\" ALTER COLUMN \"{column}\" {action};");
    let mut stmts = Vec::new();
    if let Some(nullable) = field.new_nullable {
        let (up, down) = if nullable {
            ("DROP NOT NULL", "SET NOT NULL")
        } else {
            ("SET NOT NULL", "DROP NOT NULL")
        };
        stmts.push(Paired::reversible(alter(up), alter(down)));
    }
    let restore = |old: &Option<String>| match old {
        Some(old) => alter(&format!("SET DEFAULT {old}")),
        None => alter("DROP DEFAULT"),
    };
    match (&field.new_default, &field.old_default) {
        (Some(new), old) => stmts.push(Paired::reversible(
            alter(&format!("SET DEFAULT {new}")),
            restore(old),
        )),
        (None, Some(_)) => stmts.push(Paired::reversible(
            alter("DROP DEFAULT"),
            restore(&field.old_default),
        )),
        (None, None) => {}
    }
    stmts
}

/// The MySQL form of a default rendered in PostgreSQL form, of a column of
/// MySQL type `sql_type`: `uuid()`'s `gen_random_uuid()` is `(UUID())`, and
/// a text, blob or JSON column's is in parentheses.
pub(crate) fn mysql_default(default: &str, sql_type: &str) -> String {
    let precision = crate::column_types::mysql_time_precision(sql_type);
    if let Some(utc) = crate::column_types::mysql_utc_literal(default, sql_type) {
        return utc;
    }
    match (default, precision) {
        ("gen_random_uuid()", _) => "(UUID())".to_string(),
        // MySQL wants the column's precision.
        ("CURRENT_TIMESTAMP", Some(precision)) => format!("CURRENT_TIMESTAMP({precision})"),
        (other, _)
            if crate::column_types::mysql_default_is_expression(sql_type)
                && !other.starts_with('(') =>
        {
            format!("({})", mysql_literal(other))
        }
        (other, _) => mysql_literal(other),
    }
}

/// `default` with the backslashes of a string literal doubled: MySQL reads
/// one as an escape, which standard SQL does not.
fn mysql_literal(default: &str) -> String {
    if default.starts_with('\'') {
        default.replace('\\', "\\\\")
    } else {
        default.to_string()
    }
}

/// The SQL Server form of a default rendered in PostgreSQL form:
/// `gen_random_uuid()` is `NEWID()`, and `TRUE` and `FALSE`, which it does
/// not have, are 1 and 0.
fn mssql_default(default: &str) -> String {
    match default {
        "gen_random_uuid()" => "NEWID()".to_string(),
        "TRUE" => "1".to_string(),
        "FALSE" => "0".to_string(),
        other => other.to_string(),
    }
}

/// A T-SQL statement dropping the default constraint of `table`.`column`,
/// whatever the server named it, if there is one.
fn mssql_drop_default(table: &str, column: &str) -> String {
    let bracket = |name: &str| format!("[{}]", name.replace(']', "]]"));
    let literal = |text: &str| text.replace('\'', "''");
    format!(
        "DECLARE @prax_drop_default nvarchar(max) = (SELECT N'ALTER TABLE {table_b} DROP \
         CONSTRAINT ' + QUOTENAME(dc.name) FROM sys.default_constraints dc JOIN sys.columns c \
         ON c.object_id = dc.parent_object_id AND c.column_id = dc.parent_column_id WHERE \
         dc.parent_object_id = OBJECT_ID(N'{table_l}') AND c.name = N'{column_l}'); IF \
         @prax_drop_default IS NOT NULL EXEC sp_executesql @prax_drop_default;",
        table_b = literal(&bracket(table)),
        table_l = literal(&bracket(table)),
        column_l = literal(column),
    )
}

/// Whether `alter` drops or changes something of its table, and not only adds
/// to it.
fn takes_something_away(alter: &ModelAlterDiff) -> bool {
    let is_key_dropped = alter
        .primary_key
        .as_ref()
        .is_some_and(|change| !change.is_rename() && change.old.is_some());
    is_key_dropped
        || !alter.alter_fields.is_empty()
        || !alter.drop_fields.is_empty()
        || !alter.change_indexes.is_empty()
        || !alter.drop_indexes.is_empty()
        || !alter.drop_foreign_keys.is_empty()
        || !alter.rename_foreign_keys.is_empty()
}

/// One T-SQL batch that runs `statements` in a transaction, all or none: an
/// error rolls it back and ends the batch (`XACT_ABORT`), whatever the
/// client does with the batches after it.
fn mssql_transaction(statements: &[&str]) -> String {
    let mut batch = vec![
        "SET XACT_ABORT ON;".to_string(),
        "BEGIN TRANSACTION;".to_string(),
    ];
    let statements = statements.iter().filter(|s| !s.is_empty());
    batch.extend(statements.enumerate().map(|(i, s)| number_variables(s, i)));
    batch.push("COMMIT TRANSACTION;".to_string());
    batch.join("\n")
}

/// `statement` with `n` after the names of prax's own variables, each of
/// which can be declared once in a batch. Text in quotes or brackets is left
/// as it is.
fn number_variables(statement: &str, n: usize) -> String {
    let mut out = String::with_capacity(statement.len());
    let mut rest = statement;
    while let Some(at) = rest.find(['\'', '[', '@']) {
        let (before, from) = rest.split_at(at);
        out.push_str(before);
        let close = match &from[..1] {
            "'" => '\'',
            "[" => ']',
            _ => {
                let end = from[1..]
                    .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .map_or(from.len(), |end| end + 1);
                let (name, after) = from.split_at(end);
                out.push_str(name);
                if name.starts_with("@prax_") {
                    out.push_str(&format!("_{n}"));
                }
                rest = after;
                continue;
            }
        };
        // A doubled quote ends the text and begins another: the same.
        let end = from[1..].find(close).map_or(from.len(), |end| end + 2);
        let (text, after) = from.split_at(end);
        out.push_str(text);
        rest = after;
    }
    out.push_str(rest);
    out
}

/// A T-SQL statement renaming index `from` of `table`, and the UNIQUE
/// constraint it is of, if any, to `to`.
fn mssql_rename_index(table: &str, from: &str, to: &str) -> String {
    let bracket = |name: &str| format!("[{}]", name.replace(']', "]]"));
    let literal = |text: &str| text.replace('\'', "''");
    format!(
        "EXEC sp_rename N'{}.{}', N'{}', N'INDEX';",
        literal(&bracket(table)),
        literal(&bracket(from)),
        literal(to)
    )
}

/// The MySQL type of a column of `sql_type` (as the differ names it).
pub(crate) fn mysql_column_type(sql_type: &str) -> String {
    match sql_type {
        "INTEGER" => "INT",
        // Default length for VARCHAR; `@db.Text` is `MYSQL_TEXT`.
        "TEXT" => "VARCHAR(255)",
        crate::column_types::MYSQL_TEXT => "TEXT",
        "DOUBLE PRECISION" => "DOUBLE",
        "TIMESTAMP WITH TIME ZONE" => "DATETIME",
        "BOOLEAN" => "TINYINT(1)",
        "BYTEA" => "BLOB",
        "JSONB" | "JSON" => "JSON",
        // MySQL has no arrays: a list is stored as a JSON array.
        t if t.ends_with("[]") => "JSON",
        other => other,
    }
    .to_string()
}

/// The SQLite type of a column of `sql_type` (as the differ names it).
pub(crate) fn sqlite_column_type(sql_type: &str) -> String {
    match sql_type {
        "BIGINT" => "INTEGER",
        "DOUBLE PRECISION" => "REAL",
        "TIMESTAMP WITH TIME ZONE" | "DATETIME" => "TEXT", // SQLite stores dates as TEXT
        "BOOLEAN" => "INTEGER",
        "BYTEA" | "BLOB" => "BLOB",
        "JSONB" | "JSON" => "TEXT", // SQLite stores JSON as TEXT
        // SQLite has no arrays: a list is stored as JSON text.
        t if t.ends_with("[]") => "TEXT",
        other => other,
    }
    .to_string()
}

/// Whether `default`, rendered for a column, is a constant: a number, a
/// string or blob literal, `TRUE`, `FALSE` or `NULL`. SQLite refuses
/// `ADD COLUMN` with any other on a table with rows, `CURRENT_TIMESTAMP`
/// included.
fn is_constant(default: &str) -> bool {
    let mut default = default.trim();
    while let Some(inner) = default.strip_prefix('(').and_then(|d| d.strip_suffix(')')) {
        default = inner.trim();
    }
    let literal = default.strip_prefix(['x', 'X']).unwrap_or(default);
    let is_literal = literal
        .strip_prefix('\'')
        .and_then(|l| l.strip_suffix('\''))
        .is_some_and(|text| !text.replace("''", "").contains('\''));
    is_literal
        || default.parse::<f64>().is_ok()
        || ["true", "false", "null"]
            .iter()
            .any(|word| default.eq_ignore_ascii_case(word))
}

/// The SQL Server type of a column of `sql_type` (as the differ names it).
///
/// `is_key`: whether the column is in a key or index, which SQL Server
/// refuses on `NVARCHAR(MAX)`. An unsized `String` is `NVARCHAR(450)` there:
/// 900 bytes, the most a clustered key can hold.
pub(crate) fn mssql_column_type(sql_type: &str, is_key: bool) -> String {
    // A column's type may come with its collation.
    if let Some((sql_type, collation)) = sql_type.split_once(" COLLATE ") {
        let sql_type = mssql_column_type(sql_type, is_key);
        return format!("{sql_type} COLLATE {collation}");
    }
    match sql_type {
        "INTEGER" => "INT",
        "TEXT" if is_key => "NVARCHAR(450)",
        "TEXT" => "NVARCHAR(MAX)",
        "DOUBLE PRECISION" => "FLOAT",
        "TIMESTAMP WITH TIME ZONE" => "DATETIMEOFFSET",
        "BOOLEAN" => "BIT",
        "BYTEA" => "VARBINARY(MAX)",
        // SQL Server 2016+ reads JSON in text.
        "JSONB" | "JSON" => "NVARCHAR(MAX)",
        "UUID" => "UNIQUEIDENTIFIER",
        "DECIMAL" => "DECIMAL(18,2)",
        // SQL Server has no arrays: a list is stored as JSON text.
        t if t.ends_with("[]") => "NVARCHAR(MAX)",
        other => other,
    }
    .to_string()
}

/// The columns in a key or index: a foreign key's too, as SQL Server wants
/// them of the type and length of the key they reference.
fn mssql_key_columns<'a>(
    unique_constraints: impl Iterator<Item = &'a Vec<String>>,
    indexes: impl IntoIterator<Item = &'a IndexDiff>,
    primary_key: Option<&'a Vec<String>>,
    foreign_keys: &'a [ForeignKeyDiff],
) -> HashSet<&'a str> {
    unique_constraints
        .chain(indexes.into_iter().map(|i| &i.columns))
        .chain(primary_key)
        .chain(foreign_keys.iter().map(|fk| &fk.columns))
        .flatten()
        .map(String::as_str)
        .collect()
}

/// A warning for each existing `String` column that `diff` puts in a key,
/// index or foreign key on SQL Server, which refuses it if the column is
/// `NVARCHAR(MAX)`. The column is not changed: shortening it fails on a
/// longer value.
#[must_use]
pub fn mssql_key_column_warnings(diff: &SchemaDiff, target: &Schema) -> Vec<String> {
    let mut warnings = Vec::new();
    for alter in &diff.alter_models {
        let Some(model) = target
            .models
            .values()
            .find(|m| m.table_name() == alter.table_name)
        else {
            continue;
        };
        let keys = mssql_key_columns(
            std::iter::empty(),
            alter
                .add_indexes
                .iter()
                .chain(alter.change_indexes.iter().map(|c| &c.new)),
            alter
                .primary_key
                .as_ref()
                .and_then(|c| c.new.as_ref())
                .map(|k| &k.columns),
            &alter.add_foreign_keys,
        );
        let table = &alter.table_name;
        for field in model.fields.values().filter(|f| !f.is_relation()) {
            let column = crate::diff::field_column_name(field);
            let written = alter.add_fields.iter().any(|f| f.column_name == column)
                || alter
                    .alter_fields
                    .iter()
                    .any(|f| f.column_name == column && f.new_type.is_some());
            let text = matches!(
                crate::diff::column_type(field),
                crate::diff::ColumnType::Sql(sql) if sql == "TEXT"
            );
            if !text || written || !keys.contains(column) {
                continue;
            }
            let null = if field.is_optional() {
                "NULL"
            } else {
                "NOT NULL"
            };
            warnings.push(format!(
                "column \"{column}\" of \"{table}\" becomes part of a key, index or foreign key, \
                 which SQL Server refuses if it is NVARCHAR(MAX), the type prax gives a String \
                 column outside one. If it is, first run `ALTER TABLE [{table}] ALTER COLUMN \
                 [{column}] NVARCHAR(450) {null};` (it fails if a value is longer)"
            ));
        }
    }
    warnings
}

/// Rename every object of `renames` — `(scope, current name, wanted
/// name)`, names unique within a scope (a table's constraints) — each
/// undone by renaming it back, with `rename(scope, from, to)`. A rename
/// whose new name another rename of its scope still frees waits for it;
/// names that swap go through a temporary name.
fn rename_steps<'a>(
    renames: impl IntoIterator<Item = (&'a str, String, String)>,
    rename: impl Fn(&str, &str, &str) -> String,
) -> Vec<Paired> {
    let mut pending: Vec<(&str, String, String)> = renames.into_iter().collect();
    let mut stmts = Vec::new();
    while !pending.is_empty() {
        let free = pending.iter().position(|(scope, _, to)| {
            !pending
                .iter()
                .any(|(other, from, _)| other == scope && from == to)
        });
        match free {
            Some(i) => {
                let (scope, from, to) = pending.remove(i);
                stmts.push(Paired::reversible(
                    rename(scope, &from, &to),
                    rename(scope, &to, &from),
                ));
            }
            None => {
                // A cycle: move the first out of the way.
                let (scope, from, _) = &mut pending[0];
                let temporary = format!("{from}_prax_rename");
                stmts.push(Paired::reversible(
                    rename(scope, from, &temporary),
                    rename(scope, &temporary, from),
                ));
                *from = temporary;
            }
        }
    }
    stmts
}

/// The marker line of prax's record of a PostgreSQL view it created, in
/// the view's `COMMENT`. What follows the line is a JSON object: the
/// view's SQL as written (`sql`), which `migrate dev` compares the
/// schema's with, and PostgreSQL's definition of the view when it was
/// created (`viewdef`, [`pg_get_viewdef`]): a view whose definition no
/// longer matches it was changed by hand, and is recreated. Text before
/// the marker line is not prax's (someone's `COMMENT ON VIEW`), and is
/// kept when the view is recreated.
///
/// [`pg_get_viewdef`]: https://www.postgresql.org/docs/current/functions-info.html
pub const VIEW_RECORD_MARKER: &str = "prax:view:v2";

/// The marker of the record's first form: the SQL as written, alone.
const VIEW_RECORD_MARKER_V1: &str = "prax:view:v1";

/// A view's `COMMENT`, read ([`parse_view_comment`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewComment {
    /// The text that is not prax's record, if any.
    pub text: Option<String>,
    /// The view's SQL as written, as prax recorded it.
    pub sql: Option<String>,
    /// PostgreSQL's definition of the view when prax created it.
    pub viewdef: Option<String>,
}

/// The `COMMENT` of a view prax created: `text` (someone else's comment,
/// if any), then the record ([`VIEW_RECORD_MARKER`]) of `sql` and
/// `viewdef`. A migration builds it in the database, which knows the
/// definition; this is that text.
#[must_use]
pub fn view_comment(text: Option<&str>, sql: &str, viewdef: &str) -> String {
    format!(
        "{}{}",
        view_comment_prefix(text),
        serde_json::json!({ "sql": sql, "viewdef": viewdef })
    )
}

/// What a view comment holds before its JSON record: `text` and a line
/// break, if any, then the marker line.
fn view_comment_prefix(text: Option<&str>) -> String {
    match text.filter(|t| !t.is_empty()) {
        Some(text) => format!("{text}\n{VIEW_RECORD_MARKER}\n"),
        None => format!("{VIEW_RECORD_MARKER}\n"),
    }
}

/// Read a view's `COMMENT`: the text before prax's record and the record.
/// A comment without a record is all text; a record without the JSON it
/// should hold is ignored (the text before it is kept).
#[must_use]
pub fn parse_view_comment(comment: &str) -> ViewComment {
    if let Some(sql) = comment
        .strip_prefix(VIEW_RECORD_MARKER_V1)
        .and_then(|rest| rest.strip_prefix('\n'))
    {
        return ViewComment {
            text: None,
            sql: Some(sql.to_string()),
            viewdef: None,
        };
    }
    let line = format!("{VIEW_RECORD_MARKER}\n");
    let (text, record) = if let Some(record) = comment.strip_prefix(&line) {
        (None, Some(record))
    } else if let Some(at) = comment.rfind(&format!("\n{line}")) {
        (Some(&comment[..at]), Some(&comment[at + 1 + line.len()..]))
    } else {
        (Some(comment), None)
    };
    let record: Option<serde_json::Value> = record.and_then(|r| serde_json::from_str(r).ok());
    let field = |name: &str| {
        record
            .as_ref()
            .and_then(|r| r.get(name))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    ViewComment {
        text: text.filter(|t| !t.is_empty()).map(str::to_string),
        sql: field("sql"),
        viewdef: field("viewdef"),
    }
}

/// A token of SQL text, as [`sql_references`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SqlToken {
    /// An identifier or keyword: a bare one folded to lower case (as
    /// PostgreSQL does), a quoted one exact.
    Word { text: String, quoted: bool },
    /// Any other character that is not whitespace (`.`, `,`, `(`, ...).
    Punct(char),
    /// A string literal, dollar-quoted string or number: only from
    /// [`sql_tokens_with_literals`].
    Literal,
}

/// The identifiers and punctuation of `sql`: string literals (`'...'`,
/// `E'...'` with backslash escapes), dollar-quoted strings, numbers and
/// comments are skipped.
fn sql_tokens(sql: &str) -> Vec<SqlToken> {
    tokenize(sql, false)
}

/// The tokens of `sql` as [`sql_tokens`] reads them, with a
/// [`SqlToken::Literal`] for each string literal, dollar-quoted string and
/// number (an operand: the `*` after one multiplies).
fn sql_tokens_with_literals(sql: &str) -> Vec<SqlToken> {
    tokenize(sql, true)
}

/// [`sql_tokens`], with literals as [`SqlToken::Literal`] when `literals`.
fn tokenize(sql: &str, literals: bool) -> Vec<SqlToken> {
    let chars: Vec<char> = sql.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    // Skip a string literal whose opening quote is at `i`.
    let skip_string = |mut i: usize, backslash_escapes: bool| -> usize {
        i += 1;
        while i < chars.len() {
            if backslash_escapes && chars[i] == '\\' {
                i += 2;
                continue;
            }
            if chars[i] == '\'' {
                if chars.get(i + 1) == Some(&'\'') {
                    i += 2;
                    continue;
                }
                return i + 1;
            }
            i += 1;
        }
        i
    };
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '\'' {
            i = skip_string(i, false);
            if literals {
                tokens.push(SqlToken::Literal);
            }
        } else if (c == 'e' || c == 'E') && chars.get(i + 1) == Some(&'\'') {
            i = skip_string(i + 1, true);
            if literals {
                tokens.push(SqlToken::Literal);
            }
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            // Block comments nest, as PostgreSQL's do.
            let mut depth = 1;
            i += 2;
            while i < chars.len() && depth > 0 {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if c == '$' {
            // A dollar-quoted string (`$tag$ ... $tag$`), else a parameter.
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            if chars.get(j) == Some(&'$') {
                let tag: String = chars[i..=j].iter().collect();
                let rest: String = chars[j + 1..].iter().collect();
                match rest.find(&tag) {
                    Some(end) => {
                        i = j + 1 + rest[..end].chars().count() + tag.chars().count();
                    }
                    None => {
                        i = chars.len();
                    }
                }
                if literals {
                    tokens.push(SqlToken::Literal);
                }
            } else {
                i = j;
            }
        } else if c == '"' {
            let mut ident = String::new();
            i += 1;
            while i < chars.len() {
                if chars[i] == '"' {
                    if chars.get(i + 1) == Some(&'"') {
                        ident.push('"');
                        i += 2;
                        continue;
                    }
                    break;
                }
                ident.push(chars[i]);
                i += 1;
            }
            i += 1;
            tokens.push(SqlToken::Word {
                text: ident,
                quoted: true,
            });
        } else if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$')
            {
                i += 1;
            }
            tokens.push(SqlToken::Word {
                text: chars[start..i].iter().collect::<String>().to_lowercase(),
                quoted: false,
            });
        } else if c.is_ascii_digit() {
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '.') {
                i += 1;
            }
            if literals {
                tokens.push(SqlToken::Literal);
            }
        } else {
            tokens.push(SqlToken::Punct(c));
            i += 1;
        }
    }
    tokens
}

/// Whether `sql` names `word` as an identifier anywhere (a bare one
/// folded to lower case, a quoted one exact; string literals and comments
/// skipped): a column named by the SQL, as opposed to one a `*` expands
/// to.
pub(crate) fn sql_names(sql: &str, word: &str) -> bool {
    sql_tokens(sql)
        .iter()
        .any(|t| matches!(t, SqlToken::Word { text, .. } if text == word))
}

/// Whether `sql` has a select-list `*`, one whose columns may follow its
/// tables': a bare `*` (`SELECT *`, `SELECT DISTINCT [ON (...)] *`,
/// `SELECT ALL *`, `a, *`), `t.*`, `schema.t.*` or `(expr).*` in any select
/// list, at any depth (a parenthesised set-operation arm, a subquery, a
/// `WITH` query, a scalar subquery); or a `TABLE name` (`SELECT * FROM
/// name`). A `*` in a function's arguments (`count(*)`, `count(t.*)`), a
/// multiplication, a `t.*` outside a select list (`WHERE t.* IS NOT NULL`,
/// `ORDER BY t.*`, `GROUP BY t.*`), or one in a string literal, quoted
/// identifier, dollar-quoted string or comment is not.
///
/// A select list runs, at its parenthesis level, from its `SELECT` (and
/// `DISTINCT [ON (...)]` or `ALL`) to that level's `FROM`, `WHERE`,
/// `GROUP`, `HAVING`, `WINDOW`, `ORDER`, `LIMIT`, `OFFSET`, `FETCH`, `FOR`,
/// set operation, `INTO` or closing parenthesis (a clause keyword in a
/// call's parentheses, `FILTER (WHERE ...)`, `OVER (ORDER BY ...)`, is at
/// a deeper level; `WITHIN GROUP` is no `GROUP BY`; a word after `.` or
/// `AS` is an identifier, not a keyword); a `*` in it counts after the
/// list's start, a `,` or a `.`.
pub(crate) fn sql_has_star(sql: &str) -> bool {
    /// One parenthesis (or bracket) level.
    #[derive(Default)]
    struct Level {
        /// Whether its select list is being read.
        in_list: bool,
        /// The token after which a `*` starts its select list: its
        /// `SELECT`, `DISTINCT`, `ALL` or the `)` of `DISTINCT ON (...)`.
        head: Option<usize>,
        /// Whether this level is the parenthesis of the enclosing level's
        /// `DISTINCT ON (...)`.
        distinct_on: bool,
    }
    const LIST_ENDS: [&str; 15] = [
        "from",
        "where",
        "group",
        "having",
        "window",
        "order",
        "limit",
        "offset",
        "fetch",
        "for",
        "union",
        "intersect",
        "except",
        "into",
        "returning",
    ];
    let tokens = sql_tokens_with_literals(sql);
    let keyword = |i: usize, word: &str| matches!(tokens.get(i), Some(SqlToken::Word { text, quoted: false }) if text == word);
    let mut levels = vec![Level::default()];
    for (i, token) in tokens.iter().enumerate() {
        match token {
            SqlToken::Punct('(' | '[') => {
                let distinct_on = i >= 2 && {
                    let parent = levels.last().expect("a level is always open");
                    parent.in_list
                        && parent.head == Some(i - 2)
                        && keyword(i - 2, "distinct")
                        && keyword(i - 1, "on")
                };
                levels.push(Level {
                    distinct_on,
                    ..Level::default()
                });
            }
            SqlToken::Punct(')' | ']') => {
                if levels.len() > 1 {
                    let closed = levels.pop().expect("more than one level is open");
                    if closed.distinct_on {
                        levels.last_mut().expect("a level is always open").head = Some(i);
                    }
                }
            }
            SqlToken::Word {
                text,
                quoted: false,
            } => {
                // A word straight after `.` or `AS` is an identifier (an
                // attribute or a column label), never a clause keyword.
                if i > 0 && (matches!(tokens[i - 1], SqlToken::Punct('.')) || keyword(i - 1, "as"))
                {
                    continue;
                }
                let level = levels.last_mut().expect("a level is always open");
                match text.as_str() {
                    "select" => {
                        level.in_list = true;
                        level.head = Some(i);
                    }
                    "distinct" | "all"
                        if i > 0
                            && level.in_list
                            && level.head == Some(i - 1)
                            && keyword(i - 1, "select") =>
                    {
                        level.head = Some(i);
                    }
                    // `TABLE name` is `SELECT * FROM name`.
                    "table" if matches!(tokens.get(i + 1), Some(SqlToken::Word { .. })) => {
                        return true;
                    }
                    // `a IS [NOT] DISTINCT FROM b` is an expression.
                    "from"
                        if i >= 2
                            && keyword(i - 1, "distinct")
                            && (keyword(i - 2, "is") || keyword(i - 2, "not")) => {}
                    // Only `GROUP BY` and `ORDER BY` are clauses: not
                    // `WITHIN GROUP (...)`.
                    "group" | "order" if !keyword(i + 1, "by") => {}
                    word if LIST_ENDS.contains(&word) => {
                        level.in_list = false;
                    }
                    _ => {}
                }
            }
            SqlToken::Punct('*') if i > 0 => {
                let level = levels.last().expect("a level is always open");
                if level.in_list
                    && (level.head == Some(i - 1)
                        || matches!(tokens[i - 1], SqlToken::Punct(',' | '.')))
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Whether `sql` reads relation `name`: names it where a relation is read,
/// after `FROM`, `JOIN` or a comma of a `FROM` list (in a subquery too),
/// quoted (`"a_view"`, exact) or bare (`a_view`, folded to lower case, as
/// PostgreSQL does), qualified or not. A column, alias, qualifier, function
/// or string sharing the name is not a read; nor is anything in a comment.
/// A `FROM` counts only in a query (after its `SELECT`): one inside a
/// function call's parentheses (`EXTRACT(x FROM col)`, `TRIM(BOTH FROM
/// col)`, `SUBSTRING(s FROM 1)`) reads no relation, nor does `IS [NOT]
/// DISTINCT FROM`.
///
/// It reads SQL as written, so it orders the views a migration creates
/// (whose SQL is all there is); an existing view's dependencies are read
/// from the database instead.
pub(crate) fn sql_references(sql: &str, name: &str) -> bool {
    let tokens = sql_tokens(sql);
    let keyword = |i: usize, word: &str| matches!(tokens.get(i), Some(SqlToken::Word { text, quoted: false }) if text == word);
    // Whether the `FROM` list of each open parenthesis level is being read,
    // and whether the level is a query (its `SELECT` was read).
    let mut in_from = vec![false];
    let mut in_query = vec![false];
    let mut expect_relation = false;
    let mut i = 0;
    while i < tokens.len() {
        let depth = in_from.len() - 1;
        match &tokens[i] {
            SqlToken::Punct('(') => {
                in_from.push(false);
                in_query.push(false);
                expect_relation = false;
                i += 1;
            }
            SqlToken::Punct(')') => {
                if in_from.len() > 1 {
                    in_from.pop();
                    in_query.pop();
                }
                expect_relation = false;
                i += 1;
            }
            SqlToken::Punct(',') => {
                expect_relation = in_from[depth];
                i += 1;
            }
            SqlToken::Punct(_) => {
                expect_relation = false;
                i += 1;
            }
            SqlToken::Word { text, quoted } => {
                // `IS [NOT] DISTINCT FROM` compares; a `FROM` outside a
                // query is a function's argument syntax.
                let distinct_from = text == "from"
                    && i.checked_sub(1).is_some_and(|p| keyword(p, "distinct"))
                    && i.checked_sub(2)
                        .is_some_and(|p| keyword(p, "is") || keyword(p, "not"));
                if !quoted && text == "from" && (!in_query[depth] || distinct_from) {
                    expect_relation = false;
                    i += 1;
                    continue;
                }
                if !quoted && (text == "from" || text == "join") {
                    in_from[depth] = true;
                    expect_relation = true;
                    i += 1;
                    continue;
                }
                if !quoted
                    && matches!(
                        text.as_str(),
                        "where"
                            | "group"
                            | "having"
                            | "order"
                            | "limit"
                            | "offset"
                            | "union"
                            | "intersect"
                            | "except"
                            | "window"
                            | "fetch"
                            | "for"
                            | "returning"
                            | "select"
                    )
                {
                    in_from[depth] = false;
                    if text == "select" {
                        in_query[depth] = true;
                    }
                    expect_relation = false;
                    i += 1;
                    continue;
                }
                if !expect_relation {
                    i += 1;
                    continue;
                }
                if keyword(i, "only") || keyword(i, "lateral") {
                    i += 1;
                    continue;
                }
                // A qualified name `a.b.c`: the relation is its last part.
                let mut last = i;
                while matches!(tokens.get(last + 1), Some(SqlToken::Punct('.')))
                    && matches!(tokens.get(last + 2), Some(SqlToken::Word { .. }))
                {
                    last += 2;
                }
                expect_relation = false;
                i = last + 1;
                // A function (`FROM f(...)`) is no relation.
                if matches!(tokens.get(i), Some(SqlToken::Punct('('))) {
                    continue;
                }
                if let SqlToken::Word { text, .. } = &tokens[last]
                    && text == name
                {
                    return true;
                }
            }
            // Not produced by `sql_tokens`.
            SqlToken::Literal => {
                i += 1;
            }
        }
    }
    false
}

/// The indexes of `views` — `(name, SQL)` — in dependency order: a view
/// after every other one of `views` its SQL names, ties (and cycles) in
/// the given order.
pub(crate) fn view_dependency_order(views: &[(&str, &str)]) -> Vec<usize> {
    let depends: Vec<Vec<usize>> = views
        .iter()
        .enumerate()
        .map(|(i, (_, sql))| {
            views
                .iter()
                .enumerate()
                .filter(|(j, (name, _))| *j != i && sql_references(sql, name))
                .map(|(j, _)| j)
                .collect()
        })
        .collect();
    let mut placed = vec![false; views.len()];
    let mut order = Vec::with_capacity(views.len());
    while order.len() < views.len() {
        let ready = (0..views.len())
            .find(|&i| !placed[i] && depends[i].iter().all(|&d| placed[d]))
            // A cycle: the first left, in the given order.
            .or_else(|| (0..views.len()).find(|&i| !placed[i]));
        let Some(i) = ready else {
            break;
        };
        placed[i] = true;
        order.push(i);
    }
    order
}

/// `names` (views to drop) in an order where a view goes before every
/// other one of `names` the database records it reading (`dependencies`),
/// ties (and cycles) in the given order.
pub(crate) fn view_drop_order<'a>(
    names: &[&'a str],
    dependencies: &[ViewDependency],
) -> Vec<&'a str> {
    let reads = |reader: &str, read: &str| {
        dependencies
            .iter()
            .any(|d| d.view == reader && d.relation == read)
    };
    let mut placed = vec![false; names.len()];
    let mut order = Vec::with_capacity(names.len());
    while order.len() < names.len() {
        let ready = (0..names.len())
            .find(|&i| {
                !placed[i]
                    && (0..names.len()).all(|j| placed[j] || j == i || !reads(names[j], names[i]))
            })
            .or_else(|| (0..names.len()).find(|&i| !placed[i]));
        let Some(i) = ready else {
            break;
        };
        placed[i] = true;
        order.push(names[i]);
    }
    order
}

/// The PL/pgSQL running captured statement `r.statement` on view `relation`
/// (an expression): an error names the view and the statement.
fn execute_captured(relation: &str) -> String {
    format!(
        "BEGIN EXECUTE r.statement; EXCEPTION WHEN OTHERS THEN RAISE EXCEPTION \
         'cannot set again on view % what the database has on it: %', {relation}, SQLERRM \
         USING ERRCODE = SQLSTATE, DETAIL = r.statement; END;"
    )
}

/// View SQL `sql` and the `;` ending its statement, on a line of its own
/// when the last line may end in a comment.
fn terminated(sql: &str) -> String {
    let last = sql.lines().last().unwrap_or_default();
    let end = if last.contains("--") || last.contains('#') {
        "\n;"
    } else {
        ";"
    };
    format!("{sql}{end}")
}

/// The note a migration recreating views carries before it drops them.
const VIEW_STATE_NOTE: &str = "-- Recreated views keep their privileges (column ones too), owner, \
options, comments, column defaults, rules and triggers: each is captured before the views are \
dropped and set again once they are created, in the database the migration runs on.";

/// Whether changing a column from integer type `old` to `new` widens it
/// (`SMALLINT` < `INTEGER` < `BIGINT`): every value fits the new type, and
/// narrowing it back fails, rather than loses a value, for one that does
/// not fit.
fn integer_widening(old: &str, new: &str) -> bool {
    let rank = |sql_type: &str| match sql_type.trim().to_ascii_uppercase().as_str() {
        "SMALLINT" | "INT2" => Some(1),
        "INTEGER" | "INT" | "INT4" => Some(2),
        "BIGINT" | "INT8" => Some(3),
        _ => None,
    };
    matches!((rank(old), rank(new)), (Some(old), Some(new)) if new > old)
}

/// An enum label as a SQL string literal (`'it''s'`).
fn enum_label(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub struct PostgresSqlGenerator;

/// `name` as a quoted PostgreSQL identifier.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl SupportsGeneratedColumns for PostgresSqlGenerator {}

impl PostgresSqlGenerator {
    /// Generate SQL for a schema diff.
    ///
    /// `down` undoes every statement of `up` in exact reverse order, or is
    /// empty when any `up` statement has no safe inverse; those statements
    /// are listed in [`MigrationSql::irreversible`].
    pub fn generate(&self, diff: &SchemaDiff) -> MigrationSql {
        let mut up = Vec::new();
        let mut down = DownPlan::default();
        let mut warnings = Vec::new();

        // TimescaleDB pre-phase: policy removal and columnstore teardown run
        // before the generic pipeline.
        let ts_pre = timescale_sql::pre(&diff.timescale);
        let ts_post = timescale_sql::post(&diff.timescale);

        // Create extensions first (they provide types used by tables). The
        // down never drops one: `IF NOT EXISTS` may have found it installed,
        // and other objects (or other migrations) may use it. Leaving it
        // installed is harmless, so it does not make the migration
        // irreversible either.
        for ext in &diff.create_extensions {
            up.push(self.create_extension(ext));
        }

        // Create enums (they might be used in tables)
        for enum_diff in &diff.create_enums {
            up.push(self.create_enum(enum_diff));
            down.undo(self.drop_enum(&enum_diff.name));
        }

        // Sequences, which a table's defaults may use.
        for sequence in &diff.create_sequences {
            up.push(self.create_sequence(sequence));
            down.undo(format!(
                "DROP SEQUENCE IF EXISTS {};",
                quoted(&sequence.name)
            ));
        }
        for (from, to) in &diff.alter_sequences {
            up.push(self.alter_sequence(from, to));
            down.undo(self.alter_sequence(to, from));
        }

        // Alter enums: a renamed label is renamed back; PostgreSQL cannot
        // remove an added enum value.
        for alter in &diff.alter_enums {
            for (from, to) in &alter.rename_values {
                up.push(self.rename_enum_value(&alter.name, from, to));
                down.undo(self.rename_enum_value(&alter.name, to, from));
            }
            for stmt in self.alter_enum(alter) {
                down.irreversible(&stmt);
                up.push(stmt);
            }
        }

        // Warn about @virtual generated columns: Postgres has no native virtual
        // computed columns, so they are emitted as STORED instead.
        for model in &diff.create_models {
            for field in &model.fields {
                if let Some(generated_col) = &field.generated
                    && !generated_col.stored
                {
                    warnings.push(format!(
                        "Column '{}' on table '{}' is @virtual but Postgres does not support \
                         virtual generated columns; emitted as STORED instead.",
                        field.column_name, model.table_name
                    ));
                }
            }
        }
        for alter in &diff.alter_models {
            for field in &alter.recreate_fields {
                if field.old.generated.is_none() {
                    warnings.push(format!(
                        "Column '{}' of table '{}' becomes a generated one - its values will be \
                         lost",
                        field.old.column_name, alter.table_name
                    ));
                }
            }
            let recreated = alter.recreate_fields.iter().map(|f| &f.new);
            for field in alter.add_fields.iter().chain(recreated) {
                if let Some(generated_col) = &field.generated
                    && !generated_col.stored
                {
                    warnings.push(format!(
                        "Column '{}' on table '{}' is @virtual but Postgres does not support \
                         virtual generated columns; emitted as STORED instead.",
                        field.column_name, alter.table_name
                    ));
                }
            }
        }

        // Views dropped, and the old form of altered views, before any
        // table changes: a view over a column holds the column (and its
        // type) in place. Their definitions are gone. The views created
        // and recreated are in dependency order (a view after the ones its
        // SQL reads); the old forms are dropped in reverse, after the views
        // dropped, all in an order where a view goes before the views the
        // database records it reading, when known. Only the name is known:
        // each is dropped as what the database has, without `CASCADE`.
        let new_views: Vec<&ViewDiff> = diff.create_views.iter().chain(&diff.alter_views).collect();
        let named: Vec<(&str, &str)> = new_views
            .iter()
            .map(|v| (v.view_name.as_str(), v.sql_query.as_str()))
            .collect();
        let view_order = view_dependency_order(&named);
        let mut view_drops: Vec<&str> = diff.drop_views.iter().map(String::as_str).collect();
        view_drops.extend(
            view_order
                .iter()
                .rev()
                .filter(|&&i| i >= diff.create_views.len())
                .map(|&i| new_views[i].view_name.as_str()),
        );
        let view_drops = view_drop_order(&view_drops, &diff.view_dependencies);
        // A view recreated keeps what is set on it in the database: it is
        // captured before any view is dropped and set again once it is
        // created (in the database the migration runs on, so on each its
        // own). One whose previous form is known is recreated by the down
        // the same way.
        let recreated: Vec<&str> = view_drops
            .iter()
            .copied()
            .filter(|name| diff.alter_views.iter().any(|v| v.view_name == *name))
            .collect();
        if !recreated.is_empty() {
            up.push(VIEW_STATE_NOTE.to_string());
            up.push(self.capture_view_states(&recreated));
            // Last in the down, once every previous form is created.
            down.undo(self.finish_recreated_views());
        }
        for &name in &view_drops {
            let drop = self.drop_view_of_either_kind(name);
            match diff.alter_views.iter().find(|v| v.view_name == name) {
                Some(view) => {
                    match &view.previous {
                        Some(previous) => down.undo(self.recreate_view(previous)),
                        None => down.irreversible(&drop),
                    }
                    up.push(drop);
                }
                None => {
                    down.irreversible(&drop);
                    up.push(drop);
                }
            }
        }

        // Drop models: their rows are gone. Before the new tables are
        // created, so a name a dropped table's index or constraint frees
        // can be taken by a new one.
        for name in &diff.drop_models {
            let stmt = self.drop_table(name);
            down.irreversible(&stmt);
            up.push(stmt);
            warnings.push(format!(
                "Dropping table '{}' - all data will be lost and cannot be recovered",
                name
            ));
        }

        // Create models in FK-dependency order (referenced tables first),
        // without their foreign keys: those are added last, with the
        // altered tables' (a new table may reference a column or unique
        // this migration adds to an existing one).
        // Their inverses drop without CASCADE: `down` runs in exact reverse
        // order, so everything this migration made that depends on a table
        // is already gone when it drops, and anything else still depending
        // on it fails the rollback loudly instead of being dropped with it.
        let created = diff.ordered_create_models();
        for model in &created {
            up.push(self.create_table(model));
            down.undo(format!("DROP TABLE IF EXISTS \"{}\";", model.table_name));
        }

        // Alter models
        for alter in &diff.alter_models {
            // Warn about dropped columns
            for field_name in &alter.drop_fields {
                warnings.push(format!(
                    "Dropping column '{}' from table '{}' - data in this column will be lost",
                    field_name, alter.table_name
                ));
            }

            // Warn about column type changes
            for field in &alter.alter_fields {
                if let Some(_new_type) = &field.new_type
                    && field.old_type.is_some()
                {
                    warnings.push(format!(
                            "Changing column '{}' type in table '{}' - reverse migration may fail if data is incompatible",
                            field.name, alter.table_name
                        ));
                }
            }
        }
        // Across every altered table: drop indexes and foreign keys first,
        // change columns, then create indexes, and add every foreign key
        // (the new tables' too) last. An index that would not fit a
        // column's new type is gone before the type changes, a relation
        // dropped with the unique it referenced (in another table) is gone
        // before the unique, and a foreign key is added once the columns
        // and uniques it references exist.
        // Renames run after the drops (a name a dropped index frees can be
        // taken) and before the creates (a name a renamed index frees can
        // be taken by a new one).
        type Phase = fn(&PostgresSqlGenerator, &ModelAlterDiff) -> Vec<Paired>;
        let rest: [Phase; 4] = [
            Self::alter_table_columns,
            Self::alter_table_add_primary_key,
            Self::alter_table_add_checks,
            Self::alter_table_create_indexes,
        ];
        let mut steps = Vec::new();
        for alter in &diff.alter_models {
            steps.extend(self.alter_table_drop_foreign_keys(alter, diff));
        }
        for alter in &diff.alter_models {
            steps.extend(self.alter_table_drop_checks(alter));
        }
        for alter in &diff.alter_models {
            steps.extend(self.alter_table_drop_primary_key(alter));
        }
        steps.extend(self.rename_constraint_steps(&diff.alter_models));
        for alter in &diff.alter_models {
            steps.extend(self.alter_foreign_key_deferral_steps(alter));
        }
        for alter in &diff.alter_models {
            steps.extend(self.alter_table_drop_indexes(alter));
        }
        steps.extend(self.rename_index_steps(&diff.alter_models));
        for phase in rest {
            for alter in &diff.alter_models {
                steps.extend(phase(self, alter));
            }
        }

        // Drop indexes: recreated by the down from their definition.
        // Before the new tables' indexes, so a new one can take a name a
        // dropped one frees. A materialized view's with DROP INDEX alone
        // (it has no constraints; `ALTER TABLE` on one fails).
        for index in &diff.drop_indexes {
            steps.push(Paired::reversible(
                self.drop_index_of(index),
                self.create_index_of(index),
            ));
        }
        for index in &diff.drop_view_indexes {
            steps.push(Paired::reversible(
                self.drop_index(&index.name, &index.table_name),
                self.create_index(index),
            ));
        }

        // The new tables' indexes.
        for index in &diff.create_indexes {
            steps.push(Paired::reversible(
                self.create_index(index),
                self.drop_index(&index.name, &index.table_name),
            ));
        }

        // Foreign keys, last: the altered tables', then the new tables'.
        for alter in &diff.alter_models {
            steps.extend(self.alter_table_add_foreign_keys(alter));
        }
        for model in &created {
            steps.extend(self.add_foreign_key_steps(&model.table_name, &model.foreign_keys));
        }
        // Comments, once every table and column is as it will be.
        let of_created = created.iter().map(|m| (&m.table_name, &m.comments));
        let of_altered = diff
            .alter_models
            .iter()
            .map(|m| (&m.table_name, &m.comments));
        for (table, comments) in of_created.chain(of_altered) {
            steps.extend(comments.iter().map(|c| self.comment_step(table, c)));
        }
        for step in steps {
            down.record(&step);
            up.push(step.up);
        }

        // Enum values removed: the type is recreated without them, after
        // the tables changed (a default moved off a removed value, a
        // column dropped) and before the views are created. Its rows'
        // values are gone with the old type, so it has no down.
        for alter in diff
            .alter_enums
            .iter()
            .filter(|a| !a.remove_values.is_empty())
        {
            let removed: Vec<String> = alter.remove_values.iter().map(|v| enum_label(v)).collect();
            down.irreversible(&format!(
                "remove {} from enum \"{}\" (the type is recreated)",
                removed.join(", "),
                alter.name
            ));
            warnings.push(format!(
                "Removing {} from enum '{}': the type is recreated and every column using it \
                 rewritten; the migration fails, changing nothing, if a row still holds a \
                 removed value",
                removed.join(", "),
                alter.name
            ));
            up.push(self.remove_enum_values(alter));
        }

        // Create views (after tables they depend on), and the new form of
        // altered views (their old one was dropped before the tables
        // changed).
        // A materialized view's indexes follow it (dropped with it).
        for &i in &view_order {
            let view = new_views[i];
            if i < diff.create_views.len() {
                // One may read a view recreated without data: it is filled
                // as they are.
                if view.is_materialized && !recreated.is_empty() {
                    up.push(self.create_view(view, false, true));
                    up.push(self.fill_view(view));
                } else {
                    up.push(self.create_view(view, false, false));
                }
                for index in &view.indexes {
                    up.push(self.create_index(index));
                }
                down.undo(self.drop_view_restrict(&view.view_name, view.is_materialized));
            } else {
                up.push(self.recreate_view(view));
                down.undo(self.drop_view_restrict(&view.view_name, view.is_materialized));
            }
        }
        if !recreated.is_empty() {
            up.push(self.finish_recreated_views());
            // In the down, before it drops any.
            down.undo(self.capture_view_states(&recreated));
        }
        // A view whose definition is the schema's gets only its record
        // written again. The down records it too: the definition is the
        // same before and after, and a migration with nothing to undo
        // would otherwise have no down, which rollback refuses.
        for view in &diff.record_views {
            let kind = if view.is_materialized {
                "MATERIALIZED VIEW"
            } else {
                "VIEW"
            };
            let record = self.record_view(view, kind, false);
            down.undo(record.clone());
            up.push(record);
        }
        for view in &diff.alter_views {
            for index in &view.lost_indexes {
                warnings.push(if view.indexes.iter().any(|i| i.name == *index) {
                    format!(
                        "Recreating materialized view '{}' replaces its index '{index}', which a \
                         schema cannot declare, with the schema's of that name",
                        view.view_name
                    )
                } else {
                    format!(
                        "Recreating materialized view '{}' drops its index '{index}', which the \
                         schema does not declare",
                        view.view_name
                    )
                });
            }
        }

        // Procedure changes
        if let Some(proc_diff) = &diff.procedures {
            let generator = ProcedureSqlGenerator::new(ProcedureDbType::PostgreSQL);
            let proc_sql = generator.generate_migration(proc_diff);
            record_procedures(proc_diff, &proc_sql.up, &proc_sql.down, &mut down);
            if !proc_sql.up.is_empty() {
                up.push(proc_sql.up);
            }
        }

        // After every table and column default using one. Its place is lost.
        for name in &diff.drop_sequences {
            let stmt = format!("DROP SEQUENCE IF EXISTS {};", quoted(name));
            down.irreversible(&stmt);
            up.push(stmt);
        }

        // Drop enums: their values are gone. After every table, column,
        // column type, view and function using them is gone.
        for name in &diff.drop_enums {
            let stmt = self.drop_enum(name);
            down.irreversible(&stmt);
            up.push(stmt);
        }

        // Drop extensions, last: their schema and version are not known
        // here, and the tables, columns and enums using their types are
        // gone by now (`CASCADE` would drop what still uses one).
        for name in &diff.drop_extensions {
            let stmt = self.drop_extension(name);
            down.irreversible(&stmt);
            up.push(stmt);
        }

        // TimescaleDB: pre-phase statements lead `up`, post-phase statements
        // trail it; `down` mirrors that. A phase that marks a change
        // irreversible makes the whole migration irreversible.
        for marker in ts_pre.down.iter().chain(&ts_post.down) {
            if is_irreversible_marker(marker) {
                down.irreversible(marker);
            }
        }
        let (generic_down, irreversible) = down.finish("\n\n");
        let mut full_up = ts_pre.up;
        full_up.extend(up);
        full_up.extend(ts_post.up);
        let full_down = if irreversible.is_empty() {
            let mut full_down = ts_post.down;
            if !generic_down.is_empty() {
                full_down.push(generic_down);
            }
            full_down.extend(ts_pre.down);
            full_down.join("\n\n")
        } else {
            String::new()
        };
        // Each change note becomes one warning, in change order.
        warnings.extend(diff.timescale.changes.iter().filter_map(|c| c.note.clone()));
        warnings.extend(ts_pre.warnings);
        warnings.extend(ts_post.warnings);
        warnings.extend(diff.timescale.warnings.iter().cloned());

        MigrationSql {
            up: full_up.join("\n\n"),
            down: full_down,
            warnings,
            irreversible,
        }
    }

    /// Generate CREATE EXTENSION statement.
    fn create_extension(&self, ext: &ExtensionDiff) -> String {
        let mut sql = format!("CREATE EXTENSION IF NOT EXISTS \"{}\"", ext.name);
        if let Some(schema) = &ext.schema {
            sql.push_str(&format!(" SCHEMA \"{}\"", schema));
        }
        if let Some(version) = &ext.version {
            sql.push_str(&format!(" VERSION '{}'", version));
        }
        sql.push(';');
        sql
    }

    /// Generate DROP EXTENSION statement.
    fn drop_extension(&self, name: &str) -> String {
        format!("DROP EXTENSION IF EXISTS \"{}\" CASCADE;", name)
    }

    /// Generate CREATE TYPE for enum.
    fn create_enum(&self, enum_diff: &EnumDiff) -> String {
        let values: Vec<String> = enum_diff.values.iter().map(|v| enum_label(v)).collect();
        format!(
            "CREATE TYPE \"{}\" AS ENUM ({});",
            enum_diff.name,
            values.join(", ")
        )
    }

    /// Generate DROP TYPE.
    fn drop_enum(&self, name: &str) -> String {
        format!("DROP TYPE IF EXISTS \"{}\";", name)
    }

    /// Generate ALTER TYPE statements.
    fn alter_enum(&self, alter: &EnumAlterDiff) -> Vec<String> {
        let mut stmts = Vec::new();

        for value in &alter.add_values {
            stmts.push(format!(
                "ALTER TYPE \"{}\" ADD VALUE IF NOT EXISTS {};",
                alter.name,
                enum_label(value)
            ));
        }

        // Removed values are not an `ALTER TYPE`: PostgreSQL cannot drop
        // an enum label, so `generate` recreates the type
        // (`remove_enum_values`).

        stmts
    }

    /// Remove `alter.remove_values` from enum `alter.name` by recreating
    /// the type, as one `DO` block (one statement, so it commits or fails
    /// whole with its migration). A partition key of the type (or of an
    /// array of it) stops it first, naming the enum and the table:
    /// PostgreSQL cannot change a partition key's type. Otherwise:
    ///
    /// 1. every column of the type (or an array of it) is checked for rows
    ///    holding a removed value; one found raises an exception naming
    ///    the value, the table and the column, and nothing changes;
    /// 2. a new type with the remaining labels, in their order, is created
    ///    next to it;
    /// 3. what holds a value of the type and cannot follow a column's type
    ///    change (column defaults, index predicates and expressions, check
    ///    constraints) is saved and dropped; anything else that depends on
    ///    the type (a view, a function, a domain, an index backing a
    ///    constraint, a generated column) stops it with an exception naming
    ///    that object, before anything changed. A saved one naming a
    ///    removed value (`'GUEST'::"Role"`) could not be recreated, so it
    ///    stops it too, naming the object and the value. A partitioned table's index is saved without `ON ONLY`, so it is
    ///    recreated on every partition as well; an index on a TimescaleDB
    ///    chunk is left to its hypertable's (TimescaleDB recreates it with
    ///    it; one made on the chunk alone stops it), as is a chunk's
    ///    default (its hypertable's is changed for its chunks too);
    /// 4. each column is changed to the new type (`USING col::text::new`);
    /// 5. the old type is dropped and the new one renamed to its name;
    /// 6. the saved defaults, indexes and constraints are recreated, now
    ///    naming the new type; every recreated index, each partition's and
    ///    chunk's copy included, must be valid, or it fails naming it.
    fn remove_enum_values(&self, alter: &EnumAlterDiff) -> String {
        let type_literal = enum_label(&format!("\"{}\"", alter.name.replace('"', "\"\"")));
        let removed: Vec<String> = alter.remove_values.iter().map(|v| enum_label(v)).collect();
        // A name next to the type for its replacement, within 63 bytes.
        let mut base = alter.name.clone();
        while base.len() + "_prax_new".len() > 63 {
            base.pop();
        }
        let new_name = enum_label(&format!("{base}_prax_new"));
        let body = format!(
            r#"
DECLARE
    old_type oid := {type_literal}::regtype::oid;
    old_array oid;
    type_schema text;
    type_name text;
    new_type text := {new_name};
    removed text[] := ARRAY[{removed}]::text[];
    labels text;
    dep record;
    found_value text;
    saved text[] := '{{}}';
    saved_what text[] := '{{}}';
    dropping text[] := '{{}}';
    changing text[] := '{{}}';
    restored_indexes text[] := '{{}}';
    chunk_indexes text[] := '{{}}';
    on_chunk boolean;
    is_hypertable boolean;
    only_kw text;
    timescale boolean := to_regclass('_timescaledb_catalog.hypertable') IS NOT NULL;
    -- Whether table $1 is a TimescaleDB chunk (a child of a hypertable),
    -- and whether it is a hypertable.
    chunk_query text := 'SELECT EXISTS (SELECT 1 FROM pg_inherits i
        JOIN pg_class p ON p.oid = i.inhparent
        JOIN pg_namespace n ON n.oid = p.relnamespace
        JOIN _timescaledb_catalog.hypertable h ON h.schema_name = n.nspname AND h.table_name = p.relname
        WHERE i.inhrelid = $1)';
    hypertable_query text := 'SELECT EXISTS (SELECT 1 FROM pg_class c
        JOIN pg_namespace n ON n.oid = c.relnamespace
        JOIN _timescaledb_catalog.hypertable h ON h.schema_name = n.nspname AND h.table_name = c.relname
        WHERE c.oid = $1)';
    type_display text := old_type::regtype::text;
    stmt text;
    what text;
    needle text;
    rest text;
    pos int;
    i int;
BEGIN
    SELECT t.typarray, n.nspname, t.typname INTO old_array, type_schema, type_name
        FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace
        WHERE t.oid = old_type;
    SELECT string_agg(quote_literal(e.enumlabel::text), ', ' ORDER BY e.enumsortorder)
        INTO labels
        FROM pg_enum e
        WHERE e.enumtypid = old_type AND NOT (e.enumlabel::text = ANY (removed));
    IF labels IS NULL THEN
        RAISE EXCEPTION 'cannot remove every value of enum %', old_type::regtype;
    END IF;
    -- A partition key's type cannot change (a column of the key, or one an
    -- expression of the key uses): refuse up front, by name.
    SELECT p.partrelid::regclass::text INTO found_value
        FROM pg_partitioned_table p
        WHERE EXISTS (SELECT 1 FROM pg_attribute a
                WHERE a.attrelid = p.partrelid AND a.attnum > 0
                  AND a.attnum = ANY (p.partattrs::int2[])
                  AND a.atttypid IN (old_type, old_array))
           OR EXISTS (SELECT 1 FROM pg_depend d
                WHERE d.classid = 'pg_class'::regclass AND d.objid = p.partrelid
                  AND d.objsubid = 0 AND d.refclassid = 'pg_type'::regclass
                  AND d.refobjid IN (old_type, old_array))
        ORDER BY 1
        LIMIT 1;
    IF found_value IS NOT NULL THEN
        RAISE EXCEPTION 'enum % is the partition key of table %; values cannot be removed automatically: PostgreSQL cannot change the type of a partition key',
            type_display, found_value
            USING HINT = 'Nothing was changed. Keep the value in the schema, or recreate the table with another partition key and move its rows by hand.';
    END IF;
    FOR dep IN
        SELECT DISTINCT d.classid, d.objid, d.objsubid, d.refobjid
        FROM pg_depend d
        WHERE d.refclassid = 'pg_type'::regclass
          AND d.refobjid IN (old_type, old_array)
          AND d.deptype = 'n'
        ORDER BY d.classid, d.objid, d.objsubid
    LOOP
        IF dep.classid = 'pg_class'::regclass AND dep.objsubid > 0
            AND (SELECT c.relkind FROM pg_class c WHERE c.oid = dep.objid) IN ('r', 'p') THEN
            -- A table column: a partition's or child's follows its parent's.
            CONTINUE WHEN (SELECT a.attinhcount > 0 FROM pg_attribute a
                WHERE a.attrelid = dep.objid AND a.attnum = dep.objsubid);
            IF dep.refobjid = old_type THEN
                EXECUTE format('SELECT v FROM (SELECT %I::text AS v FROM %s) s WHERE v = ANY ($1) LIMIT 1',
                    (SELECT a.attname FROM pg_attribute a WHERE a.attrelid = dep.objid AND a.attnum = dep.objsubid),
                    dep.objid::regclass) INTO found_value USING removed;
                stmt := format('ALTER TABLE %s ALTER COLUMN %I TYPE %I.%I USING %I::text::%I.%I',
                    dep.objid::regclass,
                    (SELECT a.attname FROM pg_attribute a WHERE a.attrelid = dep.objid AND a.attnum = dep.objsubid),
                    type_schema, new_type,
                    (SELECT a.attname FROM pg_attribute a WHERE a.attrelid = dep.objid AND a.attnum = dep.objsubid),
                    type_schema, new_type);
            ELSE
                EXECUTE format('SELECT v FROM (SELECT unnest(%I)::text AS v FROM %s) s WHERE v = ANY ($1) LIMIT 1',
                    (SELECT a.attname FROM pg_attribute a WHERE a.attrelid = dep.objid AND a.attnum = dep.objsubid),
                    dep.objid::regclass) INTO found_value USING removed;
                stmt := format('ALTER TABLE %s ALTER COLUMN %I TYPE %I.%I[] USING %I::text[]::%I.%I[]',
                    dep.objid::regclass,
                    (SELECT a.attname FROM pg_attribute a WHERE a.attrelid = dep.objid AND a.attnum = dep.objsubid),
                    type_schema, new_type,
                    (SELECT a.attname FROM pg_attribute a WHERE a.attrelid = dep.objid AND a.attnum = dep.objsubid),
                    type_schema, new_type);
            END IF;
            IF found_value IS NOT NULL THEN
                RAISE EXCEPTION 'cannot remove value % from enum %: column % of table % still holds it',
                    quote_literal(found_value), old_type::regtype,
                    (SELECT quote_ident(a.attname) FROM pg_attribute a WHERE a.attrelid = dep.objid AND a.attnum = dep.objsubid),
                    dep.objid::regclass
                    USING HINT = 'Nothing was changed. Update or delete the rows holding it first, or keep the value in the schema.';
            END IF;
            changing := changing || stmt;
        ELSIF dep.classid = 'pg_class'::regclass AND dep.objsubid = 0
            AND (SELECT c.relkind FROM pg_class c WHERE c.oid = dep.objid) IN ('i', 'I') THEN
            -- An index whose predicate or expression holds a value of the type.
            CONTINUE WHEN (SELECT c.relispartition FROM pg_class c WHERE c.oid = dep.objid);
            -- An index on a TimescaleDB chunk (a child of a hypertable):
            -- TimescaleDB drops and recreates it with the hypertable's
            -- index. Checked below to be back, and valid.
            on_chunk := false;
            IF timescale THEN
                EXECUTE chunk_query INTO on_chunk
                    USING (SELECT x.indrelid FROM pg_index x WHERE x.indexrelid = dep.objid);
            END IF;
            IF on_chunk THEN
                -- TimescaleDB names a chunk's copy of hypertable index `i`
                -- `<chunk>_<i>`; an index made on the chunk alone is not
                -- recreated, so refuse it.
                IF NOT EXISTS (SELECT 1 FROM pg_index x
                        JOIN pg_class ci ON ci.oid = x.indexrelid
                        JOIN pg_class t ON t.oid = x.indrelid
                        JOIN pg_inherits i ON i.inhrelid = t.oid
                        JOIN pg_index px ON px.indrelid = i.inhparent
                        JOIN pg_class pi ON pi.oid = px.indexrelid
                        JOIN pg_depend d ON d.classid = 'pg_class'::regclass AND d.objid = pi.oid
                            AND d.refclassid = 'pg_type'::regclass
                            AND d.refobjid IN (old_type, old_array) AND d.deptype = 'n'
                        WHERE x.indexrelid = dep.objid
                          AND ci.relname = left(t.relname || '_' || pi.relname, 63)) THEN
                    RAISE EXCEPTION 'cannot remove values from enum %: the index % of TimescaleDB chunk % uses it, and is no copy of a hypertable index TimescaleDB would recreate; drop it first',
                        type_display, dep.objid::regclass,
                        (SELECT x.indrelid::regclass FROM pg_index x WHERE x.indexrelid = dep.objid)
                        USING HINT = 'Nothing was changed.';
                END IF;
                chunk_indexes := chunk_indexes
                    || (SELECT format('%I.%I', n.nspname, c.relname) FROM pg_class c
                        JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = dep.objid);
                CONTINUE;
            END IF;
            IF EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conindid = dep.objid) THEN
                RAISE EXCEPTION 'cannot remove values from enum %: the index % of a constraint uses it; drop or change it first',
                    old_type::regtype, dep.objid::regclass;
            END IF;
            stmt := pg_get_indexdef(dep.objid);
            IF (SELECT c.relkind FROM pg_class c WHERE c.oid = dep.objid) = 'I' THEN
                -- A partitioned table's index: its definition names the
                -- table `ON ONLY`, which would recreate it alone, invalid,
                -- with no index on any partition. Without `ONLY` it is
                -- created on every partition too, each attached to it.
                SELECT format('CREATE %sINDEX %s ON ', CASE WHEN x.indisunique THEN 'UNIQUE ' ELSE '' END,
                           quote_ident(c.relname))
                    INTO what
                    FROM pg_class c JOIN pg_index x ON x.indexrelid = c.oid
                    WHERE c.oid = dep.objid;
                IF left(stmt, length(what || 'ONLY ')) <> what || 'ONLY ' THEN
                    RAISE EXCEPTION 'cannot remove values from enum %: unexpected definition of partitioned index %: %',
                        type_display, dep.objid::regclass, stmt;
                END IF;
                stmt := what || substr(stmt, length(what || 'ONLY ') + 1);
            END IF;
            saved := saved || stmt;
            saved_what := saved_what || format('index %s', dep.objid::regclass);
            restored_indexes := restored_indexes
                || (SELECT format('%I.%I', n.nspname, c.relname) FROM pg_class c
                    JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = dep.objid);
            dropping := dropping || format('DROP INDEX %s', dep.objid::regclass);
        ELSIF dep.classid = 'pg_constraint'::regclass
            AND (SELECT c.contype = 'c' AND c.conrelid <> 0 FROM pg_constraint c WHERE c.oid = dep.objid) THEN
            -- A check constraint; an inherited one follows its parent's.
            CONTINUE WHEN (SELECT NOT c.conislocal FROM pg_constraint c WHERE c.oid = dep.objid);
            SELECT format('ALTER TABLE %s ADD CONSTRAINT %I %s', c.conrelid::regclass, c.conname,
                       pg_get_constraintdef(c.oid)),
                   format('ALTER TABLE %s DROP CONSTRAINT %I', c.conrelid::regclass, c.conname)
                INTO stmt, found_value
                FROM pg_constraint c WHERE c.oid = dep.objid;
            saved := saved || stmt;
            saved_what := saved_what || (SELECT format('check constraint %I of table %s', c.conname, c.conrelid::regclass)
                FROM pg_constraint c WHERE c.oid = dep.objid);
            dropping := dropping || found_value;
            found_value := NULL;
        ELSIF dep.classid = 'pg_attrdef'::regclass
            AND (SELECT a.attgenerated = '' FROM pg_attrdef ad JOIN pg_attribute a
                    ON a.attrelid = ad.adrelid AND a.attnum = ad.adnum WHERE ad.oid = dep.objid) THEN
            -- A column default: each table's own (`ONLY`; a partition's
            -- may differ from its parent's), but a hypertable's for its
            -- chunks too, whose own TimescaleDB does not let change.
            on_chunk := false;
            is_hypertable := false;
            IF timescale THEN
                EXECUTE chunk_query INTO on_chunk
                    USING (SELECT ad.adrelid FROM pg_attrdef ad WHERE ad.oid = dep.objid);
                EXECUTE hypertable_query INTO is_hypertable
                    USING (SELECT ad.adrelid FROM pg_attrdef ad WHERE ad.oid = dep.objid);
            END IF;
            CONTINUE WHEN on_chunk;
            only_kw := CASE WHEN is_hypertable THEN '' ELSE 'ONLY ' END;
            SELECT format('ALTER TABLE %s%s ALTER COLUMN %I SET DEFAULT %s', only_kw, ad.adrelid::regclass,
                       a.attname, pg_get_expr(ad.adbin, ad.adrelid)),
                   format('ALTER TABLE %s%s ALTER COLUMN %I DROP DEFAULT', only_kw, ad.adrelid::regclass, a.attname)
                INTO stmt, found_value
                FROM pg_attrdef ad JOIN pg_attribute a ON a.attrelid = ad.adrelid AND a.attnum = ad.adnum
                WHERE ad.oid = dep.objid;
            saved := saved || stmt;
            saved_what := saved_what || (SELECT format('the default of column %I of table %s', a.attname, ad.adrelid::regclass)
                FROM pg_attrdef ad JOIN pg_attribute a ON a.attrelid = ad.adrelid AND a.attnum = ad.adnum
                WHERE ad.oid = dep.objid);
            dropping := dropping || found_value;
            found_value := NULL;
        ELSE
            RAISE EXCEPTION 'cannot remove values from enum %: % uses it; drop or change it first',
                old_type::regtype, pg_describe_object(dep.classid, dep.objid, dep.objsubid);
        END IF;
    END LOOP;
    -- A saved default, index or check constraint naming a removed value
    -- (`'GUEST'::"Role"`) could not be recreated: refuse, naming it, before
    -- anything changed.
    FOR i IN 1 .. coalesce(array_length(saved, 1), 0) LOOP
        FOREACH found_value IN ARRAY removed LOOP
            needle := '''' || replace(found_value, '''', '''''') || '''::' || type_display;
            rest := saved[i];
            LOOP
                pos := strpos(rest, needle);
                EXIT WHEN pos = 0;
                IF substr(rest, pos + length(needle), 1) !~ '[A-Za-z0-9_$]' THEN
                    RAISE EXCEPTION 'cannot remove value % from enum %: % uses it',
                        quote_literal(found_value), type_display, saved_what[i]
                        USING HINT = 'Nothing was changed. Change or drop it first, or keep the value in the schema.';
                END IF;
                rest := substr(rest, pos + 1);
            END LOOP;
        END LOOP;
    END LOOP;
    EXECUTE format('CREATE TYPE %I.%I AS ENUM (%s)', type_schema, new_type, labels);
    FOREACH stmt IN ARRAY dropping LOOP
        EXECUTE stmt;
    END LOOP;
    FOREACH stmt IN ARRAY changing LOOP
        EXECUTE stmt;
    END LOOP;
    EXECUTE format('DROP TYPE %I.%I', type_schema, type_name);
    EXECUTE format('ALTER TYPE %I.%I RENAME TO %I', type_schema, new_type, type_name);
    FOR i IN 1 .. coalesce(array_length(saved, 1), 0) LOOP
        BEGIN
            EXECUTE saved[i];
        EXCEPTION WHEN invalid_text_representation THEN
            -- A removed value the check above could not see (inside an
            -- array literal, `'{{GUEST}}'::"Role"[]`).
            RAISE EXCEPTION 'cannot remove values from enum %: % uses a removed value (%)',
                type_display, saved_what[i], SQLERRM
                USING HINT = 'Nothing was changed. Change or drop it first, or keep the value in the schema.';
        END;
    END LOOP;
    -- Every recreated index, and each of its partitions' indexes, must be
    -- valid: an invalid one enforces nothing (a unique index lets
    -- duplicates in).
    FOREACH stmt IN ARRAY restored_indexes LOOP
        SELECT s.r::text INTO found_value
            FROM (SELECT stmt::regclass AS r
                  UNION ALL SELECT t.relid FROM pg_partition_tree(stmt::regclass) t) s
            JOIN pg_index x ON x.indexrelid = s.r
            WHERE NOT x.indisvalid
            LIMIT 1;
        IF found_value IS NOT NULL THEN
            RAISE EXCEPTION 'cannot remove values from enum %: the recreated index % is not valid',
                type_display, found_value
                USING HINT = 'Nothing was changed. Drop the index, or keep the value in the schema.';
        END IF;
    END LOOP;
    FOREACH stmt IN ARRAY chunk_indexes LOOP
        IF NOT coalesce((SELECT x.indisvalid FROM pg_index x WHERE x.indexrelid = to_regclass(stmt)), false) THEN
            RAISE EXCEPTION 'cannot remove values from enum %: the TimescaleDB chunk index % was not recreated, valid, with its hypertable''s index',
                type_display, stmt
                USING HINT = 'Nothing was changed. Drop the index (or recreate it on the hypertable), or keep the value in the schema.';
        END IF;
    END LOOP;
END
"#,
            removed = removed.join(", "),
        );
        let mut tag = "$prax$".to_string();
        let mut n = 0;
        while body.contains(&tag) {
            n += 1;
            tag = format!("$prax_{n}$");
        }
        let comment = crate::timescale::comment_safe(&format!(
            "Remove {} from enum \"{}\": recreate the type without {}.",
            removed.join(", "),
            alter.name,
            if removed.len() == 1 { "it" } else { "them" },
        ));
        format!("-- {comment}\nDO {tag}{body}{tag};")
    }

    /// `ALTER TYPE ... RENAME VALUE`: the label `from` of enum `name` is
    /// `to` (PostgreSQL 10+), its rows with it.
    fn rename_enum_value(&self, name: &str, from: &str, to: &str) -> String {
        format!(
            "ALTER TYPE \"{name}\" RENAME VALUE {} TO {};",
            enum_label(from),
            enum_label(to)
        )
    }

    /// Generate CREATE TABLE statement, without the foreign keys (added
    /// by `generate` once every table, column and unique exists).
    fn create_table(&self, model: &ModelDiff) -> String {
        let mut columns = Vec::new();

        // CREATE TABLE folds a unique that repeats the primary key's
        // columns (or an earlier unique's) into it, so the database would
        // not have it: such a unique is added after the table, by an ALTER
        // TABLE, which keeps it.
        let mut keys: Vec<(Vec<String>, bool)> = Vec::new();
        if !model.primary_key.is_empty() {
            keys.push((model.primary_key.clone(), false));
        }
        let mut repeated: Vec<String> = Vec::new();
        let add_unique = |name: Option<&str>, cols: &[String], nulls: bool| {
            let cols: Vec<String> = cols.iter().map(|c| format!("\"{c}\"")).collect();
            let nulls = if nulls { " NULLS NOT DISTINCT" } else { "" };
            let constraint = match name {
                Some(name) => format!("CONSTRAINT \"{name}\" "),
                None => String::new(),
            };
            format!(
                "ALTER TABLE \"{}\" ADD {constraint}UNIQUE{nulls} ({});",
                model.table_name,
                cols.join(", ")
            )
        };

        for field in &model.fields {
            let key = (vec![field.column_name.clone()], false);
            if field.is_unique && keys.contains(&key) {
                let mut plain = field.clone();
                plain.is_unique = false;
                columns.push(self.column_definition(&plain));
                repeated.push(add_unique(None, &key.0, false));
                continue;
            }
            if field.is_unique {
                keys.push(key);
            }
            columns.push(self.column_definition(field));
        }

        // Add primary key constraint
        if !model.primary_key.is_empty() {
            let pk_cols: Vec<String> = model
                .primary_key
                .iter()
                .map(|c| format!("\"{}\"", c))
                .collect();
            columns.push(match &model.primary_key_name {
                Some(name) => format!("CONSTRAINT \"{name}\" PRIMARY KEY ({})", pk_cols.join(", ")),
                None => format!("PRIMARY KEY ({})", pk_cols.join(", ")),
            });
        }

        // Add unique constraints
        for uc in &model.unique_constraints {
            let key = (uc.columns.clone(), uc.nulls_not_distinct);
            if keys.contains(&key) {
                repeated.push(add_unique(
                    uc.name.as_deref(),
                    &uc.columns,
                    uc.nulls_not_distinct,
                ));
                continue;
            }
            keys.push(key);
            let cols: Vec<String> = uc.columns.iter().map(|c| format!("\"{}\"", c)).collect();
            let nulls = if uc.nulls_not_distinct {
                " NULLS NOT DISTINCT"
            } else {
                ""
            };
            let constraint = if let Some(name) = &uc.name {
                format!(
                    "CONSTRAINT \"{}\" UNIQUE{nulls} ({})",
                    name,
                    cols.join(", ")
                )
            } else {
                format!("UNIQUE{nulls} ({})", cols.join(", "))
            };
            columns.push(constraint);
        }

        for check in &model.checks {
            columns.push(self.check_constraint(check));
        }

        // Foreign keys are added after every table, column and unique the
        // migration creates (see `generate`).

        let mut sql = format!(
            "CREATE TABLE \"{}\" (\n    {}\n);",
            model.table_name,
            columns.join(",\n    ")
        );
        for statement in repeated {
            sql.push('\n');
            sql.push_str(&statement);
        }
        sql
    }

    /// Set, change or remove a comment. One on something this migration makes
    /// goes with it.
    fn comment_step(&self, table: &str, comment: &crate::comments::CommentDiff) -> Paired {
        let on = match &comment.column {
            Some(column) => format!("COLUMN {}.{}", quoted(table), quoted(column)),
            None => format!("TABLE {}", quoted(table)),
        };
        let set = |text: &Option<String>| {
            let text = text.as_ref().map_or("NULL".to_string(), |text| {
                format!("'{}'", text.replace('\'', "''"))
            });
            format!("COMMENT ON {on} IS {text};")
        };
        let undo = if comment.with_column {
            String::new()
        } else {
            set(&comment.old)
        };
        Paired::reversible(set(&comment.new), undo)
    }

    /// `CONSTRAINT "name" CHECK (condition)`.
    fn check_constraint(&self, check: &CheckDiff) -> String {
        let condition = SqlBackend::Postgres
            .render_condition(&check.condition)
            .expect("PostgreSQL expresses every condition");
        format!("CONSTRAINT {} CHECK ({condition})", quoted(&check.name))
    }

    fn add_check(&self, table: &str, check: &CheckDiff) -> String {
        format!(
            "ALTER TABLE {} ADD {};",
            quoted(table),
            self.check_constraint(check)
        )
    }

    fn drop_check(&self, table: &str, check: &CheckDiff) -> String {
        format!(
            "ALTER TABLE {} DROP CONSTRAINT IF EXISTS {};",
            quoted(table),
            quoted(&check.name)
        )
    }

    /// Before the columns change: dropping one drops its constraints.
    fn alter_table_drop_checks(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let table = &alter.table_name;
        let undo =
            |check| Paired::reversible(self.drop_check(table, check), self.add_check(table, check));
        let rebuilt = alter.recreate_fields.iter().flat_map(|f| &f.checks);
        alter.drop_checks.iter().chain(rebuilt).map(undo).collect()
    }

    /// Once the columns are as the schema declares them.
    fn alter_table_add_checks(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let table = &alter.table_name;
        let undo =
            |check| Paired::reversible(self.add_check(table, check), self.drop_check(table, check));
        let rebuilt = alter.recreate_fields.iter().flat_map(|f| &f.checks);
        alter.add_checks.iter().chain(rebuilt).map(undo).collect()
    }

    fn foreign_key_constraint(&self, fk: &ForeignKeyDiff) -> String {
        let cols: Vec<String> = fk.columns.iter().map(|c| format!("\"{}\"", c)).collect();
        let ref_cols: Vec<String> = fk
            .referenced_columns
            .iter()
            .map(|c| format!("\"{}\"", c))
            .collect();

        let mut clause = format!(
            "CONSTRAINT \"{}\" FOREIGN KEY ({}) REFERENCES \"{}\" ({})",
            fk.constraint_name,
            cols.join(", "),
            fk.referenced_table,
            ref_cols.join(", ")
        );

        if let Some(action) = &fk.on_delete {
            clause.push_str(&format!(" ON DELETE {}", action));
        }
        if let Some(action) = &fk.on_update {
            clause.push_str(&format!(" ON UPDATE {}", action));
        }
        clause.push_str(fk.deferrability.as_sql());

        clause
    }

    /// Create a sequence: what it sets, without PostgreSQL's defaults.
    fn create_sequence(&self, sequence: &crate::diff::SequenceDiff) -> String {
        let options = &sequence.options;
        let mut sql = format!("CREATE SEQUENCE {}", quoted(&sequence.name));
        for (name, _) in options.properties() {
            let clause = match name {
                "type" => format!("AS {}", options.data_type.sql()),
                "start" => format!("START WITH {}", options.start),
                "increment" => format!("INCREMENT BY {}", options.increment),
                "min" => format!("MINVALUE {}", options.min),
                "max" => format!("MAXVALUE {}", options.max),
                "cache" => format!("CACHE {}", options.cache),
                _ => "CYCLE".to_string(),
            };
            sql.push_str(&format!(" {clause}"));
        }
        sql + ";"
    }

    /// Give a sequence everything it is to set. It goes on from its last
    /// value, or starts again when that cannot be one.
    fn alter_sequence(
        &self,
        old: &crate::diff::SequenceDiff,
        sequence: &crate::diff::SequenceDiff,
    ) -> String {
        let options = &sequence.options;
        format!(
            "ALTER SEQUENCE {} AS {} INCREMENT BY {} MINVALUE {} MAXVALUE {} START WITH {} \
             CACHE {} {}{};",
            quoted(&sequence.name),
            options.data_type.sql(),
            options.increment,
            options.min,
            options.max,
            options.start,
            options.cache,
            if options.cycle { "CYCLE" } else { "NO CYCLE" },
            if sequence.starts_again_after(old) {
                " RESTART"
            } else {
                ""
            }
        )
    }

    /// The column's SQL type: the quoted enum type for an enum (an array of
    /// it for an enum list), else the field's SQL type.
    fn column_sql_type(field: &FieldDiff) -> String {
        match &field.enum_name {
            Some(enum_name) if field.sql_type.ends_with("[]") => format!("\"{enum_name}\"[]"),
            Some(enum_name) => format!("\"{enum_name}\""),
            None => field.sql_type.clone(),
        }
    }

    /// Generate column definition.
    fn column_definition(&self, field: &FieldDiff) -> String {
        // Generated columns have their own DDL form; handle them first.
        if let Some(generated_col) = &field.generated {
            let col = format!("\"{}\"", field.column_name);
            let sql_type = Self::column_sql_type(field);
            // Emitted STORED when virtual, with a warning (see
            // `generate`): PostgreSQL has virtual ones only since 18.
            let mut sql = format!(
                "{col} {sql_type} GENERATED ALWAYS AS ({}) STORED",
                generated_col.expression
            );
            if !field.nullable {
                sql.push_str(" NOT NULL");
            }
            if field.is_unique {
                sql.push_str(" UNIQUE");
            }
            return sql;
        }

        let mut parts = vec![format!("\"{}\"", field.column_name)];

        let sql_type = Self::column_sql_type(field);

        if field.is_auto_increment {
            // Replace type with SERIAL variants
            if sql_type == "INTEGER" {
                parts.push("SERIAL".to_string());
            } else if sql_type == "BIGINT" {
                parts.push("BIGSERIAL".to_string());
            } else if sql_type == "SMALLINT" {
                parts.push("SMALLSERIAL".to_string());
            } else {
                parts.push(sql_type);
            }
        } else {
            parts.push(sql_type);
        }

        // A primary key column is NOT NULL whether or not the key is
        // declared with it (a column added for a new key is).
        if !field.nullable || field.is_primary_key {
            parts.push("NOT NULL".to_string());
        }

        if field.is_unique && !field.is_primary_key {
            parts.push("UNIQUE".to_string());
        }

        if let Some(default) = &field.default {
            parts.push(format!("DEFAULT {}", default));
        }

        parts.join(" ")
    }

    /// Generate DROP TABLE statement.
    fn drop_table(&self, name: &str) -> String {
        format!("DROP TABLE IF EXISTS \"{}\" CASCADE;", name)
    }

    /// Generate ALTER TABLE statements.
    #[cfg(test)]
    fn alter_table(&self, alter: &ModelAlterDiff) -> Vec<String> {
        self.alter_table_steps(alter)
            .into_iter()
            .map(|s| s.up)
            .collect()
    }

    /// The statements of `alter`, in the order [`Self::generate`] emits
    /// them across tables: foreign key and index drops, columns, index
    /// creates, foreign keys.
    #[cfg(test)]
    fn alter_table_steps(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let mut stmts = self.alter_table_drop_foreign_keys(alter, &SchemaDiff::default());
        stmts.extend(self.alter_table_drop_checks(alter));
        stmts.extend(self.alter_table_drop_primary_key(alter));
        stmts.extend(self.rename_constraint_steps(std::slice::from_ref(alter)));
        stmts.extend(self.alter_foreign_key_deferral_steps(alter));
        stmts.extend(self.alter_table_drop_indexes(alter));
        stmts.extend(self.rename_index_steps(std::slice::from_ref(alter)));
        stmts.extend(self.alter_table_columns(alter));
        stmts.extend(self.alter_table_add_primary_key(alter));
        stmts.extend(self.alter_table_add_checks(alter));
        stmts.extend(self.alter_table_create_indexes(alter));
        stmts.extend(self.alter_table_add_foreign_keys(alter));
        stmts
    }

    /// The first phase of `alter`: drop its foreign keys, each added back
    /// by the down (a foreign key holds no data) when its columns and the
    /// ones it references still exist after the migration, else
    /// irreversible: `diff` (the whole migration) says which tables and
    /// columns it drops.
    fn alter_table_drop_foreign_keys(
        &self,
        alter: &ModelAlterDiff,
        diff: &SchemaDiff,
    ) -> Vec<Paired> {
        let referenced_kept = |fk: &ForeignKeyDiff| {
            !diff.drop_models.contains(&fk.referenced_table)
                && !diff
                    .alter_models
                    .iter()
                    .filter(|a| a.table_name == fk.referenced_table)
                    .any(|a| {
                        fk.referenced_columns
                            .iter()
                            .any(|c| a.drop_fields.contains(c))
                    })
        };
        alter
            .drop_foreign_keys
            .iter()
            .map(|fk| {
                let drop = format!(
                    "ALTER TABLE \"{}\" DROP CONSTRAINT IF EXISTS \"{}\";",
                    alter.table_name, fk.constraint_name
                );
                if foreign_key_columns_kept(fk, alter) && referenced_kept(fk) {
                    Paired::reversible(
                        drop,
                        format!(
                            "ALTER TABLE \"{}\" ADD {};",
                            alter.table_name,
                            self.foreign_key_constraint(fk)
                        ),
                    )
                } else {
                    Paired::irreversible(drop)
                }
            })
            .collect()
    }

    /// Drop the primary key `alter` replaces (not one it only renames),
    /// added back by the down when its columns still exist after the
    /// migration, else irreversible. The foreign keys referencing it are
    /// dropped before (see [`crate::diff::PrimaryKeyChange`]).
    fn alter_table_drop_primary_key(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let Some(change) = alter.primary_key.as_ref().filter(|c| !c.is_rename()) else {
            return Vec::new();
        };
        let Some(old) = &change.old else {
            return Vec::new();
        };
        let drop = format!(
            "ALTER TABLE \"{}\" DROP CONSTRAINT IF EXISTS \"{}\";",
            alter.table_name, old.name
        );
        if old.columns.iter().any(|c| alter.drop_fields.contains(c)) {
            vec![Paired::irreversible(drop)]
        } else {
            vec![Paired::reversible(
                drop,
                self.add_primary_key(&alter.table_name, old),
            )]
        }
    }

    /// Add the primary key `alter` declares in place of the database's,
    /// once its columns exist, undone by dropping it.
    fn alter_table_add_primary_key(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let Some(change) = alter.primary_key.as_ref().filter(|c| !c.is_rename()) else {
            return Vec::new();
        };
        let Some(new) = &change.new else {
            return Vec::new();
        };
        vec![Paired::reversible(
            self.add_primary_key(&alter.table_name, new),
            format!(
                "ALTER TABLE \"{}\" DROP CONSTRAINT IF EXISTS \"{}\";",
                alter.table_name, new.name
            ),
        )]
    }

    /// `ALTER TABLE ... ADD CONSTRAINT ... PRIMARY KEY (...)`.
    fn add_primary_key(&self, table: &str, key: &crate::diff::PrimaryKeyDiff) -> String {
        let columns: Vec<String> = key.columns.iter().map(|c| format!("\"{c}\"")).collect();
        format!(
            "ALTER TABLE \"{table}\" ADD CONSTRAINT \"{}\" PRIMARY KEY ({});",
            key.name,
            columns.join(", ")
        )
    }

    /// Change when the foreign keys of `alter` whose only change is their
    /// deferrability are checked (`ALTER CONSTRAINT`, which revalidates no
    /// rows), each changed back by the down.
    fn alter_foreign_key_deferral_steps(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let clause = |d: crate::diff::Deferrability| match d.as_sql().trim_start() {
            "" => "NOT DEFERRABLE",
            clause => clause,
        };
        alter
            .alter_foreign_keys
            .iter()
            .map(|change| {
                let stmt = |d| {
                    format!(
                        "ALTER TABLE \"{}\" ALTER CONSTRAINT \"{}\" {};",
                        alter.table_name,
                        change.new.constraint_name,
                        clause(d)
                    )
                };
                Paired::reversible(
                    stmt(change.new.deferrability),
                    stmt(change.old.deferrability),
                )
            })
            .collect()
    }

    /// Rename the foreign keys and primary keys of `alters` the schema
    /// names differently (`ALTER TABLE ... RENAME CONSTRAINT`, which
    /// renames a primary key's index too), each renamed back by the down.
    fn rename_constraint_steps(&self, alters: &[ModelAlterDiff]) -> Vec<Paired> {
        let renames = alters.iter().flat_map(|a| {
            let keys = a
                .primary_key
                .iter()
                .filter(|c| c.is_rename())
                .filter_map(|c| Some((c.old.as_ref()?.name.clone(), c.new.as_ref()?.name.clone())));
            a.rename_foreign_keys
                .iter()
                .map(|r| (r.old.constraint_name.clone(), r.new.constraint_name.clone()))
                .chain(
                    a.rename_checks
                        .iter()
                        .map(|r| (r.old.name.clone(), r.new.name.clone())),
                )
                .chain(keys)
                .map(|(from, to)| (a.table_name.as_str(), from, to))
        });
        rename_steps(renames, |table, from, to| {
            format!("ALTER TABLE \"{table}\" RENAME CONSTRAINT \"{from}\" TO \"{to}\";")
        })
    }

    /// The second phase of `alter`: drop the indexes it drops (a UNIQUE
    /// constraint's as a constraint) and the database's form of those it
    /// changes, undone by creating them again from the database's
    /// definition (an index holds no data of its own).
    fn alter_table_drop_indexes(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let mut stmts = Vec::new();
        let rebuilt = alter.recreate_fields.iter().flat_map(|f| &f.indexes);
        for index in alter.drop_indexes.iter().chain(rebuilt) {
            stmts.push(Paired::reversible(
                self.drop_index_of(index),
                self.create_index_of(index),
            ));
        }
        for change in &alter.change_indexes {
            stmts.push(Paired::reversible(
                self.drop_index_of(&change.old),
                self.create_index_of(&change.old),
            ));
        }
        stmts
    }

    /// Rename every index of `alters` the schema names differently, each
    /// undone by renaming it back: `ALTER INDEX ... RENAME TO`, or for a
    /// UNIQUE constraint's `ALTER TABLE ... RENAME CONSTRAINT` (which
    /// renames its index too). A rename whose new name another rename
    /// still frees waits for it; names that swap go through a temporary
    /// name.
    fn rename_index_steps(&self, alters: &[ModelAlterDiff]) -> Vec<Paired> {
        let rename = |index: &IndexDiff, from: &str, to: &str| {
            if index.constraint {
                format!(
                    "ALTER TABLE \"{}\" RENAME CONSTRAINT \"{from}\" TO \"{to}\";",
                    index.table_name
                )
            } else {
                format!("ALTER INDEX \"{from}\" RENAME TO \"{to}\";")
            }
        };
        // (index, current name, wanted name)
        let mut pending: Vec<(&IndexDiff, String, String)> = alters
            .iter()
            .flat_map(|a| &a.rename_indexes)
            .map(|r| (&r.old, r.old.name.clone(), r.new.name.clone()))
            .collect();
        let mut stmts = Vec::new();
        while !pending.is_empty() {
            let free = pending
                .iter()
                .position(|(_, _, to)| !pending.iter().any(|(_, from, _)| from == to));
            match free {
                Some(i) => {
                    let (index, from, to) = pending.remove(i);
                    stmts.push(Paired::reversible(
                        rename(index, &from, &to),
                        rename(index, &to, &from),
                    ));
                }
                None => {
                    // A cycle: move the first out of the way.
                    let (index, from, _) = &mut pending[0];
                    let temporary = format!("{from}_prax_rename");
                    stmts.push(Paired::reversible(
                        rename(index, from, &temporary),
                        rename(index, &temporary, from),
                    ));
                    *from = temporary;
                }
            }
        }
        stmts
    }

    /// The third phase of `alter`: add, drop and alter its columns.
    fn alter_table_columns(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let table = &alter.table_name;
        let mut stmts = Vec::new();

        let drop_column = |field: &crate::diff::FieldDiff| {
            format!(
                "ALTER TABLE {} DROP COLUMN IF EXISTS {};",
                quoted(table),
                quoted(&field.column_name)
            )
        };
        let add_column = |field: &crate::diff::FieldDiff| {
            format!(
                "ALTER TABLE {} ADD COLUMN {};",
                quoted(table),
                self.column_definition(field)
            )
        };
        // A generated column keeps its values as an ordinary one. What
        // generated it cannot be set again in place.
        for column in &alter.drop_expressions {
            stmts.push(Paired::irreversible(format!(
                "ALTER TABLE {} ALTER COLUMN {} DROP EXPRESSION;",
                quoted(table),
                quoted(column)
            )));
        }
        // One recreated goes first, as a column it reads may change, and
        // comes back last, with what was on it. An ordinary one's values are
        // gone.
        let on_columns: Vec<(String, String)> = (alter.recreate_fields.iter().enumerate())
            .map(|(i, field)| Self::keep_what_is_on_column(table, &field.new.column_name, i))
            .collect();
        for (take, put_back) in &on_columns {
            stmts.push(Paired::reversible(take.clone(), put_back.clone()));
        }
        for field in &alter.recreate_fields {
            let drop = drop_column(&field.old);
            stmts.push(match &field.old.generated {
                Some(_) => Paired::reversible(drop, add_column(&field.old)),
                None => Paired::irreversible(drop),
            });
        }

        // Add columns: undone by dropping them (which drops their inline
        // UNIQUE constraint and default with them). A generated one waits for
        // the columns it reads.
        let (generated, plain): (Vec<_>, Vec<_>) =
            alter.add_fields.iter().partition(|f| f.generated.is_some());
        let add = |field: &crate::diff::FieldDiff| {
            Paired::reversible(
                format!(
                    "ALTER TABLE \"{}\" ADD COLUMN {};",
                    table,
                    self.column_definition(field)
                ),
                format!(
                    "ALTER TABLE \"{}\" DROP COLUMN IF EXISTS \"{}\";",
                    table, field.column_name
                ),
            )
        };
        stmts.extend(plain.into_iter().map(add));

        // Drop columns: their data is gone.
        for name in &alter.drop_fields {
            stmts.push(Paired::irreversible(format!(
                "ALTER TABLE \"{}\" DROP COLUMN IF EXISTS \"{}\";",
                table, name
            )));
        }

        for field in &alter.alter_fields {
            stmts.extend(self.alter_column_steps(table, field));
        }
        stmts.extend(generated.into_iter().map(add));
        for field in &alter.recreate_fields {
            stmts.push(Paired::reversible(
                add_column(&field.new),
                drop_column(&field.new),
            ));
        }
        for (take, put_back) in on_columns {
            stmts.push(Paired::reversible(put_back, take));
        }
        stmts
    }

    /// Take what is lost with column `column` of `table` (its comment,
    /// privileges and extended statistics) and drop the policies and
    /// triggers that read it, which PostgreSQL does not do; and put it all back once the column is there again. The
    /// statements wait in setting `prax.column_{slot}` of the session.
    fn keep_what_is_on_column(table: &str, column: &str, slot: usize) -> (String, String) {
        let literal = |text: &str| format!("'{}'", text.replace('\'', "''"));
        let (rel, column) = (literal(&quoted(table)), literal(column));
        let on_column = |catalog: &str, id: &str| {
            format!(
                "EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = '{catalog}'::regclass \
                 AND d.objid = {id} AND d.refclassid = 'pg_class'::regclass \
                 AND d.refobjid = rel AND d.refobjsubid = col)"
            )
        };
        let policies = format!("FROM pg_policy p WHERE {}", on_column("pg_policy", "p.oid"));
        let triggers = format!(
            "FROM pg_trigger t WHERE NOT t.tgisinternal AND t.tgparentid = 0 AND {}",
            on_column("pg_trigger", "t.oid")
        );
        let statistics = format!(
            "FROM pg_statistic_ext e WHERE {}",
            on_column("pg_statistic_ext", "e.oid")
        );
        let statistics_name = "format('%s.%I', e.stxnamespace::regnamespace, e.stxname)";
        let take = format!(
            "DO $prax_column$ DECLARE rel regclass := {rel}::regclass; col int; item record; \
             BEGIN SELECT a.attnum INTO col FROM pg_attribute a \
             WHERE a.attrelid = rel AND a.attname = {column}; \
             PERFORM set_config('prax.column_{slot}', coalesce((SELECT string_agg(s, E'\\n') FROM (\
             SELECT format('COMMENT ON COLUMN %s.%I IS %L;', rel, {column}, \
             col_description(rel, col)) WHERE col_description(rel, col) IS NOT NULL \
             UNION ALL SELECT format('GRANT %s (%I) ON %s TO %s%s;', g.privilege_type, a.attname, \
             rel, CASE WHEN g.grantee = 0 THEN 'PUBLIC' ELSE g.grantee::regrole::text END, \
             CASE WHEN g.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END) \
             FROM pg_attribute a, aclexplode(a.attacl) g WHERE a.attrelid = rel AND a.attnum = col \
             UNION ALL SELECT format('CREATE POLICY %I ON %s AS %s FOR %s TO %s%s%s;', p.polname, \
             p.polrelid::regclass, \
             CASE WHEN p.polpermissive THEN 'PERMISSIVE' ELSE 'RESTRICTIVE' END, \
             CASE p.polcmd WHEN 'r' THEN 'SELECT' WHEN 'a' THEN 'INSERT' WHEN 'w' THEN 'UPDATE' \
             WHEN 'd' THEN 'DELETE' ELSE 'ALL' END, \
             (SELECT string_agg(CASE WHEN r = 0 THEN 'PUBLIC' ELSE r::regrole::text END, ', ') \
             FROM unnest(p.polroles) r), \
             ' USING (' || pg_get_expr(p.polqual, p.polrelid) || ')', \
             ' WITH CHECK (' || pg_get_expr(p.polwithcheck, p.polrelid) || ')') \
             || CASE WHEN obj_description(p.oid, 'pg_policy') IS NULL THEN '' ELSE \
             format(E'\\nCOMMENT ON POLICY %I ON %s IS %L;', p.polname, p.polrelid::regclass, \
             obj_description(p.oid, 'pg_policy')) END {policies} \
             UNION ALL SELECT pg_get_statisticsobjdef(e.oid) || ';' \
             || CASE WHEN coalesce((to_jsonb(e) ->> 'stxstattarget')::int, -1) < 0 THEN '' ELSE \
             format(E'\\nALTER STATISTICS %s SET STATISTICS %s;', {statistics_name}, \
             to_jsonb(e) ->> 'stxstattarget') END \
             || CASE WHEN obj_description(e.oid, 'pg_statistic_ext') IS NULL THEN '' ELSE \
             format(E'\\nCOMMENT ON STATISTICS %s IS %L;', {statistics_name}, \
             obj_description(e.oid, 'pg_statistic_ext')) END \
             || CASE WHEN pg_get_userbyid(e.stxowner) = current_user THEN '' ELSE \
             format(E'\\nALTER STATISTICS %s OWNER TO %I;', {statistics_name}, \
             pg_get_userbyid(e.stxowner)) END {statistics} \
             UNION ALL SELECT pg_get_triggerdef(t.oid) || ';' \
             || CASE WHEN obj_description(t.oid, 'pg_trigger') IS NULL THEN '' ELSE \
             format(E'\\nCOMMENT ON TRIGGER %I ON %s IS %L;', t.tgname, t.tgrelid::regclass, \
             obj_description(t.oid, 'pg_trigger')) END || CASE t.tgenabled WHEN 'O' THEN '' \
             ELSE format(E'\\nALTER TABLE %s %s TRIGGER %I;', t.tgrelid::regclass, \
             CASE t.tgenabled WHEN 'D' THEN 'DISABLE' WHEN 'R' THEN 'ENABLE REPLICA' \
             ELSE 'ENABLE ALWAYS' END, t.tgname) END {triggers}\
             ) kept(s)), ''), false); \
             FOR item IN SELECT format('POLICY %I ON %s', p.polname, p.polrelid::regclass) AS name \
             {policies} UNION ALL SELECT format('TRIGGER %I ON %s', t.tgname, t.tgrelid::regclass) \
             {triggers} UNION ALL SELECT format('STATISTICS %s', {statistics_name}) {statistics} \
             LOOP EXECUTE 'DROP ' || item.name; END LOOP; \
             END $prax_column$;"
        );
        let put_back = format!(
            "DO $prax_column$ DECLARE kept text := current_setting('prax.column_{slot}', true); \
             BEGIN IF kept <> '' THEN EXECUTE kept; END IF; \
             PERFORM set_config('prax.column_{slot}', '', false); END $prax_column$;"
        );
        (take, put_back)
    }

    /// The fourth phase of `alter`: create the indexes it adds and the
    /// schema's form of those it changes (a UNIQUE constraint's as a
    /// constraint), each undone by dropping it.
    fn alter_table_create_indexes(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let mut stmts = Vec::new();
        let rebuilt = alter.recreate_fields.iter().flat_map(|f| &f.indexes);
        for index in alter.add_indexes.iter().chain(rebuilt) {
            stmts.push(Paired::reversible(
                self.create_index_of(index),
                self.drop_index_of(index),
            ));
        }
        for change in &alter.change_indexes {
            stmts.push(Paired::reversible(
                self.create_index_of(&change.new),
                self.drop_index_of(&change.new),
            ));
        }
        stmts
    }

    /// The last phase of `alter`: add its foreign keys, each undone by
    /// dropping it.
    fn alter_table_add_foreign_keys(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        self.add_foreign_key_steps(&alter.table_name, &alter.add_foreign_keys)
    }

    /// Add `foreign_keys` to `table`, each undone by dropping it.
    fn add_foreign_key_steps(&self, table: &str, foreign_keys: &[ForeignKeyDiff]) -> Vec<Paired> {
        let mut stmts = Vec::new();
        for fk in foreign_keys {
            stmts.push(Paired::reversible(
                format!(
                    "ALTER TABLE \"{}\" ADD {};",
                    table,
                    self.foreign_key_constraint(fk)
                ),
                format!(
                    "ALTER TABLE \"{}\" DROP CONSTRAINT IF EXISTS \"{}\";",
                    table, fk.constraint_name
                ),
            ));
        }
        stmts
    }

    /// Generate ALTER COLUMN statements.
    #[cfg(test)]
    fn alter_column(&self, table: &str, field: &FieldAlterDiff) -> Vec<String> {
        self.alter_column_steps(table, field)
            .into_iter()
            .map(|s| s.up)
            .collect()
    }

    /// Generate ALTER COLUMN statements, each with its inverse.
    ///
    /// A type change has no safe inverse (the cast back may lose or reject
    /// data). A nullability change is undone by the opposite one (restoring
    /// NOT NULL fails if NULLs were written since); a default change by
    /// restoring the old default, or dropping it when there was none; a
    /// removed default by setting the old one again.
    ///
    /// A type change on a column that has a default drops the default
    /// first and sets the new one after: PostgreSQL cannot cast a default
    /// to the new type (`text DEFAULT 'x'` to an enum).
    fn alter_column_steps(&self, table: &str, field: &FieldAlterDiff) -> Vec<Paired> {
        let column = &field.column_name;
        let alter =
            |action: &str| format!("ALTER TABLE \"{table}\" ALTER COLUMN \"{column}\" {action};");
        let mut stmts = Vec::new();

        let Some(new_type) = &field.new_type else {
            return nullability_and_default_steps(table, field);
        };
        if let Some(old) = &field.old_default {
            stmts.push(Paired::reversible(
                alter("DROP DEFAULT"),
                alter(&format!("SET DEFAULT {old}")),
            ));
        }
        let up = alter(&format!("TYPE {new_type} USING \"{column}\"::{new_type}"));
        // A widening of an integer is undone by narrowing it back, which
        // fails (out of range) rather than lose a value; any other cast
        // back may lose or reject data.
        stmts.push(match field.old_type.as_deref() {
            Some(old) if integer_widening(old, new_type) => {
                Paired::reversible(up, alter(&format!("TYPE {old} USING \"{column}\"::{old}")))
            }
            _ => Paired::irreversible(up),
        });
        // The default was dropped above when there was one, so only a new
        // one remains to set.
        let rest = FieldAlterDiff {
            old_default: None,
            ..field.clone()
        };
        stmts.extend(nullability_and_default_steps(table, &rest));
        stmts
    }

    /// Generate CREATE INDEX statement: `CREATE [UNIQUE] INDEX "name" ON
    /// "table" [USING method]("col" [opclass] [DESC] [NULLS FIRST | LAST],
    /// ...) [NULLS NOT DISTINCT]
    /// [WITH (storage parameters)] [WHERE predicate];`.
    fn create_index(&self, index: &IndexDiff) -> String {
        let unique = if index.unique { "UNIQUE " } else { "" };
        let using = match &index.index_type {
            Some(method) => format!(" USING {}", method.as_sql()),
            None => String::new(),
        };
        let opclasses = index.column_opclasses();
        let cols: Vec<String> = index
            .columns
            .iter()
            .zip(opclasses)
            .zip(index.column_orders())
            .enumerate()
            .map(|(i, ((c, opclass), order))| {
                let mut key = match index.expression(i) {
                    Some(_) => format!("({c})"),
                    None => format!("\"{c}\""),
                };
                if let Some(opclass) = opclass {
                    key.push(' ');
                    key.push_str(&opclass);
                }
                if order.sort == SortOrder::Desc {
                    key.push_str(" DESC");
                }
                // Only one that is not the sort order's default.
                match order.nulls {
                    Some(NullsOrder::First) => key.push_str(" NULLS FIRST"),
                    Some(NullsOrder::Last) => key.push_str(" NULLS LAST"),
                    None => {}
                }
                key
            })
            .collect();
        let nulls = if index.nulls_not_distinct {
            " NULLS NOT DISTINCT"
        } else {
            ""
        };
        let mut params = Vec::new();
        if let Some(m) = index.hnsw_m {
            params.push(format!("m = {m}"));
        }
        if let Some(ef) = index.hnsw_ef_construction {
            params.push(format!("ef_construction = {ef}"));
        }
        if let Some(lists) = index.ivfflat_lists {
            params.push(format!("lists = {lists}"));
        }
        let with = if params.is_empty() {
            String::new()
        } else {
            format!(" WITH ({})", params.join(", "))
        };
        let predicate = index
            .predicate
            .as_ref()
            .map(|p| format!(" WHERE {p}"))
            .unwrap_or_default();
        format!(
            "CREATE {unique}INDEX \"{}\" ON \"{}\"{using}({}){nulls}{with}{predicate};",
            index.name,
            index.table_name,
            cols.join(", ")
        )
    }

    /// Create `index`: a UNIQUE constraint's (`constraint`, with no
    /// method, operator class, predicate or parameters, which a constraint
    /// cannot have) as the constraint, else with CREATE INDEX.
    fn create_index_of(&self, index: &IndexDiff) -> String {
        let plain = IndexDiff {
            nulls_not_distinct: false,
            ..index.clone()
        };
        if index.constraint && index.unique && !plain.has_options() {
            let nulls = if index.nulls_not_distinct {
                " NULLS NOT DISTINCT"
            } else {
                ""
            };
            let cols: Vec<String> = index.columns.iter().map(|c| format!("\"{c}\"")).collect();
            format!(
                "ALTER TABLE \"{}\" ADD CONSTRAINT \"{}\" UNIQUE{nulls} ({});",
                index.table_name,
                index.name,
                cols.join(", ")
            )
        } else {
            self.create_index(index)
        }
    }

    /// Drop `index`: a UNIQUE constraint's with DROP CONSTRAINT (DROP
    /// INDEX cannot drop it); another unique one that could be a
    /// constraint's (no predicate, method, operator class or parameter),
    /// which may back a constraint all the same (a `@@unique` created in
    /// CREATE TABLE, read from a schema rather than the database), both
    /// ways; any other (a partial unique index included, which is never a
    /// constraint's) with DROP INDEX.
    fn drop_index_of(&self, index: &IndexDiff) -> String {
        let drop = self.drop_index(&index.name, &index.table_name);
        let drop_constraint = format!(
            "ALTER TABLE \"{}\" DROP CONSTRAINT IF EXISTS \"{}\";",
            index.table_name, index.name
        );
        if index.constraint {
            drop_constraint
        } else if index.fits_a_constraint() {
            format!("{drop_constraint}\n{drop}")
        } else {
            drop
        }
    }

    /// Generate DROP INDEX statement.
    fn drop_index(&self, name: &str, _table: &str) -> String {
        format!("DROP INDEX IF EXISTS \"{}\";", name)
    }

    /// Generate CREATE VIEW statement, followed by the `COMMENT` recording
    /// its SQL as written and PostgreSQL's definition of it (see
    /// [`VIEW_RECORD_MARKER`]), after the comment text the view had when
    /// `recreated` (see [`Self::record_view`]). A materialized one is
    /// created without data when `empty`, to be filled after
    /// ([`Self::fill_view`]).
    fn create_view(&self, view: &ViewDiff, recreated: bool, empty: bool) -> String {
        let (kind, create) = if view.is_materialized {
            ("MATERIALIZED VIEW", "CREATE MATERIALIZED VIEW")
        } else {
            ("VIEW", "CREATE OR REPLACE VIEW")
        };
        let ViewQuery { query, with_data } = view_query(&view.sql_query);
        let data = if view.is_materialized && (empty || with_data == Some(false)) {
            "\nWITH NO DATA"
        } else {
            ""
        };
        format!(
            "{create} {name} AS\n{query}{data};\n\n{record}",
            name = crate::timescale::quote_ident(&view.view_name),
            record = self.record_view(view, kind, recreated),
        )
    }

    /// The `COMMENT ON {kind}` of an existing view: the text of its
    /// comment that is not prax's, read in the database the migration runs
    /// on (the comment it has, or, when `recreated`, the one it had:
    /// [`Self::capture_view_state`]) as [`parse_view_comment`] reads it,
    /// then prax's record of its SQL and of
    /// PostgreSQL's definition (read in the database, as the view now is,
    /// with only `pg_catalog` searched: every other name qualified, so it
    /// reads the same whatever the connection's `search_path`).
    fn record_view(&self, view: &ViewDiff, kind: &str, recreated: bool) -> String {
        use crate::timescale::{quote_ident, quote_literal, regclass_literal};
        let comment = if recreated {
            format!(
                "(SELECT s.statement FROM pg_temp.prax_view_state s WHERE s.relation = {} \
                 AND s.position = 0)",
                quote_literal(&quote_ident(&view.view_name))
            )
        } else {
            "obj_description(rel, 'pg_class')".to_string()
        };
        format!(
            "DO $prax_view$ DECLARE rel regclass := {name}::regclass; \
             path text := current_setting('search_path'); viewdef text; \
             note text := {comment}; BEGIN \
             PERFORM set_config('search_path', 'pg_catalog', true); \
             viewdef := pg_get_viewdef(rel); \
             PERFORM set_config('search_path', path, true); \
             note := CASE WHEN note ~ E'^prax:view:v[12]\\n' THEN NULL \
             ELSE nullif(coalesce(substring(note from E'^(.*)\\n{marker}\\n'), note), '') END; \
             EXECUTE format('COMMENT ON {kind} %s IS %L', rel, \
             coalesce(note || E'\\n', '') || E'{marker}\\n' \
             || json_build_object('sql', {sql}::text, 'viewdef', viewdef)::text); \
             END $prax_view$;",
            name = regclass_literal(&view.view_name),
            marker = VIEW_RECORD_MARKER,
            sql = quote_literal(&view.sql_query),
        )
    }

    /// Drop view `name`, a materialized one or not (`DROP VIEW` refuses a
    /// materialized view): whichever the database has. Without `CASCADE`:
    /// what reads it is dropped first, and a view left reading it fails
    /// the migration rather than being dropped with it.
    fn drop_view_of_either_kind(&self, name: &str) -> String {
        let quoted = crate::timescale::quote_ident(name);
        format!(
            "DO $prax$ BEGIN IF (SELECT relkind FROM pg_class WHERE oid = to_regclass({})) = 'm' \
             THEN DROP MATERIALIZED VIEW {quoted}; ELSE DROP VIEW IF EXISTS {quoted}; END IF; \
             END $prax$;",
            crate::timescale::regclass_literal(name)
        )
    }

    /// Create a view this migration dropped again: the view, its data and
    /// indexes (a materialized one's), then what was set on it in the
    /// database (captured before the drop by
    /// [`Self::capture_view_states`]).
    fn recreate_view(&self, view: &ViewDiff) -> String {
        let mut stmts = vec![self.create_view(view, true, true)];
        if view.is_materialized {
            stmts.push(self.fill_view(view));
        }
        stmts.extend(view.indexes.iter().map(|i| self.create_index(i)));
        stmts.push(self.restore_view_state(&view.view_name));
        stmts.join("\n\n")
    }

    /// Capture what is set on each of `views`, in the order they are
    /// dropped ([`Self::capture_view_state`]), then drop their rules (set
    /// again by [`Self::finish_recreated_views`]): one may use another of
    /// the views, or be used in both directions, which would keep any from
    /// being dropped first.
    fn capture_view_states(&self, views: &[&str]) -> String {
        // Without the TEMP privilege on the database (revoked from
        // PUBLIC on a hardened one) the table cannot be created: the
        // migration fails saying what it needs.
        let mut stmts = vec![
            "DO $prax_view_state$ BEGIN \
             CREATE TEMP TABLE IF NOT EXISTS prax_view_state (captured int GENERATED ALWAYS AS \
             IDENTITY, relation text NOT NULL, relkind \"char\", position int NOT NULL, \
             column_name text, statement text NOT NULL) ON COMMIT DROP; \
             EXCEPTION WHEN insufficient_privilege THEN RAISE EXCEPTION USING \
             ERRCODE = 'insufficient_privilege', MESSAGE = format('recreating a view needs the \
             TEMP privilege on the database (GRANT TEMP ON DATABASE %I TO %I): %s', \
             current_database(), current_user, SQLERRM); \
             END $prax_view_state$;"
                .to_string(),
        ];
        stmts.extend(views.iter().map(|name| self.capture_view_state(name)));
        stmts.push(
            "DO $prax_view_state$ DECLARE r record; BEGIN \
             FOR r IN SELECT w.rulename, w.ev_class::regclass AS relation FROM pg_rewrite w \
             WHERE w.rulename <> '_RETURN' AND w.ev_class IN \
             (SELECT to_regclass(s.relation) FROM pg_temp.prax_view_state s) \
             LOOP EXECUTE format('DROP RULE %I ON %s', r.rulename, r.relation); END LOOP; \
             END $prax_view_state$;"
                .to_string(),
        );
        stmts.join("\n")
    }

    /// Capture what is set on view `name` in the database (if it exists)
    /// into `pg_temp.prax_view_state` (dropped at commit), as the
    /// statements that set it again, in order: its options, column
    /// defaults, statistics targets and comments, its triggers
    /// (`pg_get_triggerdef`: `INSTEAD OF` ones),
    /// its owner, then its privileges (the owner's too; whether any was
    /// recorded is position 5) and its columns'; then its rules but its
    /// own, `_RETURN` (position 8), and, for a materialized view without
    /// data, that it has none (9), or that it has (10):
    /// [`Self::finish_recreated_views`], [`Self::fill_view`]. Position 0 is its comment, as
    /// text ([`Self::record_view`]). A grant is made again by the owner
    /// (its first grantor is not kept).
    fn capture_view_state(&self, name: &str) -> String {
        use crate::timescale::{quote_ident, quote_literal};
        let rel = quote_literal(&quote_ident(name));
        let grantee = "CASE WHEN g.grantee = 0 THEN 'PUBLIC' \
                       ELSE quote_ident(pg_get_userbyid(g.grantee)) END";
        let option = "CASE WHEN g.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END";
        format!(
            "DELETE FROM pg_temp.prax_view_state WHERE relation = {rel};\n\
             INSERT INTO pg_temp.prax_view_state (relation, relkind, position, column_name, statement)\n\
             SELECT {rel}, s.relkind, s.position, s.column_name, s.statement FROM (\n\
             SELECT NULL::\"char\" AS relkind, 0 AS position, NULL::text AS column_name, \
             obj_description(to_regclass({rel}), 'pg_class') AS statement \
             WHERE obj_description(to_regclass({rel}), 'pg_class') IS NOT NULL\n\
             UNION ALL SELECT c.relkind, 1, NULL, \
             format('ALTER TABLE %s SET (%s)', {rel}, (SELECT string_agg(format('%I = %L', \
             o.option_name, o.option_value), ', ') FROM pg_options_to_table(c.reloptions) o)) \
             FROM pg_class c WHERE c.oid = to_regclass({rel}) \
             AND c.reloptions IS NOT NULL\n\
             UNION ALL SELECT 'v', 1, a.attname::text, \
             format('ALTER TABLE %s ALTER COLUMN %I SET DEFAULT %s', {rel}, a.attname, \
             pg_get_expr(d.adbin, d.adrelid)) FROM pg_attrdef d JOIN pg_attribute a \
             ON a.attrelid = d.adrelid AND a.attnum = d.adnum WHERE d.adrelid = to_regclass({rel})\n\
             UNION ALL SELECT 'm', 1, a.attname::text, \
             format('ALTER TABLE %s ALTER COLUMN %I SET STATISTICS %s', {rel}, a.attname, \
             a.attstattarget) FROM pg_attribute a WHERE a.attrelid = to_regclass({rel}) \
             AND a.attnum > 0 AND NOT a.attisdropped AND a.attstattarget >= 0\n\
             UNION ALL SELECT NULL, 2, a.attname::text, format('COMMENT ON COLUMN %s.%I IS %L', \
             {rel}, a.attname, d.description) FROM pg_class c JOIN pg_attribute a \
             ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped JOIN pg_description d \
             ON d.objoid = c.oid AND d.classoid = 'pg_class'::regclass AND d.objsubid = a.attnum \
             WHERE c.oid = to_regclass({rel})\n\
             UNION ALL SELECT 'v', 8, NULL, pg_get_ruledef(w.oid) FROM pg_rewrite w \
             WHERE w.ev_class = to_regclass({rel}) AND w.rulename <> '_RETURN'\n\
             UNION ALL SELECT 'v', 3, NULL, pg_get_triggerdef(t.oid) FROM pg_trigger t \
             WHERE t.tgrelid = to_regclass({rel}) AND NOT t.tgisinternal\n\
             UNION ALL SELECT NULL, 4, NULL, format('ALTER TABLE %s OWNER TO %I', {rel}, \
             pg_get_userbyid(c.relowner)) FROM pg_class c WHERE c.oid = to_regclass({rel})\n\
             UNION ALL SELECT NULL, 5, NULL, format('REVOKE ALL ON %s FROM %I', {rel}, \
             pg_get_userbyid(c.relowner)) FROM pg_class c WHERE c.oid = to_regclass({rel}) \
             AND c.relacl IS NOT NULL\n\
             UNION ALL SELECT NULL, 6, NULL, format('GRANT %s ON %s TO %s%s', g.privilege_type, \
             {rel}, {grantee}, {option}) FROM pg_class c, \
             aclexplode(coalesce(c.relacl, acldefault('r', c.relowner))) g \
             WHERE c.oid = to_regclass({rel})\n\
             UNION ALL SELECT NULL, 7, a.attname::text, format('GRANT %s (%I) ON %s TO %s%s', \
             g.privilege_type, a.attname, {rel}, {grantee}, {option}) FROM pg_class c \
             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped, \
             aclexplode(a.attacl) g WHERE c.oid = to_regclass({rel})\n\
             UNION ALL SELECT 'm', 9, NULL, format('REFRESH MATERIALIZED VIEW %s WITH NO DATA', \
             {rel}) FROM pg_class c WHERE c.oid = to_regclass({rel}) AND c.relkind = 'm' \
             AND NOT c.relispopulated\n\
             UNION ALL SELECT 'm', 10, NULL, format('REFRESH MATERIALIZED VIEW %s', {rel}) \
             FROM pg_class c WHERE c.oid = to_regclass({rel}) AND c.relkind = 'm' \
             AND c.relispopulated\n\
             ) s;"
        )
    }

    /// Set again on view `name`, just created, what
    /// [`Self::capture_view_state`] captured: in order, each statement
    /// that still applies (an option of the kind of view it now is, a
    /// trigger on a view, a column's comment or privileges on a column it
    /// still has). Its privileges are those captured alone: what the
    /// schema's default privileges granted on the new view is revoked
    /// first. A view that had none recorded (the owner's defaults) and has
    /// none now is left so.
    fn restore_view_state(&self, name: &str) -> String {
        use crate::timescale::{quote_ident, quote_literal};
        let rel = quote_literal(&quote_ident(name));
        format!(
            "DO $prax_view_state$ DECLARE r record; g record; granted boolean; BEGIN \
             FOR r IN SELECT s.statement, s.position FROM pg_temp.prax_view_state s \
             WHERE s.relation = {rel} AND s.position BETWEEN 1 AND 7 \
             AND (s.relkind IS NULL OR s.relkind = (SELECT c.relkind FROM pg_class c \
             WHERE c.oid = {rel}::regclass)) \
             AND (s.column_name IS NULL OR EXISTS (SELECT 1 FROM pg_attribute a \
             WHERE a.attrelid = {rel}::regclass AND a.attname = s.column_name \
             AND NOT a.attisdropped)) \
             ORDER BY s.position, s.statement LOOP \
             IF r.position >= 5 AND granted IS NULL THEN \
             granted := EXISTS (SELECT 1 FROM pg_temp.prax_view_state s \
             WHERE s.relation = {rel} AND s.position = 5) \
             OR (SELECT c.relacl IS NOT NULL FROM pg_class c WHERE c.oid = {rel}::regclass); \
             FOR g IN SELECT DISTINCT CASE WHEN a.grantee = 0 THEN 'PUBLIC' \
             ELSE quote_ident(pg_get_userbyid(a.grantee)) END AS name \
             FROM pg_class c, aclexplode(c.relacl) a WHERE c.oid = {rel}::regclass \
             LOOP EXECUTE format('REVOKE ALL ON %s FROM %s', {rel}, g.name); END LOOP; \
             END IF; \
             IF r.position NOT IN (5, 6) OR granted THEN {execute} END IF; END LOOP; \
             END $prax_view_state$;",
            execute = execute_captured(&rel),
        )
    }

    /// Fill materialized view `view`, just created, unless it held no data
    /// in the database; one that was not there (as a materialized view) is
    /// filled unless its SQL says `WITH NO DATA`. One it reads that this migration recreated empty is filled for it
    /// first (and emptied again by [`Self::finish_recreated_views`]); one
    /// left alone without data is an error naming `view`.
    fn fill_view(&self, view: &ViewDiff) -> String {
        use crate::timescale::{quote_ident, quote_literal};
        let rel = quote_literal(&quote_ident(&view.view_name));
        // Whether it stays empty: what the database had (9 without data, 10
        // with), then what the SQL says.
        let (not, position) = if view_query(&view.sql_query).with_data == Some(false) {
            ("NOT ", 10)
        } else {
            ("", 9)
        };
        format!(
            "DO $prax_view_data$ DECLARE r record; BEGIN \
             IF {not}EXISTS (SELECT 1 FROM pg_temp.prax_view_state s WHERE s.relation = {rel} \
             AND s.position = {position}) THEN RETURN; END IF; \
             BEGIN EXECUTE format('REFRESH MATERIALIZED VIEW %s', {rel}); RETURN; \
             EXCEPTION WHEN object_not_in_prerequisite_state THEN NULL; END; \
             FOR r IN SELECT s.relation FROM pg_temp.prax_view_state s JOIN pg_class c \
             ON c.oid = to_regclass(s.relation) WHERE s.position = 9 AND c.relkind = 'm' \
             AND NOT c.relispopulated ORDER BY s.captured DESC LOOP \
             BEGIN EXECUTE format('REFRESH MATERIALIZED VIEW %s', r.relation); \
             EXCEPTION WHEN object_not_in_prerequisite_state THEN NULL; END; END LOOP; \
             BEGIN EXECUTE format('REFRESH MATERIALIZED VIEW %s', {rel}); \
             EXCEPTION WHEN object_not_in_prerequisite_state THEN \
             RAISE EXCEPTION 'cannot fill materialized view %: %', {rel}, SQLERRM \
             USING ERRCODE = SQLSTATE, HINT = 'Refresh the materialized view it reads first.'; \
             END; END $prax_view_data$;"
        )
    }

    /// Once every view is created: set again the rules of those recreated
    /// (one may use another view), then empty again the materialized ones
    /// that held no data and were filled for another to read
    /// ([`Self::fill_view`]).
    fn finish_recreated_views(&self) -> String {
        format!(
            "DO $prax_view_state$ DECLARE r record; BEGIN \
             FOR r IN SELECT s.relation, s.statement FROM pg_temp.prax_view_state s \
             JOIN pg_class c ON c.oid = to_regclass(s.relation) WHERE \
             (s.position = 8 AND c.relkind = 'v') \
             OR (s.position = 9 AND c.relkind = 'm' AND c.relispopulated) \
             ORDER BY s.position, s.relation, s.statement LOOP {execute} END LOOP; \
             END $prax_view_state$;",
            execute = execute_captured("r.relation"),
        )
    }

    /// DROP VIEW without CASCADE, for `down`: a dependant left behind fails
    /// the rollback instead of being dropped with the view.
    fn drop_view_restrict(&self, name: &str, is_materialized: bool) -> String {
        let name = crate::timescale::quote_ident(name);
        if is_materialized {
            format!("DROP MATERIALIZED VIEW IF EXISTS {name};")
        } else {
            format!("DROP VIEW IF EXISTS {name};")
        }
    }

    /// Generate REFRESH MATERIALIZED VIEW statement.
    #[allow(dead_code)]
    fn refresh_materialized_view(&self, name: &str, concurrently: bool) -> String {
        if concurrently {
            format!("REFRESH MATERIALIZED VIEW CONCURRENTLY \"{}\";", name)
        } else {
            format!("REFRESH MATERIALIZED VIEW \"{}\";", name)
        }
    }
}

/// Generated SQL for a migration.
#[derive(Debug, Clone, Default)]
pub struct MigrationSql {
    /// SQL to apply the migration.
    pub up: String,
    /// SQL to rollback the migration: the inverse of every `up` statement in
    /// reverse order, or empty when [`irreversible`](Self::irreversible) is
    /// not.
    pub down: String,
    /// Warnings about data loss or irreversible operations.
    pub warnings: Vec<String>,
    /// The `up` statements (one line each) that have no safe inverse. When
    /// any is listed, `down` is empty: a partial down migration would
    /// "succeed" while leaving part of the migration in place.
    pub irreversible: Vec<String>,
}

impl MigrationSql {
    /// Check if the migration is empty.
    pub fn is_empty(&self) -> bool {
        self.up.trim().is_empty()
    }
}

/// SQL generator for MySQL.
pub struct MySqlGenerator;

impl SupportsGeneratedColumns for MySqlGenerator {}

impl MySqlGenerator {
    /// Generate SQL for a schema diff.
    ///
    /// `down` undoes every statement of `up` in exact reverse order, or is
    /// empty when any `up` statement has no safe inverse (see
    /// [`MigrationSql::irreversible`]). Column alters are irreversible here:
    /// `MODIFY COLUMN` reissues the whole definition, which cannot be
    /// restored reliably.
    pub fn generate(&self, diff: &SchemaDiff) -> MigrationSql {
        let mut up = Vec::new();
        let mut down = DownPlan::default();
        let mut warnings = Vec::new();
        let explicit = |table: &str| diff.explicit_timestamps.iter().any(|t| t == table);
        let guarded = |table: &str, step: Paired| match explicit(table) {
            true => Paired {
                up: Self::with_explicit_timestamps(&step.up),
                down: step.down.as_deref().map(Self::with_explicit_timestamps),
            },
            false => step,
        };

        let guard = |table: &str, statement: String| match explicit(table) {
            true => Self::with_explicit_timestamps(&statement),
            false => statement,
        };

        // Create enums (MySQL uses ENUM type in column definitions)
        // Enums in MySQL are defined per-column, not as separate types

        // Foreign keys dropped, first: the index, key or table one
        // references may be dropped below.
        for alter in &diff.alter_models {
            for step in self.drop_foreign_key_steps(alter) {
                let step = guarded(&alter.table_name, step);
                down.record(&step);
                up.push(step.up);
            }
        }

        // Create models in FK-dependency order (referenced tables first),
        // without their foreign keys: those are added last, as one may
        // reference a unique index created below.
        let created = diff.ordered_create_models();
        for model in &created {
            up.push(guard(&model.table_name, self.create_table(model)));
            down.undo(self.drop_table(&model.table_name));
        }

        // Drop models
        for name in &diff.drop_models {
            let stmt = self.drop_table(name);
            down.irreversible(&stmt);
            up.push(stmt);
            warnings.push(format!(
                "Dropping table '{}' - all data will be lost and cannot be recovered",
                name
            ));
        }

        // Alter models
        for alter in &diff.alter_models {
            // Warn about dropped columns
            for field_name in &alter.drop_fields {
                warnings.push(format!(
                    "Dropping column '{}' from table '{}' - data in this column will be lost",
                    field_name, alter.table_name
                ));
            }

            // Warn about column type changes
            for field in &alter.alter_fields {
                if let Some(_new_type) = &field.new_type
                    && field.old_type.is_some()
                {
                    warnings.push(format!(
                            "Changing column '{}' type in table '{}' - reverse migration may fail if data is incompatible",
                            field.name, alter.table_name
                        ));
                }
            }

            // The rows there have no value for a required column added
            // without a default. MySQL fills in a zero for most types, which
            // for a date is none that can be read again.
            let date_type = |sql_type: &str| {
                let sql_type = mysql_column_type(sql_type).to_ascii_uppercase();
                let base = sql_type.split(['(', ' ']).next().unwrap_or_default();
                match base {
                    "TIMESTAMP" | "DATETIME" => Some("0000-00-00 00:00:00"),
                    "DATE" => Some("0000-00-00"),
                    _ => None,
                }
            };
            for field in &alter.add_fields {
                if let Some(zero) = date_type(&field.sql_type)
                    && !field.nullable
                    && field.default.is_none()
                    && field.generated.is_none()
                {
                    warnings.push(format!(
                        "Adding required column '{}' to table '{}' without a default: the rows \
                         already there may get '{zero}', which is no date, or the server refuses \
                         the change, depending on its version and settings. Give it a \
                         `@default(...)`, or add it optional, fill it, and make it required in a \
                         later migration",
                        field.column_name, alter.table_name
                    ));
                }
            }
            for field in &alter.alter_fields {
                let sql_type = field.new_type.as_ref().or(field.old_type.as_ref());
                if field.new_nullable == Some(false)
                    && sql_type.is_some_and(|t| {
                        mysql_column_type(t)
                            .to_ascii_uppercase()
                            .starts_with("TIMESTAMP")
                    })
                {
                    warnings.push(format!(
                        "Making column '{}' of table '{}' required: MariaDB gives the rows where \
                         it is NULL the time of the migration, and MySQL refuses the change while \
                         there are any. Fill them first",
                        field.column_name, alter.table_name
                    ));
                }
            }

            // An added foreign key makes MySQL create an index for it unless
            // one already supports it; see `alter_table_steps`.
            for fk in &alter.add_foreign_keys {
                warnings.push(format!(
                    "Adding foreign key '{}' to table '{}': MySQL creates an index for it \
                     unless an existing index supports it, which a rollback cannot tell \
                     apart, so this migration gets no down.sql",
                    fk.constraint_name, alter.table_name
                ));
            }

            for step in self.alter_table_steps(alter, explicit(&alter.table_name)) {
                let step = guarded(&alter.table_name, step);
                down.record(&step);
                // Some are of the down alone.
                if !step.up.is_empty() {
                    up.push(step.up);
                }
            }
        }

        // Create indexes
        for index in &diff.create_indexes {
            up.push(guard(&index.table_name, self.create_index(index)));
            down.undo(self.drop_index(&index.name, &index.table_name));
        }

        // Drop indexes
        for index in &diff.drop_indexes {
            up.push(self.drop_index(&index.name, &index.table_name));
            down.undo(self.create_index(index));
        }

        // Add foreign keys, once every column and index they reference
        // exists: the altered tables', then the new tables'.
        for alter in &diff.alter_models {
            for step in self.add_foreign_key_steps(alter) {
                let step = guarded(&alter.table_name, step);
                down.record(&step);
                up.push(step.up);
            }
        }
        for model in &created {
            for fk in &model.foreign_keys {
                let add = self.add_foreign_key(&model.table_name, fk);
                up.push(guard(&model.table_name, add));
                down.undo(self.drop_foreign_key(&model.table_name, &fk.constraint_name));
            }
        }

        // Create views (after tables they depend on)
        for view in &diff.create_views {
            up.push(self.create_view(view));
            down.undo(self.drop_view(&view.view_name));
        }

        // Drop views
        for name in &diff.drop_views {
            let stmt = self.drop_view(name);
            down.irreversible(&stmt);
            up.push(stmt);
        }

        // Alter views (drop and recreate)
        for view in &diff.alter_views {
            let drop = self.drop_view(&view.view_name);
            down.irreversible(&drop);
            up.push(drop);
            up.push(self.create_view(view));
        }

        // Procedure changes
        if let Some(proc_diff) = &diff.procedures {
            let generator = ProcedureSqlGenerator::new(ProcedureDbType::MySQL);
            let proc_sql = generator.generate_migration(proc_diff);
            record_procedures(proc_diff, &proc_sql.up, &proc_sql.down, &mut down);
            if !proc_sql.up.is_empty() {
                up.push(proc_sql.up);
            }
        }

        let (down, irreversible) = down.finish("\n\n");
        MigrationSql {
            up: up.join("\n\n"),
            down,
            warnings,
            irreversible,
        }
    }

    /// Generate CREATE TABLE statement, without the foreign keys (see
    /// [`Self::generate`]).
    fn create_table(&self, model: &ModelDiff) -> String {
        let mut columns = Vec::new();

        for field in &model.fields {
            columns.push(self.column_definition(field));
        }

        // Add primary key constraint
        if !model.primary_key.is_empty() {
            let pk_cols: Vec<String> = model
                .primary_key
                .iter()
                .map(|c| format!("`{}`", c))
                .collect();
            columns.push(format!("PRIMARY KEY ({})", pk_cols.join(", ")));
        }

        // Add unique constraints
        for uc in &model.unique_constraints {
            let cols: Vec<String> = uc.columns.iter().map(|c| format!("`{}`", c)).collect();
            let constraint = if let Some(name) = &uc.name {
                format!("CONSTRAINT `{}` UNIQUE ({})", name, cols.join(", "))
            } else {
                format!("UNIQUE ({})", cols.join(", "))
            };
            columns.push(constraint);
        }

        format!(
            "CREATE TABLE `{}` (\n    {}\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;",
            model.table_name,
            columns.join(",\n    ")
        )
    }

    /// Generate column definition for MySQL.
    fn column_definition(&self, field: &FieldDiff) -> String {
        let sql_type = match field.sql_type.as_str() {
            "INTEGER" if field.is_auto_increment => "INT AUTO_INCREMENT".to_string(),
            "BIGINT" if field.is_auto_increment => "BIGINT AUTO_INCREMENT".to_string(),
            other => mysql_column_type(other),
        };

        // Generated columns use MySQL's `AS (<expr>) STORED|VIRTUAL` syntax.
        if let Some(generated_col) = &field.generated {
            let keyword = if generated_col.stored {
                "STORED"
            } else {
                "VIRTUAL"
            };
            return format!(
                "`{}` {} AS ({}) {}",
                field.column_name, sql_type, generated_col.expression, keyword
            );
        }

        let mut parts = vec![format!("`{}`", field.column_name)];
        let default = field.default.as_ref().map(|d| mysql_default(d, &sql_type));
        let is_timestamp = sql_type.starts_with("TIMESTAMP");
        parts.push(sql_type);

        if !field.nullable && !field.is_primary_key {
            parts.push("NOT NULL".to_string());
        } else if field.nullable && is_timestamp {
            // Without `explicit_defaults_for_timestamp` it is required
            // unless it says so.
            parts.push("NULL".to_string());
        }

        if field.is_unique && !field.is_primary_key {
            parts.push("UNIQUE".to_string());
        }

        if let Some(default) = default {
            parts.push(format!("DEFAULT {default}"));
        }

        parts.join(" ")
    }

    /// Generate DROP TABLE statement.
    fn drop_table(&self, name: &str) -> String {
        format!("DROP TABLE IF EXISTS `{}`;", name)
    }

    /// Generate ALTER TABLE statements, each with its inverse. Column
    /// alters have none: `MODIFY COLUMN` reissues the full definition, and
    /// the old one (default included) is not fully known.
    ///
    /// `explicit_timestamps`: whether the table is one of
    /// [`SchemaDiff::explicit_timestamps`].
    fn alter_table_steps(&self, alter: &ModelAlterDiff, explicit_timestamps: bool) -> Vec<Paired> {
        let table = &alter.table_name;
        let mut stmts = Vec::new();
        let add_key_clause = |key: &crate::diff::PrimaryKeyDiff| {
            let columns: Vec<String> = key.columns.iter().map(|c| format!("`{c}`")).collect();
            format!("ADD PRIMARY KEY ({})", columns.join(", "))
        };
        let add_key = |key| format!("ALTER TABLE `{table}` {};", add_key_clause(key));
        let drop_key = format!("ALTER TABLE `{table}` DROP PRIMARY KEY;");
        // A primary key that changes (MySQL's is always `PRIMARY`, so
        // never renamed): the old one dropped first, added back by the
        // down unless one of its columns is dropped.
        let key_change = alter.primary_key.as_ref().filter(|c| !c.is_rename());
        if let Some(old) = key_change.and_then(|c| c.old.as_ref()) {
            stmts.push(
                if old.columns.iter().any(|c| alter.drop_fields.contains(c)) {
                    Paired::irreversible(drop_key.clone())
                } else {
                    Paired::reversible(drop_key.clone(), add_key(old))
                },
            );
        }

        // Add columns (dropping one drops its indexes with it)
        for field in &alter.add_fields {
            stmts.push(Paired::reversible(
                format!(
                    "ALTER TABLE `{}` ADD COLUMN {};",
                    table,
                    self.column_definition(field)
                ),
                format!(
                    "ALTER TABLE `{}` DROP COLUMN `{}`;",
                    table, field.column_name
                ),
            ));
        }

        // Where indexes go and others come, all is one statement. MySQL
        // refuses to drop an index a foreign key needs before another takes
        // its place, and drops the one it made for a foreign key by itself
        // once another does. Nor can an index stay while one of its columns
        // gets a type MySQL does not index (`TEXT`), or a value too long for
        // it: those columns are changed in the statement too. So is the
        // primary key added, which can take the place of an index as well.
        // Full-text indexes are not in it if they can be left out, for MySQL
        // adds one in a statement: those that go are if another takes their
        // name.
        let is_full_text =
            |index: &IndexDiff| index.index_type == Some(prax_schema::ast::IndexType::FullText);
        let covers = |index: &IndexDiff, field: &FieldAlterDiff| {
            field.new_type.is_some() && index.columns.contains(&field.column_name)
        };
        let changes = || alter.change_indexes.iter().chain(&alter.rename_indexes);
        let is_retyped = |i: &IndexDiff| alter.alter_fields.iter().any(|field| covers(i, field));
        // What is replaced by a full-text index is so on its own, unless it
        // is in the way of a new type, or another index has or gets one of the
        // two names, or can take its place for a foreign key.
        let new_key = key_change.and_then(|c| c.new.as_ref());
        let takes_over = |new: &IndexDiff, old: &IndexDiff| {
            !is_full_text(new) && new.columns.first() == old.columns.first()
        };
        let is_alone = |c: &crate::diff::IndexChange| {
            let mut others = changes().filter(|other| !std::ptr::eq(*other, c));
            let mut added = alter.add_indexes.iter();
            let mut gone = alter.drop_indexes.iter();
            is_full_text(&c.new)
                && !is_retyped(&c.old)
                && !new_key.is_some_and(|key| key.columns.first() == c.old.columns.first())
                && !others.any(|o| {
                    o.new.name == c.old.name
                        || o.old.name == c.new.name
                        || takes_over(&o.new, &c.old)
                })
                && !added.any(|i| i.name == c.old.name || takes_over(i, &c.old))
                && !gone.any(|i| i.name == c.new.name)
        };
        let is_wanted = |name: &str| {
            let mut news = alter.add_indexes.iter().chain(changes().map(|c| &c.new));
            news.any(|i| i.name == name)
        };
        let (dropped_alone, mut dropped): (Vec<_>, Vec<_>) = alter
            .drop_indexes
            .iter()
            .partition(|i| is_full_text(i) && !is_retyped(i) && !is_wanted(&i.name));
        dropped.extend(changes().filter(|c| !is_alone(c)).map(|c| &c.old));
        let news = || {
            let changed = changes().filter(|c| !is_alone(c)).map(|c| &c.new);
            alter.add_indexes.iter().chain(changed)
        };
        let added: Vec<&IndexDiff> = news().filter(|i| !is_full_text(i)).collect();
        let (altered_with, altered): (Vec<_>, Vec<_>) = alter
            .alter_fields
            .iter()
            .partition(|field| dropped.iter().any(|index| covers(index, field)));

        // Alter columns
        for field in altered {
            let altered = match self.alter_required_timestamp(table, field) {
                Some(stmt) if explicit_timestamps => vec![stmt],
                _ => self.alter_column(table, field),
            };
            stmts.extend(altered.into_iter().map(Paired::irreversible));
        }
        // The new primary key, once its columns exist.
        let (key_with, key_alone) = match new_key {
            Some(key)
                if dropped
                    .iter()
                    .any(|i| i.columns.first() == key.columns.first()) =>
            {
                (Some(key), None)
            }
            key => (None, key),
        };
        let is_one = !altered_with.is_empty()
            || key_with.is_some()
            || (!dropped.is_empty() && !added.is_empty())
            || news().any(|new| dropped.iter().any(|old| old.name == new.name));
        let drops = |indexes: &[&IndexDiff]| -> Vec<String> {
            let clause = |index: &&IndexDiff| format!("DROP INDEX `{}`", index.name);
            indexes.iter().map(clause).collect()
        };
        let adds = |indexes: &[&IndexDiff]| -> Vec<String> {
            indexes.iter().map(|index| self.add_index(index)).collect()
        };
        let statement =
            |clauses: Vec<String>| format!("ALTER TABLE `{table}` {};", clauses.join(", "));
        if is_one {
            let modified = altered_with.iter().filter_map(|field| {
                let sql_type = field.new_type.as_ref()?;
                Some(self.modify_column(field, sql_type))
            });
            let up = drops(&dropped)
                .into_iter()
                .chain(modified)
                .chain(key_with.map(add_key_clause))
                .chain(adds(&added));
            let up = statement(up.collect());
            if altered_with.is_empty() {
                // The down adds one full-text index with the others, and
                // each further one after them.
                let (text, mut others): (Vec<&IndexDiff>, Vec<&IndexDiff>) =
                    dropped.iter().partition(|i| is_full_text(i));
                others.extend(text.first());
                for index in text.iter().skip(1) {
                    stmts.push(Paired::reversible(String::new(), self.create_index(index)));
                }
                let down = drops(&added)
                    .into_iter()
                    .chain(key_with.map(|_| "DROP PRIMARY KEY".to_string()))
                    .chain(adds(&others));
                stmts.push(Paired::reversible(up, statement(down.collect())));
            } else {
                stmts.push(Paired::irreversible(up));
            }
        }

        if let Some(new) = key_alone {
            stmts.push(Paired::reversible(add_key(new), drop_key));
        }

        // The other indexes: added ones are dropped by the down, dropped
        // ones recreated from their definition.
        for index in news().filter(|i| !is_one || is_full_text(i)) {
            stmts.push(Paired::reversible(
                self.create_index(index),
                self.drop_index(&index.name, &index.table_name),
            ));
        }
        let others = if is_one { Vec::new() } else { dropped };
        for index in others.into_iter().chain(dropped_alone) {
            stmts.push(Paired::reversible(
                self.drop_index(&index.name, table),
                self.create_index(index),
            ));
        }
        for change in changes().filter(|c| is_alone(c)) {
            stmts.push(Paired::reversible(
                self.replace_index(&change.old, &change.new),
                self.replace_index(&change.new, &change.old),
            ));
        }

        // Drop columns, after the indexes: MySQL takes a dropped column out
        // of an index still there, which leaves nothing of one on it alone,
        // and may leave duplicates in a unique one.
        for name in &alter.drop_fields {
            stmts.push(Paired::irreversible(format!(
                "ALTER TABLE `{}` DROP COLUMN `{}`;",
                table, name
            )));
        }

        stmts
    }

    /// `stmt`, a `CREATE TABLE` or `ALTER TABLE` (or `CREATE INDEX`), run with
    /// `explicit_defaults_for_timestamp` on: MariaDB defines the whole table
    /// again for many of them, and gives a `TIMESTAMP NOT NULL` without a
    /// default `CURRENT_TIMESTAMP`, and `ON UPDATE`, unless that is on.
    fn with_explicit_timestamps(stmt: &str) -> String {
        if stmt.is_empty() || stmt.starts_with("--") {
            return stmt.to_string();
        }
        format!("SET STATEMENT explicit_defaults_for_timestamp = 1 FOR {stmt}")
    }

    /// The statement that makes a column a `TIMESTAMP NOT NULL` without a
    /// default on MariaDB, to be run [`Self::with_explicit_timestamps`].
    /// `None` if `field` does not become or stay one.
    fn alter_required_timestamp(&self, table: &str, field: &FieldAlterDiff) -> Option<String> {
        let sql_type = field.new_type.as_ref().or(field.old_type.as_ref())?;
        let is_required = field.new_nullable.or(field.old_nullable) == Some(false);
        let is_timestamp = mysql_column_type(sql_type)
            .to_ascii_lowercase()
            .starts_with("timestamp");
        if !is_required || !is_timestamp || field.new_default.is_some() {
            return None;
        }
        Some(format!(
            "ALTER TABLE `{table}` {};",
            self.modify_column(field, sql_type)
        ))
    }

    /// Add foreign key `fk` to `table`.
    fn add_foreign_key(&self, table: &str, fk: &ForeignKeyDiff) -> String {
        let quoted = |columns: &[String]| {
            let columns: Vec<String> = columns.iter().map(|c| format!("`{c}`")).collect();
            columns.join(", ")
        };
        let mut clause = format!(
            "ALTER TABLE `{}` ADD CONSTRAINT `{}` FOREIGN KEY ({}) REFERENCES `{}` ({})",
            table,
            fk.constraint_name,
            quoted(&fk.columns),
            fk.referenced_table,
            quoted(&fk.referenced_columns)
        );
        if let Some(action) = &fk.on_delete {
            clause.push_str(&format!(" ON DELETE {action}"));
        }
        if let Some(action) = &fk.on_update {
            clause.push_str(&format!(" ON UPDATE {action}"));
        }
        clause.push(';');
        clause
    }

    /// Drop foreign key `name` of `table`.
    fn drop_foreign_key(&self, table: &str, name: &str) -> String {
        format!("ALTER TABLE `{table}` DROP FOREIGN KEY `{name}`;")
    }

    /// Drop the foreign keys `alter` drops, and the old form of those it
    /// renames (MySQL cannot rename one). Added back by the down, once the
    /// index it had is back, unless one of its columns is dropped too. `DROP
    /// FOREIGN KEY` leaves that index behind: the diff says what becomes of it.
    fn drop_foreign_key_steps(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let table = &alter.table_name;
        let renamed = alter.rename_foreign_keys.iter().map(|rename| &rename.old);
        alter
            .drop_foreign_keys
            .iter()
            .chain(renamed)
            .map(|fk| {
                let drop = self.drop_foreign_key(table, &fk.constraint_name);
                if foreign_key_columns_kept(fk, alter) {
                    Paired::reversible(drop, self.add_foreign_key(table, fk))
                } else {
                    Paired::irreversible(drop)
                }
            })
            .collect()
    }

    /// Add the new form of the foreign keys `alter` renames, and the ones
    /// it adds.
    ///
    /// A renamed one is reversible: if nothing else supports it, MySQL makes
    /// an index for it, that of the old one having been dropped with it, and
    /// drops that again by itself once the down brings back what the old one
    /// used. An added one is not: unless an index on the table already
    /// supports it, MySQL creates one (named after the constraint), and `DROP
    /// FOREIGN KEY` leaves it behind. Whether one did depends on indexes the
    /// diff does not see, and MySQL has no `DROP INDEX IF EXISTS`, so no down
    /// can undo exactly what this did.
    fn add_foreign_key_steps(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let table = &alter.table_name;
        let renamed = alter.rename_foreign_keys.iter().map(|rename| {
            Paired::reversible(
                self.add_foreign_key(table, &rename.new),
                self.drop_foreign_key(table, &rename.new.constraint_name),
            )
        });
        let added = alter
            .add_foreign_keys
            .iter()
            .map(|fk| Paired::irreversible(self.add_foreign_key(table, fk)));
        renamed.chain(added).collect()
    }

    /// Generate ALTER COLUMN statements.
    ///
    /// A change to the default alone is `ALTER COLUMN ... SET DEFAULT` (or
    /// `DROP DEFAULT` when it was removed). MySQL has no standalone SET/DROP
    /// NOT NULL, so a type or nullability change is a MODIFY COLUMN carrying
    /// the full column definition, with the new default if any. The type is
    /// taken from `new_type`, falling back to `old_type` when the type itself
    /// is unchanged; when neither is known the full definition cannot be
    /// built and a comment noting the limitation is emitted instead.
    ///
    /// MODIFY COLUMN treats an omitted NULL/NOT NULL clause as nullable, so
    /// an unchanged nullability falls back to `old_nullable` (always
    /// populated by the differ) to keep a NOT NULL column NOT NULL on a pure
    /// type change.
    fn alter_column(&self, table: &str, field: &FieldAlterDiff) -> Vec<String> {
        let mut stmts = Vec::new();

        // `SET DEFAULT` takes a constant, `CURRENT_TIMESTAMP` not being one,
        // and is refused on a text, blob or JSON column; `MODIFY COLUMN`
        // takes every default the column can have.
        let by_definition = match (&field.new_default, &field.old_type) {
            (Some(default), Some(old_type)) => {
                !is_constant(default) || crate::column_types::mysql_default_is_expression(old_type)
            }
            // MariaDB ignores `DROP DEFAULT` on a `CURRENT_TIMESTAMP`. A
            // required `TIMESTAMP` defined without one may get it back, `ON
            // UPDATE` and all: see `alter_required_timestamp`.
            (None, Some(old_type)) => {
                field
                    .old_default
                    .as_deref()
                    .is_some_and(|d| !is_constant(d))
                    && (field.old_nullable == Some(true)
                        || !old_type.to_ascii_lowercase().starts_with("timestamp"))
            }
            _ => false,
        };

        // A default-only change (or removal) needs no full definition.
        if field.new_type.is_none() && field.new_nullable.is_none() && !by_definition {
            match (&field.new_default, &field.old_default) {
                (Some(new), _) => stmts.push(format!(
                    "ALTER TABLE `{}` ALTER COLUMN `{}` SET DEFAULT {};",
                    table,
                    field.column_name,
                    mysql_default(new, field.old_type.as_deref().unwrap_or_default())
                )),
                (None, Some(_)) => stmts.push(format!(
                    "ALTER TABLE `{}` ALTER COLUMN `{}` DROP DEFAULT;",
                    table, field.column_name
                )),
                (None, None) => {}
            }
            return stmts;
        }

        let Some(sql_type) = field.new_type.as_ref().or(field.old_type.as_ref()) else {
            stmts.push(format!(
                "-- Column `{}` on table `{}` was not altered: column type unknown, \
                 and MySQL MODIFY COLUMN requires the full column definition",
                field.column_name, table
            ));
            return stmts;
        };

        stmts.push(format!(
            "ALTER TABLE `{table}` {};",
            self.modify_column(field, sql_type)
        ));
        stmts
    }

    /// `MODIFY COLUMN` with the full definition of `field`, of type and
    /// options `sql_type`.
    fn modify_column(&self, field: &FieldAlterDiff, sql_type: &str) -> String {
        let sql_type = mysql_column_type(sql_type);
        // MariaDB takes a `CHECK` after everything else.
        let (sql_type, check) = crate::column_types::split_check(&sql_type);
        let mut definition = format!("`{}` {}", field.column_name, sql_type);

        // Unchanged nullability is not in `new_nullable`; reissue the old
        // nullability so omission does not relax the column to nullable.
        match field.new_nullable.or(field.old_nullable) {
            Some(false) => definition.push_str(" NOT NULL"),
            Some(true) => definition.push_str(" NULL"),
            None => {}
        }

        // Without a DEFAULT clause MODIFY COLUMN removes the default.
        if let Some(new_default) = &field.new_default {
            definition.push_str(&format!(
                " DEFAULT {}",
                mysql_default(new_default, sql_type)
            ));
        }
        if let Some(check) = check {
            definition.push_str(&format!(" {check}"));
        }

        format!("MODIFY COLUMN {definition}")
    }

    /// Generate CREATE INDEX statement.
    fn create_index(&self, index: &IndexDiff) -> String {
        format!(
            "CREATE {} `{}` ON `{}`({});",
            Self::index_kind(index),
            index.name,
            index.table_name,
            Self::index_columns(index)
        )
    }

    /// Replace index `old` with `new`, of the same table, in one statement.
    fn replace_index(&self, old: &IndexDiff, new: &IndexDiff) -> String {
        format!(
            "ALTER TABLE `{}` DROP INDEX `{}`, {};",
            old.table_name,
            old.name,
            self.add_index(new)
        )
    }

    /// The clause of `ALTER TABLE` that adds `index`.
    fn add_index(&self, index: &IndexDiff) -> String {
        format!(
            "ADD {} `{}` ({})",
            Self::index_kind(index),
            index.name,
            Self::index_columns(index)
        )
    }

    /// `INDEX`, `UNIQUE INDEX` or `FULLTEXT INDEX`.
    fn index_kind(index: &IndexDiff) -> &'static str {
        match (&index.index_type, index.unique) {
            (Some(prax_schema::ast::IndexType::FullText), _) => "FULLTEXT INDEX",
            (_, true) => "UNIQUE INDEX",
            (_, false) => "INDEX",
        }
    }

    /// The columns of `index`, each with its sort order.
    fn index_columns(index: &IndexDiff) -> String {
        let columns: Vec<String> = index
            .columns
            .iter()
            .zip(index.column_orders())
            .map(|(c, order)| format!("`{c}`{}", desc_suffix(order)))
            .collect();
        columns.join(", ")
    }

    /// Generate DROP INDEX statement.
    fn drop_index(&self, name: &str, table: &str) -> String {
        format!("DROP INDEX `{}` ON `{}`;", name, table)
    }

    /// Generate CREATE VIEW statement.
    fn create_view(&self, view: &ViewDiff) -> String {
        // MySQL doesn't support materialized views natively
        // but we can create a regular view
        format!(
            "CREATE OR REPLACE VIEW `{}` AS\n{}",
            view.view_name,
            terminated(&view.sql_query)
        )
    }

    /// Generate DROP VIEW statement.
    fn drop_view(&self, name: &str) -> String {
        format!("DROP VIEW IF EXISTS `{}`;", name)
    }
}

/// ` DESC` for a descending index column, as MySQL, SQLite and SQL Server
/// write it; they have no `NULLS FIRST | LAST` in an index (the differ
/// refuses a column's `nulls:` for them).
fn desc_suffix(order: IndexOrder) -> &'static str {
    match order.sort {
        SortOrder::Asc => "",
        SortOrder::Desc => " DESC",
    }
}

/// SQL generator for SQLite.
pub struct SqliteGenerator;

impl SupportsGeneratedColumns for SqliteGenerator {}

impl SqliteGenerator {
    /// Generate SQL for a schema diff.
    ///
    /// `down` undoes every statement of `up` in exact reverse order, or is
    /// empty when any `up` statement has no safe inverse (see
    /// [`MigrationSql::irreversible`]).
    pub fn generate(&self, diff: &SchemaDiff) -> MigrationSql {
        let mut up = Vec::new();
        let mut down = DownPlan::default();
        let mut warnings = Vec::new();

        // Create models in FK-dependency order (referenced tables first).
        // `down` is reversed at the end, so each model's virtual tables drop
        // before it, and dependent tables drop before the tables they
        // reference.
        for model in diff.ordered_create_models() {
            up.push(self.create_table(model));
            down.undo(self.drop_table(&model.table_name));
            up.extend(self.create_vector_virtual_tables(model));
            for drop in self.drop_vector_virtual_tables(model) {
                down.undo(drop);
            }
        }

        // Drop models
        for name in &diff.drop_models {
            let stmt = self.drop_table(name);
            down.irreversible(&stmt);
            up.push(stmt);
            warnings.push(format!(
                "Dropping table '{}' - all data will be lost and cannot be recovered",
                name
            ));
        }

        // Alter models
        for alter in &diff.alter_models {
            // Warn about dropped columns
            for field_name in &alter.drop_fields {
                warnings.push(format!(
                    "Dropping column '{}' from table '{}' - data in this column will be lost",
                    field_name, alter.table_name
                ));
            }

            // Warn about column type changes
            for field in &alter.alter_fields {
                if let Some(_new_type) = &field.new_type
                    && field.old_type.is_some()
                {
                    warnings.push(format!(
                            "Changing column '{}' type in table '{}' - reverse migration may fail if data is incompatible",
                            field.name, alter.table_name
                        ));
                }
                // SQLite cannot alter a column's nullability or default.
                if field.new_nullable.is_some()
                    || field.new_default.is_some()
                    || field.old_default.is_some()
                {
                    warnings.push(format!(
                        "Changing the nullability or default of column '{}' in table '{}' \
                         requires a table rebuild - SQLite cannot alter a column, so it is \
                         not applied",
                        field.name, alter.table_name
                    ));
                }
            }

            // As on PostgreSQL, a required column is added to an empty
            // table and refused on one with rows.
            for field in alter.add_fields.iter().filter(|f| {
                !f.nullable && !f.is_primary_key && f.default.is_none() && f.generated.is_none()
            }) {
                warnings.push(format!(
                    "Adding column '{}' to table '{}' fails if the table has rows: it is NOT \
                     NULL and has no default. Give the field a `@default(...)` or make it \
                     optional (`Type?`)",
                    field.column_name, alter.table_name
                ));
            }

            for field in alter.add_fields.iter().filter(|f| {
                f.generated.is_none() && f.default.as_deref().is_some_and(|d| !is_constant(d))
            }) {
                warnings.push(format!(
                    "Adding column '{}' to table '{}' fails if the table has rows: SQLite \
                     does not compute a default for them. Add it optional (`Type?`) and \
                     without the default, and fill it in, or give it a constant default",
                    field.column_name, alter.table_name
                ));
            }

            // SQLite cannot ADD CONSTRAINT to an existing table, so adding a
            // foreign key requires a table rebuild; only warn.
            for fk in &alter.add_foreign_keys {
                warnings.push(format!(
                    "Adding foreign key '{}' to table '{}' requires a table rebuild - \
                     SQLite cannot add constraints to an existing table",
                    fk.constraint_name, alter.table_name
                ));
            }
            for rename in &alter.rename_foreign_keys {
                warnings.push(format!(
                    "Renaming foreign key '{}' of table '{}' to '{}' requires a table rebuild - \
                     SQLite cannot alter the constraints of an existing table",
                    rename.old.constraint_name, alter.table_name, rename.new.constraint_name
                ));
            }
            if alter.primary_key.is_some() {
                warnings.push(format!(
                    "Changing the primary key of table '{}' requires a table rebuild - SQLite \
                     cannot alter the constraints of an existing table, so it is not applied",
                    alter.table_name
                ));
            }

            for step in self.alter_table_steps(alter) {
                down.record(&step);
                up.push(step.up);
            }
        }

        // Create indexes
        for index in &diff.create_indexes {
            up.push(self.create_index(index));
            down.undo(self.drop_index(&index.name));
        }

        // Drop indexes
        for index in &diff.drop_indexes {
            up.push(self.drop_index(&index.name));
            down.undo(self.create_index(index));
        }

        // Create views (after tables they depend on)
        for view in &diff.create_views {
            up.push(self.create_view(view));
            down.undo(self.drop_view(&view.view_name));
        }

        // Drop views
        for name in &diff.drop_views {
            let stmt = self.drop_view(name);
            down.irreversible(&stmt);
            up.push(stmt);
        }

        // Alter views (drop and recreate)
        for view in &diff.alter_views {
            let drop = self.drop_view(&view.view_name);
            down.irreversible(&drop);
            up.push(drop);
            up.push(self.create_view(view));
        }

        // Procedure changes
        if let Some(proc_diff) = &diff.procedures {
            let generator = ProcedureSqlGenerator::new(ProcedureDbType::SQLite);
            let proc_sql = generator.generate_migration(proc_diff);
            record_procedures(proc_diff, &proc_sql.up, &proc_sql.down, &mut down);
            if !proc_sql.up.is_empty() {
                up.push(proc_sql.up);
            }
        }

        let (down, irreversible) = down.finish("\n\n");
        MigrationSql {
            up: up.join("\n\n"),
            down,
            warnings,
            irreversible,
        }
    }

    /// Generate CREATE TABLE statement.
    fn create_table(&self, model: &ModelDiff) -> String {
        let mut columns = Vec::new();

        for field in &model.fields {
            if field.vector.is_some() {
                continue; // Vector fields live in a companion virtual table.
            }
            columns.push(self.column_definition(field));
        }

        // SQLite handles primary key in column definition for INTEGER PRIMARY KEY
        let has_integer_pk = model
            .fields
            .iter()
            .any(|f| f.is_primary_key && f.sql_type == "INTEGER" && f.is_auto_increment);

        // Add primary key constraint only if not using INTEGER PRIMARY KEY
        if !model.primary_key.is_empty() && !has_integer_pk {
            let pk_cols: Vec<String> = model
                .primary_key
                .iter()
                .map(|c| format!("\"{}\"", c))
                .collect();
            columns.push(format!("PRIMARY KEY ({})", pk_cols.join(", ")));
        }

        // Add unique constraints
        for uc in &model.unique_constraints {
            let cols: Vec<String> = uc.columns.iter().map(|c| format!("\"{}\"", c)).collect();
            let constraint = if let Some(name) = &uc.name {
                format!("CONSTRAINT \"{}\" UNIQUE ({})", name, cols.join(", "))
            } else {
                format!("UNIQUE ({})", cols.join(", "))
            };
            columns.push(constraint);
        }

        // Add foreign key constraints (SQLite supports inline FK in CREATE TABLE)
        for fk in &model.foreign_keys {
            let cols: Vec<String> = fk.columns.iter().map(|c| format!("\"{}\"", c)).collect();
            let ref_cols: Vec<String> = fk
                .referenced_columns
                .iter()
                .map(|c| format!("\"{}\"", c))
                .collect();
            let mut clause = format!(
                "CONSTRAINT \"{}\" FOREIGN KEY ({}) REFERENCES \"{}\" ({})",
                fk.constraint_name,
                cols.join(", "),
                fk.referenced_table,
                ref_cols.join(", ")
            );
            if let Some(action) = &fk.on_delete {
                clause.push_str(&format!(" ON DELETE {}", action));
            }
            if let Some(action) = &fk.on_update {
                clause.push_str(&format!(" ON UPDATE {}", action));
            }
            columns.push(clause);
        }

        format!(
            "CREATE TABLE \"{}\" (\n    {}\n);",
            model.table_name,
            columns.join(",\n    ")
        )
    }

    /// Generate column definition for SQLite.
    fn column_definition(&self, field: &FieldDiff) -> String {
        let mut parts = vec![format!("\"{}\"", field.column_name)];

        // SQLite type mapping (enums are always TEXT in SQLite, ignore enum_name)
        let sql_type = match field.sql_type.as_str() {
            "INTEGER" if field.is_primary_key && field.is_auto_increment => {
                // INTEGER PRIMARY KEY is auto-increment in SQLite
                parts.push("INTEGER PRIMARY KEY".to_string());
                return parts.join(" ");
            }
            other => sqlite_column_type(other),
        };

        // SQLite generated columns: GENERATED ALWAYS AS (<expr>) STORED|VIRTUAL
        if let Some(generated_col) = &field.generated {
            let keyword = if generated_col.stored {
                "STORED"
            } else {
                "VIRTUAL"
            };
            return format!(
                "\"{}\" {} GENERATED ALWAYS AS ({}) {}",
                field.column_name, sql_type, generated_col.expression, keyword
            );
        }

        parts.push(sql_type);

        if !field.nullable && !field.is_primary_key {
            parts.push("NOT NULL".to_string());
        }

        if field.is_unique && !field.is_primary_key {
            parts.push("UNIQUE".to_string());
        }

        if let Some(default) = &field.default {
            // SQLite uses 1/0 for booleans. Defaults arrive rendered ANSI-style
            // (bare TRUE/FALSE for booleans, single-quoted for strings), so
            // rewrite only an exact TRUE/FALSE token — a substring replace
            // would corrupt string defaults like 'TRUE NORTH'.
            let trimmed = default.trim();
            let sqlite_default = if trimmed == "TRUE" {
                "1"
            } else if trimmed == "FALSE" {
                "0"
            } else if trimmed == "gen_random_uuid()" {
                // SQLite has no UUID function: 16 random bytes as hex.
                "(lower(hex(randomblob(16))))"
            } else {
                default.as_str()
            };
            parts.push(format!("DEFAULT {}", sqlite_default));
        }

        parts.join(" ")
    }

    /// Generate DROP TABLE statement.
    fn drop_table(&self, name: &str) -> String {
        format!("DROP TABLE IF EXISTS \"{}\";", name)
    }

    /// Generate ALTER TABLE statements.
    ///
    /// SQLite supports only a subset of ALTER TABLE operations:
    /// - ADD COLUMN is native (the column definition is built exactly like in
    ///   CREATE TABLE, including defaults).
    /// - DROP COLUMN is native since SQLite 3.35 (generate() still emits the
    ///   data-loss warning).
    ///
    /// Everything else requires a table rebuild (create new table, copy data,
    /// drop old, rename) and is intentionally not emitted here:
    /// - column type/nullability/default changes (generate() warns on type
    ///   changes),
    /// - adding or dropping foreign keys (SQLite has no ADD/DROP CONSTRAINT;
    ///   generate() warns on FK additions).
    ///
    /// Each statement comes with its inverse. An added column is undone by
    /// `DROP COLUMN` (SQLite 3.35+), except a PRIMARY KEY column, which
    /// SQLite refuses to drop. SQLite refuses `ADD COLUMN ... UNIQUE` too: a
    /// unique column is added plain, then given a unique index.
    fn alter_table_steps(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let table = &alter.table_name;
        let mut stmts = Vec::new();

        // Add columns
        for field in &alter.add_fields {
            let add = format!(
                "ALTER TABLE \"{}\" ADD COLUMN {};",
                table,
                self.column_definition(&FieldDiff {
                    is_unique: false,
                    ..field.clone()
                })
            );
            if field.is_primary_key {
                stmts.push(Paired::irreversible(add));
            } else {
                stmts.push(Paired::reversible(
                    add,
                    format!(
                        "ALTER TABLE \"{}\" DROP COLUMN \"{}\";",
                        table, field.column_name
                    ),
                ));
            }
            if field.is_unique {
                // Named as the differ names a field's `@unique`.
                let column = &field.column_name;
                let name = crate::diff::pg_object_name(table, Some(column), "key");
                let mut index = IndexDiff::new(name, table, vec![column.clone()]);
                index.unique = true;
                stmts.push(Paired::reversible(
                    self.create_index(&index),
                    self.drop_index(&index.name),
                ));
            }
        }

        // Drop indexes, and the old form of those that change, before the
        // columns: SQLite refuses to drop a column one still covers.
        let replaced = || alter.change_indexes.iter().chain(&alter.rename_indexes);
        for index in alter.drop_indexes.iter().chain(replaced().map(|c| &c.old)) {
            stmts.push(Paired::reversible(
                self.drop_index(&index.name),
                self.create_index(index),
            ));
        }

        // Drop columns (native since SQLite 3.35)
        for name in &alter.drop_fields {
            stmts.push(Paired::irreversible(format!(
                "ALTER TABLE \"{}\" DROP COLUMN \"{}\";",
                table, name
            )));
        }

        // Indexes: added ones are dropped by the down, dropped ones
        // recreated from their definition; changed and renamed ones are
        // recreated.
        for index in &alter.add_indexes {
            stmts.push(Paired::reversible(
                self.create_index(index),
                self.drop_index(&index.name),
            ));
        }
        for change in replaced() {
            stmts.push(Paired::reversible(
                self.create_index(&change.new),
                self.drop_index(&change.new.name),
            ));
        }

        stmts
    }

    /// Quote a SQL identifier, doubling embedded double quotes.
    /// Mirrors prax-sqlite::vector::quote_ident (duplicated here to avoid
    /// a circular dependency between prax-migrate and prax-sqlite).
    fn quote_ident(name: &str) -> String {
        format!("\"{}\"", name.replace('"', "\"\""))
    }

    /// Name of the vector virtual table for one vector field. Mirrors
    /// `prax_sqlite::vector::vector_table_name` (duplicated to avoid a
    /// dependency from prax-migrate on prax-sqlite).
    fn vector_table_name(table: &str, column: &str) -> String {
        format!("{table}_{column}_vectors")
    }

    /// Generate one `CREATE VIRTUAL TABLE ... USING vector(...)` per vector
    /// field of the model (sqlite-vector-rs stores one vector per row). Each
    /// vector row's `rowid` is the owning row's integer primary key.
    fn create_vector_virtual_tables(&self, model: &ModelDiff) -> Vec<String> {
        model
            .fields
            .iter()
            .filter_map(|f| f.vector.as_ref().map(|v| (f, v)))
            .map(|(f, v)| {
                let mode = match v.index {
                    Some(k) => k.as_sql(),
                    None => "exact",
                };
                format!(
                    "CREATE VIRTUAL TABLE {} USING vector(dim={}, type={}, metric={}, mode={});",
                    Self::quote_ident(&Self::vector_table_name(&model.table_name, &f.column_name)),
                    v.dimensions,
                    v.element_type.as_sql(),
                    v.metric.as_sql(),
                    mode
                )
            })
            .collect()
    }

    /// Generate a DROP for each vector virtual table of the model.
    fn drop_vector_virtual_tables(&self, model: &ModelDiff) -> Vec<String> {
        model
            .fields
            .iter()
            .filter(|f| f.vector.is_some())
            .map(|f| {
                format!(
                    "DROP TABLE IF EXISTS {};",
                    Self::quote_ident(&Self::vector_table_name(&model.table_name, &f.column_name))
                )
            })
            .collect()
    }

    /// Generate CREATE INDEX statement.
    fn create_index(&self, index: &IndexDiff) -> String {
        let unique = if index.unique { "UNIQUE " } else { "" };

        let cols: Vec<String> = index
            .columns
            .iter()
            .zip(index.column_orders())
            .map(|(c, order)| format!("\"{c}\"{}", desc_suffix(order)))
            .collect();
        format!(
            "CREATE {}INDEX \"{}\" ON \"{}\"({});",
            unique,
            index.name,
            index.table_name,
            cols.join(", ")
        )
    }

    /// Generate DROP INDEX statement.
    fn drop_index(&self, name: &str) -> String {
        format!("DROP INDEX IF EXISTS \"{}\";", name)
    }

    /// Generate CREATE VIEW statement.
    fn create_view(&self, view: &ViewDiff) -> String {
        // SQLite doesn't support materialized views
        // but we can create a regular view
        format!(
            "CREATE VIEW IF NOT EXISTS \"{}\" AS\n{}",
            view.view_name,
            terminated(&view.sql_query)
        )
    }

    /// Generate DROP VIEW statement.
    fn drop_view(&self, name: &str) -> String {
        format!("DROP VIEW IF EXISTS \"{}\";", name)
    }
}

/// SQL generator for Microsoft SQL Server.
pub struct MssqlGenerator;

impl SupportsGeneratedColumns for MssqlGenerator {}

impl MssqlGenerator {
    /// Generate SQL for a schema diff.
    ///
    /// `down` undoes every statement of `up` in exact reverse order, or is
    /// empty when any `up` statement has no safe inverse (see
    /// [`MigrationSql::irreversible`]). Column alters are irreversible here:
    /// `ALTER COLUMN` reissues the type, and old defaults live in
    /// server-named constraints.
    pub fn generate(&self, diff: &SchemaDiff) -> MigrationSql {
        let mut up = Vec::new();
        let mut down = DownPlan::default();
        let mut warnings = Vec::new();

        let mut tables: Vec<Paired> = Vec::new();

        // Foreign keys dropped, first: the index, key or table one
        // references may be dropped below.
        for alter in &diff.alter_models {
            tables.extend(self.drop_foreign_key_steps(alter));
        }

        // Create models in FK-dependency order (referenced tables first),
        // without their foreign keys: those are added last, as one may
        // reference a unique index created below.
        let created = diff.ordered_create_models();
        for model in &created {
            tables.push(Paired::reversible(
                self.create_table(model),
                self.drop_table(&model.table_name),
            ));
        }

        // Drop models
        for name in &diff.drop_models {
            tables.push(Paired::irreversible(self.drop_table(name)));
            warnings.push(format!(
                "Dropping table '{}' - all data will be lost and cannot be recovered",
                name
            ));
        }

        // Alter models
        for alter in &diff.alter_models {
            // Warn about dropped columns
            for field_name in &alter.drop_fields {
                warnings.push(format!(
                    "Dropping column '{}' from table '{}' - data in this column will be lost",
                    field_name, alter.table_name
                ));
            }

            // Warn about column type changes
            for field in &alter.alter_fields {
                if let Some(_new_type) = &field.new_type
                    && field.old_type.is_some()
                {
                    warnings.push(format!(
                            "Changing column '{}' type in table '{}' - reverse migration may fail if data is incompatible",
                            field.name, alter.table_name
                        ));
                }
            }

            tables.extend(self.alter_table_steps(alter));
        }

        // Create indexes
        for index in &diff.create_indexes {
            tables.push(Paired::reversible(
                self.create_index(index),
                self.drop_index(&index.name, &index.table_name),
            ));
        }

        // Drop indexes
        for index in &diff.drop_indexes {
            tables.push(Paired::reversible(
                self.drop_index_of(index),
                self.create_index_of(index),
            ));
        }

        // Add foreign keys, once every column and index they reference
        // exists: the altered tables', then the new tables'.
        for alter in &diff.alter_models {
            tables.extend(self.add_foreign_key_steps(alter));
        }
        for model in &created {
            for fk in &model.foreign_keys {
                tables.push(Paired::reversible(
                    self.add_foreign_key(&model.table_name, fk),
                    self.drop_foreign_key(&model.table_name, &fk.constraint_name),
                ));
            }
        }

        // What is dropped to change a column or to be added again (an
        // index, a default, a foreign key, which may be of another table)
        // is not lost when a later statement fails: all the changes of
        // tables are done, or none.
        let is_undone = |statements: &[&str]| {
            let takes_away = diff.alter_models.iter().any(takes_something_away);
            takes_away && (statements.len() > 1 || statements.iter().any(|s| s.contains(";\n")))
        };
        let statements: Vec<&str> = tables.iter().map(|step| step.up.as_str()).collect();
        if is_undone(&statements) {
            up.push(mssql_transaction(&statements));
        } else {
            up.extend(statements.into_iter().map(str::to_string));
        }
        let inverses: Option<Vec<&str>> = tables
            .iter()
            .rev()
            .map(|step| step.down.as_deref())
            .collect();
        match inverses {
            Some(inverses) if is_undone(&inverses) => down.undo(mssql_transaction(&inverses)),
            _ => tables.iter().for_each(|step| down.record(step)),
        }

        // Create views (after tables they depend on)
        for view in &diff.create_views {
            up.push(self.create_view(view));
            down.undo(self.drop_view(&view.view_name, view.is_materialized));
        }

        // Drop views
        for name in &diff.drop_views {
            let stmt = self.drop_view(name, false);
            down.irreversible(&stmt);
            up.push(stmt);
        }

        // Alter views (drop and recreate)
        for view in &diff.alter_views {
            let drop = self.drop_view(&view.view_name, view.is_materialized);
            down.irreversible(&drop);
            up.push(drop);
            up.push(self.create_view(view));
        }

        // Procedure changes
        if let Some(proc_diff) = &diff.procedures {
            let generator = ProcedureSqlGenerator::new(ProcedureDbType::MSSQL);
            let proc_sql = generator.generate_migration(proc_diff);
            record_procedures(proc_diff, &proc_sql.up, &proc_sql.down, &mut down);
            if !proc_sql.up.is_empty() {
                up.push(proc_sql.up);
            }
        }

        let (down, irreversible) = down.finish("\n\nGO\n\n");
        MigrationSql {
            up: up.join("\n\nGO\n\n"),
            down,
            warnings,
            irreversible,
        }
    }

    /// Generate CREATE TABLE statement, without the foreign keys (see
    /// [`Self::generate`]).
    fn create_table(&self, model: &ModelDiff) -> String {
        let mut columns = Vec::new();

        let keys = mssql_key_columns(
            model.unique_constraints.iter().map(|u| &u.columns),
            &model.indexes,
            Some(&model.primary_key),
            &model.foreign_keys,
        );
        for field in &model.fields {
            columns.push(self.column_definition(&model.table_name, field, &keys));
        }

        // Add primary key constraint
        if !model.primary_key.is_empty() {
            let pk_cols: Vec<String> = model
                .primary_key
                .iter()
                .map(|c| format!("[{}]", c))
                .collect();
            columns.push(format!(
                "CONSTRAINT [PK_{}] PRIMARY KEY ({})",
                model.table_name,
                pk_cols.join(", ")
            ));
        }

        // Add unique constraints
        for uc in &model.unique_constraints {
            let cols: Vec<String> = uc.columns.iter().map(|c| format!("[{}]", c)).collect();
            let name = uc
                .name
                .clone()
                .unwrap_or_else(|| format!("UQ_{}_{}", model.table_name, uc.columns.join("_")));
            columns.push(format!(
                "CONSTRAINT [{}] UNIQUE ({})",
                name,
                cols.join(", ")
            ));
        }

        format!(
            "CREATE TABLE [{}] (\n    {}\n);",
            model.table_name,
            columns.join(",\n    ")
        )
    }

    /// The name of the UNIQUE constraint a column's definition carries: the
    /// one every backend gives it, so it can be dropped by name.
    fn unique_name(table: &str, column: &str) -> String {
        crate::diff::pg_object_name(table, Some(column), "key")
    }

    /// Generate column definition for MSSQL, of a column of `table` whose
    /// `keys` are the columns in a key or index.
    fn column_definition(&self, table: &str, field: &FieldDiff, keys: &HashSet<&str>) -> String {
        let unique = (field.is_unique && !field.is_primary_key).then(|| {
            let name = Self::unique_name(table, &field.column_name);
            format!("CONSTRAINT [{name}] UNIQUE")
        });
        // MSSQL computed columns: `[col] AS (<expr>) [PERSISTED]`. The type is
        // omitted — MSSQL infers it from the expression.
        if let Some(generated_col) = &field.generated {
            let mut column = format!("[{}] AS ({})", field.column_name, generated_col.expression);
            if generated_col.stored {
                column.push_str(" PERSISTED");
            }
            if let Some(unique) = unique {
                column.push(' ');
                column.push_str(&unique);
            }
            return column;
        }

        let mut parts = vec![format!("[{}]", field.column_name)];

        let is_key =
            field.is_unique || field.is_primary_key || keys.contains(field.column_name.as_str());
        parts.push(mssql_column_type(&field.sql_type, is_key));

        if field.is_auto_increment {
            parts.push("IDENTITY(1,1)".to_string());
        }

        if !field.nullable && !field.is_primary_key {
            parts.push("NOT NULL".to_string());
        }

        if let Some(default) = &field.default {
            parts.push(format!("DEFAULT {}", mssql_default(default)));
        }
        parts.extend(unique);

        parts.join(" ")
    }

    /// Generate DROP TABLE statement.
    fn drop_table(&self, name: &str) -> String {
        format!("DROP TABLE IF EXISTS [{}];", name)
    }

    /// Generate ALTER TABLE statements, each with its inverse.
    ///
    /// T-SQL refuses to drop a column with a DEFAULT or UNIQUE constraint, so
    /// those are dropped before it, here and where the down drops an added
    /// column. One added to the primary key has no inverse, nor do column
    /// alters (see [`Self::generate`]).
    fn alter_table_steps(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let table = &alter.table_name;
        let mut stmts = Vec::new();
        // A primary key that changes: the old one (whatever the server
        // named it) dropped first, added back by the down as `PK_<table>`
        // unless one of its columns is dropped; the new one added as
        // `PK_<table>` once its columns exist.
        let add_key = |key: &crate::diff::PrimaryKeyDiff| {
            let columns: Vec<String> = key.columns.iter().map(|c| format!("[{c}]")).collect();
            format!(
                "ALTER TABLE [{table}] ADD CONSTRAINT [PK_{table}] PRIMARY KEY ({});",
                columns.join(", ")
            )
        };
        let key_change = alter.primary_key.as_ref().filter(|c| !c.is_rename());
        if let Some(old) = key_change.and_then(|c| c.old.as_ref()) {
            let literal = |text: &str| text.replace('\'', "''");
            let drop = format!(
                "DECLARE @prax_drop_pk nvarchar(max) = (SELECT N'ALTER TABLE {b} DROP \
                 CONSTRAINT ' + QUOTENAME(name) FROM sys.key_constraints WHERE type = 'PK' AND \
                 parent_object_id = OBJECT_ID(N'{b}')); IF @prax_drop_pk IS NOT NULL EXEC \
                 sp_executesql @prax_drop_pk;",
                b = literal(&format!("[{}]", table.replace(']', "]]"))),
            );
            stmts.push(
                if old.columns.iter().any(|c| alter.drop_fields.contains(c)) {
                    Paired::irreversible(drop)
                } else {
                    Paired::reversible(drop, add_key(old))
                },
            );
        }

        let keys = mssql_key_columns(
            std::iter::empty(),
            alter
                .add_indexes
                .iter()
                .chain(alter.change_indexes.iter().map(|c| &c.new)),
            alter
                .primary_key
                .as_ref()
                .and_then(|c| c.new.as_ref())
                .map(|k| &k.columns),
            &alter.add_foreign_keys,
        );

        // Add columns, a computed one once those it reads are as they will be.
        let (computed, plain): (Vec<_>, Vec<_>) =
            alter.add_fields.iter().partition(|f| f.generated.is_some());
        let adds_plain = !plain.is_empty();
        let add_column = |field: &FieldDiff| {
            let mut add = format!(
                "ALTER TABLE [{}] ADD {};",
                table,
                self.column_definition(table, field, &keys)
            );
            // SQL Server looks for the columns it reads before the batch
            // runs, which may be the one that adds them.
            if field.generated.is_some() && adds_plain {
                add = format!("EXEC(N'{}');", add.replace('\'', "''"));
            }
            if field.is_primary_key {
                return Paired::irreversible(add);
            }
            let column = &field.column_name;
            let mut drops = Vec::new();
            if field.is_unique {
                let name = Self::unique_name(table, column);
                drops.push(format!("ALTER TABLE [{table}] DROP CONSTRAINT [{name}];"));
            }
            if field.default.is_some() {
                drops.push(mssql_drop_default(table, column));
            }
            drops.push(format!("ALTER TABLE [{table}] DROP COLUMN [{column}];"));
            Paired::reversible(add, drops.join("\n"))
        };
        stmts.extend(plain.into_iter().map(add_column));

        // Drop indexes, and the old form of those that change, before the
        // columns: T-SQL refuses to drop a column one still covers, and most
        // changes of it.
        let changed = alter.change_indexes.iter().map(|c| &c.old);
        for index in alter.drop_indexes.iter().chain(changed) {
            stmts.push(Paired::reversible(
                self.drop_index_of(index),
                self.create_index_of(index),
            ));
        }

        // Drop columns, each after its default constraint, if it has one (the
        // diff does not say). That step has no inverse of its own: the
        // dropped column makes the whole migration irreversible.
        for name in &alter.drop_fields {
            stmts.push(Paired::reversible(
                mssql_drop_default(table, name),
                String::new(),
            ));
            stmts.push(Paired::irreversible(format!(
                "ALTER TABLE [{}] DROP COLUMN [{}];",
                table, name
            )));
        }

        // Alter columns
        for field in &alter.alter_fields {
            stmts.extend(
                self.alter_column(table, field, keys.contains(field.column_name.as_str()))
                    .into_iter()
                    .map(Paired::irreversible),
            );
        }

        stmts.extend(computed.into_iter().map(add_column));

        if let Some(new) = key_change.and_then(|c| c.new.as_ref()) {
            stmts.push(Paired::reversible(
                add_key(new),
                format!("ALTER TABLE [{table}] DROP CONSTRAINT [PK_{table}];"),
            ));
        }

        // Indexes: added ones are dropped by the down, changed ones are
        // recreated. A renamed one is renamed in place: a unique one a
        // foreign key references cannot be dropped.
        for index in &alter.add_indexes {
            stmts.push(Paired::reversible(
                self.create_index_of(index),
                self.drop_index_of(index),
            ));
        }
        for change in &alter.change_indexes {
            stmts.push(Paired::reversible(
                self.create_index_of(&change.new),
                self.drop_index_of(&change.new),
            ));
        }
        stmts.extend(rename_steps(
            alter
                .rename_indexes
                .iter()
                .map(|r| (table.as_str(), r.old.name.clone(), r.new.name.clone())),
            mssql_rename_index,
        ));

        stmts
    }

    /// Add foreign key `fk` to `table`.
    fn add_foreign_key(&self, table: &str, fk: &ForeignKeyDiff) -> String {
        let quoted = |columns: &[String]| {
            let columns: Vec<String> = columns.iter().map(|c| format!("[{c}]")).collect();
            columns.join(", ")
        };
        let mut clause = format!(
            "ALTER TABLE [{}] ADD CONSTRAINT [{}] FOREIGN KEY ({}) REFERENCES [{}] ({})",
            table,
            fk.constraint_name,
            quoted(&fk.columns),
            fk.referenced_table,
            quoted(&fk.referenced_columns)
        );
        if let Some(action) = &fk.on_delete {
            clause.push_str(&format!(" ON DELETE {action}"));
        }
        if let Some(action) = &fk.on_update {
            clause.push_str(&format!(" ON UPDATE {action}"));
        }
        clause.push(';');
        clause
    }

    /// Drop foreign key `name` of `table`.
    fn drop_foreign_key(&self, table: &str, name: &str) -> String {
        format!("ALTER TABLE [{table}] DROP CONSTRAINT [{name}];")
    }

    /// Drop the foreign keys `alter` drops, and the old form of those it
    /// renames. Added back by the down, unless one of its columns is
    /// dropped too.
    fn drop_foreign_key_steps(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let table = &alter.table_name;
        let renamed = alter.rename_foreign_keys.iter().map(|rename| &rename.old);
        alter
            .drop_foreign_keys
            .iter()
            .chain(renamed)
            .map(|fk| {
                let drop = self.drop_foreign_key(table, &fk.constraint_name);
                if foreign_key_columns_kept(fk, alter) {
                    Paired::reversible(drop, self.add_foreign_key(table, fk))
                } else {
                    Paired::irreversible(drop)
                }
            })
            .collect()
    }

    /// Add the new form of the foreign keys `alter` renames, and the ones
    /// it adds.
    fn add_foreign_key_steps(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let table = &alter.table_name;
        let renamed = alter.rename_foreign_keys.iter().map(|rename| &rename.new);
        renamed
            .chain(&alter.add_foreign_keys)
            .map(|fk| {
                Paired::reversible(
                    self.add_foreign_key(table, fk),
                    self.drop_foreign_key(table, &fk.constraint_name),
                )
            })
            .collect()
    }

    /// Generate ALTER COLUMN statements.
    ///
    /// T-SQL ALTER COLUMN requires the column type (and has no standalone
    /// SET/DROP NOT NULL), so nullability changes are emitted as ALTER COLUMN
    /// with the full type plus NULL/NOT NULL. The type comes from `new_type`,
    /// falling back to `old_type` when the type itself is unchanged; when
    /// neither is known a comment noting the limitation is emitted instead.
    /// An omitted NULL/NOT NULL clause relaxes the column to nullable, so an
    /// unchanged nullability falls back to `old_nullable` (always populated
    /// by the differ) to keep a NOT NULL column NOT NULL on a pure type
    /// change.
    ///
    /// Defaults are separate named constraints in MSSQL. Create-table
    /// defaults are server-named, so a changed or removed default first
    /// drops the column's default constraint found in
    /// `sys.default_constraints`; a new default is then added as CONSTRAINT
    /// [DF_<table>_<column>] (mirroring the PK_/UQ_ naming used by
    /// create_table).
    fn alter_column(&self, table: &str, field: &FieldAlterDiff, is_key: bool) -> Vec<String> {
        let mut stmts = Vec::new();

        // A changed or removed default: drop the old default constraint
        // (whatever the server named it), then add the new one, if any. The
        // old one goes first: the type cannot change under it.
        if field.new_default.is_some() || field.old_default.is_some() {
            stmts.push(mssql_drop_default(table, &field.column_name));
        }

        if field.new_type.is_some() || field.new_nullable.is_some() {
            if let Some(sql_type) = field.new_type.as_ref().or(field.old_type.as_ref()) {
                // Nullability unchanged: reissue the old nullability so
                // omission does not relax the column to nullable.
                let nullability = match field.new_nullable.or(field.old_nullable) {
                    Some(false) => " NOT NULL",
                    Some(true) => " NULL",
                    None => "",
                };
                stmts.push(format!(
                    "ALTER TABLE [{}] ALTER COLUMN [{}] {}{};",
                    table,
                    field.column_name,
                    mssql_column_type(sql_type, is_key),
                    nullability
                ));
            } else {
                stmts.push(format!(
                    "-- Column [{}] on table [{}] was not altered: column type unknown, \
                     and T-SQL ALTER COLUMN requires the column type",
                    field.column_name, table
                ));
            }
        }

        if let Some(new_default) = &field.new_default {
            stmts.push(format!(
                "ALTER TABLE [{}] ADD CONSTRAINT [DF_{}_{}] DEFAULT {} FOR [{}];",
                table,
                table,
                field.column_name,
                mssql_default(new_default),
                field.column_name
            ));
        }

        stmts
    }

    /// Generate CREATE INDEX statement.
    fn create_index(&self, index: &IndexDiff) -> String {
        let unique = if index.unique { "UNIQUE " } else { "" };

        let cols: Vec<String> = index
            .columns
            .iter()
            .zip(index.column_orders())
            .map(|(c, order)| format!("[{c}]{}", desc_suffix(order)))
            .collect();
        format!(
            "CREATE {}INDEX [{}] ON [{}]({});",
            unique,
            index.name,
            index.table_name,
            cols.join(", ")
        )
    }

    /// Create `index`: a UNIQUE constraint's (see
    /// [`IndexDiff::constraint`]) as the constraint, as CREATE TABLE does.
    fn create_index_of(&self, index: &IndexDiff) -> String {
        if !(index.constraint && index.fits_a_constraint()) {
            return self.create_index(index);
        }
        let cols: Vec<String> = index.columns.iter().map(|c| format!("[{c}]")).collect();
        format!(
            "ALTER TABLE [{}] ADD CONSTRAINT [{}] UNIQUE ({});",
            index.table_name,
            index.name,
            cols.join(", ")
        )
    }

    /// Drop `index`: one that can be a UNIQUE constraint's both ways, as
    /// DROP INDEX fails on a constraint's index and which one it is depends
    /// on whether the table was created or altered with it.
    fn drop_index_of(&self, index: &IndexDiff) -> String {
        if !(index.constraint || index.fits_a_constraint()) {
            return self.drop_index(&index.name, &index.table_name);
        }
        format!(
            "ALTER TABLE [{table}] DROP CONSTRAINT IF EXISTS [{name}];\n\
             DROP INDEX IF EXISTS [{name}] ON [{table}];",
            table = index.table_name,
            name = index.name
        )
    }

    /// Generate DROP INDEX statement.
    fn drop_index(&self, name: &str, table: &str) -> String {
        format!("DROP INDEX [{}] ON [{}];", name, table)
    }

    /// Generate CREATE VIEW statement.
    ///
    /// MSSQL supports indexed views (similar to materialized views) with:
    /// - SCHEMABINDING option
    /// - Unique clustered index on the view
    fn create_view(&self, view: &ViewDiff) -> String {
        if view.is_materialized {
            // Create an indexed view (MSSQL's equivalent of materialized views)
            // Note: This requires additional setup like creating a clustered index
            format!(
                "CREATE VIEW [{}] WITH SCHEMABINDING AS\n{}\n\n-- Create unique clustered index for indexed view\n-- CREATE UNIQUE CLUSTERED INDEX [IX_{}_Clustered] ON [{}] ([id]);",
                view.view_name,
                terminated(&view.sql_query),
                view.view_name,
                view.view_name
            )
        } else {
            format!(
                "CREATE OR ALTER VIEW [{}] AS\n{}",
                view.view_name,
                terminated(&view.sql_query)
            )
        }
    }

    /// Generate DROP VIEW statement.
    fn drop_view(&self, name: &str, _is_materialized: bool) -> String {
        // MSSQL uses the same syntax for regular and indexed views
        format!("DROP VIEW IF EXISTS [{}];", name)
    }

    /// Generate sp_refreshview for refreshing view metadata.
    #[allow(dead_code)]
    fn refresh_view(&self, name: &str) -> String {
        format!("EXEC sp_refreshview N'{}';", name)
    }
}

/// SQL generator for DuckDB.
pub struct DuckDbSqlGenerator;

impl SupportsGeneratedColumns for DuckDbSqlGenerator {}

impl DuckDbSqlGenerator {
    /// Generate SQL for a schema diff.
    ///
    /// `down` undoes every statement of `up` in exact reverse order, or is
    /// empty when any `up` statement has no safe inverse (see
    /// [`MigrationSql::irreversible`]).
    pub fn generate(&self, diff: &SchemaDiff) -> MigrationSql {
        let mut up = Vec::new();
        let mut down = DownPlan::default();
        let mut warnings = Vec::new();

        // Install and load extensions first
        for ext in &diff.create_extensions {
            up.push(self.install_extension(&ext.name));
            down.undo(format!(
                "-- Extension {} cannot be uninstalled (DuckDB limitation)",
                ext.name
            ));
        }

        // Drop extensions (best-effort comment)
        for name in &diff.drop_extensions {
            let stmt = self.drop_extension(name);
            down.irreversible(&stmt);
            up.push(stmt);
        }

        // Create enums (they might be used in tables)
        for enum_diff in &diff.create_enums {
            up.push(self.create_enum(enum_diff));
            down.undo(self.drop_enum(&enum_diff.name));
        }

        // Drop enums: their values are gone.
        for name in &diff.drop_enums {
            let stmt = self.drop_enum(name);
            down.irreversible(&stmt);
            up.push(stmt);
        }

        // Alter enums
        for alter in &diff.alter_enums {
            for stmt in self.alter_enum(alter) {
                down.irreversible(&stmt);
                up.push(stmt);
            }
        }

        // Create models in FK-dependency order (referenced tables first).
        for model in diff.ordered_create_models() {
            up.push(self.create_table(model));
            down.undo(self.drop_table(&model.table_name));
        }

        // Drop models
        for name in &diff.drop_models {
            let stmt = self.drop_table(name);
            down.irreversible(&stmt);
            up.push(stmt);
            warnings.push(format!(
                "Dropping table '{}' - all data will be lost and cannot be recovered",
                name
            ));
        }

        // Alter models
        for alter in &diff.alter_models {
            // Warn about dropped columns
            for field_name in &alter.drop_fields {
                warnings.push(format!(
                    "Dropping column '{}' from table '{}' - data in this column will be lost",
                    field_name, alter.table_name
                ));
            }

            // Warn about column type changes
            for field in &alter.alter_fields {
                if field.new_type.is_some() && field.old_type.is_some() {
                    warnings.push(format!(
                        "Changing column '{}' type in table '{}' - reverse migration may fail if data is incompatible",
                        field.name, alter.table_name
                    ));
                }
            }

            for step in self.alter_table_steps(alter) {
                down.record(&step);
                up.push(step.up);
            }
        }

        // DuckDB cannot change a table's primary key.
        for alter in &diff.alter_models {
            if alter.primary_key.is_some() {
                warnings.push(format!(
                    "Changing the primary key of table '{}' is not supported by DuckDB - \
                     recreate the table to change it; it is not applied",
                    alter.table_name
                ));
            }
        }

        // Warn about foreign keys being unenforced by default
        let has_foreign_keys = diff
            .alter_models
            .iter()
            .any(|a| !a.add_foreign_keys.is_empty());
        if has_foreign_keys {
            warnings.push(
                "Foreign keys defined but not enforced unless SET check_fk_violation = 'error'"
                    .to_string(),
            );
        }

        // Create indexes
        for index in &diff.create_indexes {
            up.push(self.create_index(index));
            down.undo(self.drop_index(&index.name));
        }

        // Drop indexes
        for index in &diff.drop_indexes {
            up.push(self.drop_index(&index.name));
            down.undo(self.create_index(index));
        }

        // Create views (after tables they depend on)
        for view in &diff.create_views {
            if view.is_materialized {
                warnings.push(format!(
                    "DuckDB does not support materialized views - generating regular view '{}' instead",
                    view.view_name
                ));
            }
            up.push(self.create_view(view));
            down.undo(self.drop_view(&view.view_name));
        }

        // Drop views
        for name in &diff.drop_views {
            let stmt = self.drop_view(name);
            down.irreversible(&stmt);
            up.push(stmt);
        }

        // Alter views (drop and recreate)
        for view in &diff.alter_views {
            let drop = self.drop_view(&view.view_name);
            down.irreversible(&drop);
            up.push(drop);
            up.push(self.create_view(view));
        }

        // Teardown order is the inverse of creation order: views first, then
        // tables, then enums, then extensions.
        let (down, irreversible) = down.finish("\n\n");
        MigrationSql {
            up: up.join("\n\n"),
            down,
            warnings,
            irreversible,
        }
    }

    /// Generate INSTALL and LOAD statements for an extension.
    fn install_extension(&self, name: &str) -> String {
        format!("INSTALL '{}';\nLOAD '{}';", name, name)
    }

    /// Generate a comment noting that an extension cannot be uninstalled.
    fn drop_extension(&self, name: &str) -> String {
        // DuckDB doesn't have UNINSTALL, extensions persist
        format!("-- Extension {} cannot be uninstalled", name)
    }

    /// Generate CREATE TYPE for enum.
    fn create_enum(&self, enum_diff: &EnumDiff) -> String {
        let values: Vec<String> = enum_diff.values.iter().map(|v| enum_label(v)).collect();
        format!(
            "CREATE TYPE \"{}\" AS ENUM ({});",
            enum_diff.name,
            values.join(", ")
        )
    }

    /// Generate DROP TYPE.
    fn drop_enum(&self, name: &str) -> String {
        format!("DROP TYPE IF EXISTS \"{}\";", name)
    }

    /// Generate ALTER TYPE statements.
    fn alter_enum(&self, alter: &EnumAlterDiff) -> Vec<String> {
        let mut stmts = Vec::new();

        for value in &alter.add_values {
            stmts.push(format!(
                "ALTER TYPE \"{}\" ADD VALUE {};",
                alter.name,
                enum_label(value)
            ));
        }

        // Note: DuckDB doesn't support removing enum values directly
        // This would require recreating the type

        stmts
    }

    /// Map SQL type from FieldDiff to DuckDB SQL type.
    fn map_field_type(&self, sql_type: &str) -> String {
        // DuckDB lists use PostgreSQL's `element[]` spelling.
        if let Some(element) = sql_type.strip_suffix("[]") {
            return format!("{}[]", self.map_field_type(element));
        }
        match sql_type {
            "INTEGER" => "INTEGER".to_string(),
            "BIGINT" => "BIGINT".to_string(),
            "VARCHAR" | "TEXT" => "VARCHAR".to_string(),
            "BOOLEAN" => "BOOLEAN".to_string(),
            "TIMESTAMP WITH TIME ZONE" | "TIMESTAMPTZ" | "DATETIME" => {
                "TIMESTAMP WITH TIME ZONE".to_string()
            }
            "JSON" | "JSONB" => "JSON".to_string(),
            "DOUBLE PRECISION" => "DOUBLE".to_string(),
            "REAL" => "REAL".to_string(),
            "DECIMAL" => "DECIMAL".to_string(),
            "BLOB" | "BYTEA" => "BLOB".to_string(),
            "UUID" => "UUID".to_string(),
            other => other.to_string(),
        }
    }

    /// Generate CREATE TABLE statement.
    fn create_table(&self, model: &ModelDiff) -> String {
        let mut columns = Vec::new();

        for field in &model.fields {
            // Generated columns use column_definition(), which handles the
            // GENERATED ALWAYS AS (...) STORED|VIRTUAL syntax.
            if field.generated.is_some() {
                columns.push(self.column_definition(field));
                continue;
            }

            let mut col = format!("\"{}\"", field.column_name);
            col.push(' ');

            let field_type = self.map_field_type(&field.sql_type);
            col.push_str(&field_type);

            if field.is_primary_key && field.is_auto_increment {
                col.push_str(" GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY");
            } else if field.is_primary_key {
                col.push_str(" PRIMARY KEY");
            }

            if !field.nullable && !field.is_primary_key {
                col.push_str(" NOT NULL");
            }

            if field.is_unique && !field.is_primary_key {
                col.push_str(" UNIQUE");
            }

            if let Some(default) = &field.default {
                col.push_str(" DEFAULT ");
                col.push_str(default);
            }

            columns.push(col);
        }

        let has_inline_pk = model.fields.iter().any(|f| f.is_primary_key);
        if !has_inline_pk && !model.primary_key.is_empty() {
            let pk_cols: Vec<String> = model
                .primary_key
                .iter()
                .map(|c| format!("\"{}\"", c))
                .collect();
            columns.push(format!("PRIMARY KEY ({})", pk_cols.join(", ")));
        }

        for uc in &model.unique_constraints {
            let cols: Vec<String> = uc.columns.iter().map(|c| format!("\"{}\"", c)).collect();
            let constraint = if let Some(name) = &uc.name {
                format!("CONSTRAINT \"{}\" UNIQUE ({})", name, cols.join(", "))
            } else {
                format!("UNIQUE ({})", cols.join(", "))
            };
            columns.push(constraint);
        }

        for fk in &model.foreign_keys {
            columns.push(self.foreign_key_constraint(fk));
        }

        format!(
            "CREATE TABLE \"{}\" (\n    {}\n);",
            model.table_name,
            columns.join(",\n    ")
        )
    }

    /// Generate DROP TABLE statement.
    fn drop_table(&self, name: &str) -> String {
        format!("DROP TABLE IF EXISTS \"{}\";", name)
    }

    /// Generate ALTER TABLE statements for model changes.
    #[cfg(test)]
    fn alter_table(&self, alter: &ModelAlterDiff) -> Vec<String> {
        self.alter_table_steps(alter)
            .into_iter()
            .map(|s| s.up)
            .collect()
    }

    /// Generate ALTER TABLE statements for model changes, each with its
    /// inverse. An added foreign key has none: DuckDB cannot drop a
    /// constraint from an existing table.
    fn alter_table_steps(&self, alter: &ModelAlterDiff) -> Vec<Paired> {
        let table = &alter.table_name;
        let mut stmts = Vec::new();

        // Add columns
        for field in &alter.add_fields {
            stmts.push(Paired::reversible(
                format!(
                    "ALTER TABLE \"{}\" ADD COLUMN {};",
                    table,
                    self.column_definition(field)
                ),
                format!(
                    "ALTER TABLE \"{}\" DROP COLUMN \"{}\";",
                    table, field.column_name
                ),
            ));
        }

        // Drop columns
        for name in &alter.drop_fields {
            stmts.push(Paired::irreversible(format!(
                "ALTER TABLE \"{}\" DROP COLUMN \"{}\";",
                table, name
            )));
        }

        // Alter columns
        for field in &alter.alter_fields {
            stmts.extend(self.alter_column_steps(table, field));
        }

        // Add indexes inline on the table
        for index in &alter.add_indexes {
            stmts.push(Paired::reversible(
                self.create_index(index),
                self.drop_index(&index.name),
            ));
        }

        // Drop indexes
        for index in &alter.drop_indexes {
            stmts.push(Paired::reversible(
                self.drop_index(&index.name),
                self.create_index(index),
            ));
        }

        // Changed and renamed indexes: recreated.
        for change in alter.change_indexes.iter().chain(&alter.rename_indexes) {
            stmts.push(Paired::reversible(
                self.drop_index(&change.old.name),
                self.create_index(&change.old),
            ));
            stmts.push(Paired::reversible(
                self.create_index(&change.new),
                self.drop_index(&change.new.name),
            ));
        }

        // Drop foreign keys
        for fk in &alter.drop_foreign_keys {
            stmts.push(Paired::irreversible(format!(
                "ALTER TABLE \"{}\" DROP CONSTRAINT \"{}\";",
                table, fk.constraint_name
            )));
        }

        // Renamed foreign keys: dropped and added under the new name.
        for rename in &alter.rename_foreign_keys {
            stmts.push(Paired::irreversible(format!(
                "ALTER TABLE \"{}\" DROP CONSTRAINT \"{}\";",
                table, rename.old.constraint_name
            )));
            stmts.push(Paired::irreversible(format!(
                "ALTER TABLE \"{}\" ADD {};",
                table,
                self.foreign_key_constraint(&rename.new)
            )));
        }

        // Add foreign keys
        for fk in &alter.add_foreign_keys {
            stmts.push(Paired::irreversible(format!(
                "ALTER TABLE \"{}\" ADD {};",
                table,
                self.foreign_key_constraint(fk)
            )));
        }

        stmts
    }

    /// Generate a foreign key CONSTRAINT clause.
    fn foreign_key_constraint(&self, fk: &ForeignKeyDiff) -> String {
        let cols: Vec<String> = fk.columns.iter().map(|c| format!("\"{}\"", c)).collect();
        let ref_cols: Vec<String> = fk
            .referenced_columns
            .iter()
            .map(|c| format!("\"{}\"", c))
            .collect();

        let mut clause = format!(
            "CONSTRAINT \"{}\" FOREIGN KEY ({}) REFERENCES \"{}\" ({})",
            fk.constraint_name,
            cols.join(", "),
            fk.referenced_table,
            ref_cols.join(", ")
        );

        if let Some(action) = &fk.on_delete {
            clause.push_str(&format!(" ON DELETE {}", action));
        }
        if let Some(action) = &fk.on_update {
            clause.push_str(&format!(" ON UPDATE {}", action));
        }

        clause
    }

    /// Generate column definition string for CREATE/ALTER TABLE.
    fn column_definition(&self, field: &FieldDiff) -> String {
        let sql_type = self.map_field_type(&field.sql_type);

        // DuckDB generated columns: GENERATED ALWAYS AS (<expr>) STORED|VIRTUAL
        if let Some(generated_col) = &field.generated {
            let keyword = if generated_col.stored {
                "STORED"
            } else {
                "VIRTUAL"
            };
            return format!(
                "\"{}\" {} GENERATED ALWAYS AS ({}) {}",
                field.column_name, sql_type, generated_col.expression, keyword
            );
        }

        let mut parts = vec![format!("\"{}\"", field.column_name), sql_type];

        if !field.nullable && !field.is_primary_key {
            parts.push("NOT NULL".to_string());
        }

        if field.is_unique && !field.is_primary_key {
            parts.push("UNIQUE".to_string());
        }

        if let Some(default) = &field.default {
            parts.push(format!("DEFAULT {}", default));
        }

        parts.join(" ")
    }

    /// Generate ALTER COLUMN statements, each with its inverse; as for
    /// PostgreSQL, a type change has none.
    fn alter_column_steps(&self, table: &str, field: &FieldAlterDiff) -> Vec<Paired> {
        let column = &field.column_name;
        let mut stmts = Vec::new();

        if let Some(new_type) = &field.new_type {
            stmts.push(Paired::irreversible(format!(
                "ALTER TABLE \"{}\" ALTER COLUMN \"{}\" TYPE {};",
                table, column, new_type
            )));
        }

        stmts.extend(nullability_and_default_steps(table, field));
        stmts
    }

    /// Generate CREATE INDEX statement.
    fn create_index(&self, index: &IndexDiff) -> String {
        let unique = if index.unique { "UNIQUE " } else { "" };
        let cols: Vec<String> = index.columns.iter().map(|c| format!("\"{}\"", c)).collect();

        format!(
            "CREATE {}INDEX \"{}\" ON \"{}\"({});",
            unique,
            index.name,
            index.table_name,
            cols.join(", ")
        )
    }

    /// Generate DROP INDEX statement.
    fn drop_index(&self, name: &str) -> String {
        format!("DROP INDEX IF EXISTS \"{}\";", name)
    }

    /// Generate CREATE VIEW statement.
    /// DuckDB does not support materialized views; always emits a regular view.
    fn create_view(&self, view: &ViewDiff) -> String {
        format!(
            "CREATE VIEW \"{}\" AS\n{}",
            view.view_name,
            terminated(&view.sql_query)
        )
    }

    /// Generate DROP VIEW statement.
    fn drop_view(&self, name: &str) -> String {
        format!("DROP VIEW IF EXISTS \"{}\";", name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod timescale_gen {
        use super::*;
        use crate::diff::{ModelAlterDiff, SchemaDiffer};
        use crate::timescale::{TimescaleChange, TimescaleChangeKind};
        use prax_schema::ast::PgInterval;

        const METRIC: &str = "datasource db {\n  provider   = \"postgresql\"\n  url        = \"postgres://x\"\n  extensions = [timescaledb]\n}\n\nmodel Metric {\n  time     DateTime\n  deviceId String\n  value    Float\n\n  @@id([deviceId, time])\n  @@timescale.hypertable(time, chunkInterval: \"1 day\", space: hash(deviceId, 4))\n  @@timescale.columnstore(segmentBy: [deviceId], orderBy: [desc(time)], after: \"7 days\")\n  @@timescale.retention(dropAfter: \"90 days\")\n}\n";

        const fn days(n: i32) -> PgInterval {
            PgInterval::new(0, n, 0)
        }

        fn retention_diff(note: Option<&str>) -> SchemaDiff {
            let mut diff = SchemaDiff::default();
            diff.alter_models.push(ModelAlterDiff {
                name: "Metric".into(),
                table_name: "Metric".into(),
                add_fields: vec![],
                drop_fields: vec!["value".into()],
                alter_fields: vec![],
                recreate_fields: Vec::new(),
                drop_expressions: Vec::new(),
                add_indexes: vec![],
                drop_indexes: vec![],
                change_indexes: Vec::new(),
                rename_indexes: Vec::new(),
                add_foreign_keys: vec![],
                drop_foreign_keys: vec![],
                rename_foreign_keys: Vec::new(),
                alter_foreign_keys: Vec::new(),
                primary_key: None,
                add_checks: Vec::new(),
                drop_checks: Vec::new(),
                rename_checks: Vec::new(),
                comments: Vec::new(),
            });
            diff.timescale.changes.push(TimescaleChange::ungated(
                TimescaleChangeKind::ReplaceRetentionPolicy {
                    table: "Metric".into(),
                    old: Some(days(30)),
                    new: Some(days(90)),
                },
                note.map(str::to_string),
            ));
            diff
        }

        #[test]
        fn test_generator_phase_order_for_new_hypertable() {
            let target = prax_schema::parse_schema(METRIC).unwrap();
            let diff = SchemaDiffer::new(target).diff().unwrap();
            let sql = PostgresSqlGenerator.generate(&diff);
            let needles = [
                "CREATE EXTENSION IF NOT EXISTS \"timescaledb\"",
                "CREATE TABLE \"Metric\"",
                "create_hypertable",
                "add_dimension",
                "timescaledb.enable_columnstore = true",
                "add_columnstore_policy",
                "add_retention_policy",
            ];
            let mut last = 0;
            for n in needles {
                let pos = sql
                    .up
                    .find(n)
                    .unwrap_or_else(|| panic!("missing {n}: {}", sql.up));
                assert!(pos >= last, "{n} out of order in:\n{}", sql.up);
                last = pos;
            }
        }

        #[test]
        fn test_generator_pre_phase_precedes_pipeline() {
            let sql = PostgresSqlGenerator.generate(&retention_diff(None));
            let rm = sql.up.find("remove_retention_policy").unwrap();
            let drop = sql.up.find("DROP COLUMN").unwrap();
            let add = sql.up.find("add_retention_policy").unwrap();
            assert!(rm < drop && drop < add, "{}", sql.up);
            // The dropped column cannot be restored: no down at all.
            assert!(sql.down.is_empty(), "{}", sql.down);
            assert_eq!(sql.irreversible.len(), 1, "{:?}", sql.irreversible);
            assert!(sql.irreversible[0].contains("DROP COLUMN"));

            // Without the column drop the policy swap is undone in reverse.
            let mut diff = retention_diff(None);
            diff.alter_models.clear();
            let sql = PostgresSqlGenerator.generate(&diff);
            assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
            assert!(
                sql.down.find("remove_retention_policy").unwrap()
                    < sql.down.find("add_retention_policy").unwrap()
            );
        }

        #[test]
        fn test_aggregate_drop_precedes_table_drop() {
            use crate::timescale::AggregateState;
            let mut diff = SchemaDiff::default();
            diff.drop_models.push("Metric".into());
            diff.timescale.changes.push(TimescaleChange::gated(
                TimescaleChangeKind::AggregateSet(crate::timescale::AggregateSetChange {
                    drop_aggregates: vec![AggregateState {
                        view: "HourlyMetric".into(),
                        source: "Metric".into(),
                        sql: Some("SELECT 1".into()),
                        materialized_only: true,
                        policy: None,
                    }],
                    ..Default::default()
                }),
                "drops \"HourlyMetric\"".into(),
            ));
            let sql = PostgresSqlGenerator.generate(&diff);
            let agg = sql
                .up
                .find("DROP MATERIALIZED VIEW IF EXISTS \"HourlyMetric\"")
                .unwrap();
            let table = sql.up.find("DROP TABLE IF EXISTS \"Metric\"").unwrap();
            assert!(agg < table, "{}", sql.up);
        }

        #[test]
        fn test_mysql_generator_ignores_timescale_diff() {
            let sql = MySqlGenerator.generate(&retention_diff(None));
            assert!(!sql.up.contains("retention_policy"));
            assert!(!sql.down.contains("retention_policy"));
        }

        #[test]
        fn test_change_notes_become_warnings() {
            let mut diff = SchemaDiff::default();
            diff.timescale.changes.push(TimescaleChange::ungated(
                TimescaleChangeKind::CreateHypertable {
                    table: "Metric".into(),
                    time_column: "time".into(),
                    chunk_interval: days(1),
                    space: None,
                    migrate_data: true,
                },
                Some("Converting \"Metric\" rewrites its rows".into()),
            ));
            let sql = PostgresSqlGenerator.generate(&diff);
            assert_eq!(
                sql.warnings
                    .iter()
                    .filter(|w| w.contains("rewrites its rows"))
                    .count(),
                1
            );
        }

        #[test]
        fn test_each_change_note_is_warned_exactly_once() {
            use crate::timescale::{AggregatePolicy, AggregateSetChange, AggregateState};

            let hourly = AggregateState {
                view: "HourlyMetric".into(),
                source: "Metric".into(),
                sql: Some("SELECT 1".into()),
                materialized_only: true,
                policy: None,
            };
            let policy = AggregatePolicy {
                start_offset: None,
                end_offset: None,
                schedule_interval: days(1),
            };
            let mut diff = retention_diff(Some("retention note"));
            diff.timescale.changes.extend([
                // Statements in both phases: a drop (pre) and a create (post).
                TimescaleChange::gated(
                    TimescaleChangeKind::AggregateSet(AggregateSetChange {
                        drop_aggregates: vec![hourly.clone()],
                        create: vec![hourly],
                        ..Default::default()
                    }),
                    "aggregate set note".into(),
                ),
                // Statements in the post phase only.
                TimescaleChange::ungated(
                    TimescaleChangeKind::ReplaceAggregatePolicy {
                        view: "HourlyMetric".into(),
                        old: None,
                        new: Some(policy),
                    },
                    Some("policy note".into()),
                ),
                // Statements in the pre phase only.
                TimescaleChange::gated(
                    TimescaleChangeKind::DisableColumnstore {
                        table: "Metric".into(),
                        old: crate::timescale::ColumnstoreState {
                            settings: crate::timescale::ColumnstoreSettings {
                                segment_by: vec![],
                                order_by: vec![("time".into(), true)],
                            },
                            after: None,
                        },
                    },
                    "columnstore note".into(),
                ),
            ]);
            let sql = PostgresSqlGenerator.generate(&diff);
            let notes = [
                "retention note",
                "aggregate set note",
                "policy note",
                "columnstore note",
            ];
            for note in notes {
                assert_eq!(
                    sql.warnings.iter().filter(|w| *w == note).count(),
                    1,
                    "{note}: {:?}",
                    sql.warnings
                );
            }
            let positions: Vec<usize> = notes
                .iter()
                .map(|n| sql.warnings.iter().position(|w| w == n).unwrap())
                .collect();
            assert!(positions.is_sorted(), "{:?}", sql.warnings);
        }
    }

    #[test]
    fn test_create_enum() {
        let generator = PostgresSqlGenerator;
        let enum_diff = EnumDiff {
            name: "Status".to_string(),
            values: vec!["PENDING".to_string(), "ACTIVE".to_string()],
        };

        let sql = generator.create_enum(&enum_diff);
        assert!(sql.contains("CREATE TYPE"));
        assert!(sql.contains("Status"));
        assert!(sql.contains("PENDING"));
        assert!(sql.contains("ACTIVE"));
    }

    #[test]
    fn test_create_table() {
        let generator = PostgresSqlGenerator;
        let model = ModelDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            fields: vec![
                FieldDiff {
                    name: "id".to_string(),
                    column_name: "id".to_string(),
                    sql_type: "INTEGER".to_string(),
                    nullable: false,
                    default: None,
                    is_primary_key: true,
                    is_auto_increment: true,
                    is_unique: false,
                    vector: None,
                    enum_name: None,
                    generated: None,
                },
                FieldDiff {
                    name: "email".to_string(),
                    column_name: "email".to_string(),
                    sql_type: "TEXT".to_string(),
                    nullable: false,
                    default: None,
                    is_primary_key: false,
                    is_auto_increment: false,
                    is_unique: true,
                    vector: None,
                    enum_name: None,
                    generated: None,
                },
            ],
            primary_key: vec!["id".to_string()],
            primary_key_name: None,
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            comments: Vec::new(),
        };

        let sql = generator.create_table(&model);
        assert!(sql.contains("CREATE TABLE"));
        assert!(sql.contains("users"));
        assert!(sql.contains("SERIAL"));
        assert!(sql.contains("email"));
        assert!(sql.contains("UNIQUE"));
        assert!(sql.contains("PRIMARY KEY"));
    }

    #[test]
    fn test_create_index() {
        let generator = PostgresSqlGenerator;
        let index = IndexDiff::new("idx_users_email", "users", vec!["email".to_string()]).unique();

        let sql = generator.create_index(&index);
        assert!(sql.contains("CREATE UNIQUE INDEX"));
        assert!(sql.contains("idx_users_email"));
        assert!(sql.contains("users"));
    }

    #[test]
    fn test_create_hnsw_index() {
        use prax_schema::ast::{IndexType, VectorOps};

        let generator = PostgresSqlGenerator;
        let index = IndexDiff::new("idx_embedding", "documents", vec!["embedding".to_string()])
            .with_type(IndexType::Hnsw)
            .with_vector_ops(VectorOps::Cosine)
            .with_hnsw_m(16)
            .with_hnsw_ef_construction(64);

        let sql = generator.create_index(&index);
        assert!(sql.contains("CREATE INDEX"));
        assert!(sql.contains("USING hnsw"));
        assert!(sql.contains("vector_cosine_ops"));
        assert!(sql.contains("m = 16"));
        assert!(sql.contains("ef_construction = 64"));
    }

    #[test]
    fn test_create_ivfflat_index() {
        use prax_schema::ast::{IndexType, VectorOps};

        let generator = PostgresSqlGenerator;
        let index = IndexDiff::new(
            "idx_embedding_l2",
            "documents",
            vec!["embedding".to_string()],
        )
        .with_type(IndexType::IvfFlat)
        .with_vector_ops(VectorOps::L2)
        .with_ivfflat_lists(100);

        let sql = generator.create_index(&index);
        assert!(sql.contains("CREATE INDEX"));
        assert!(sql.contains("USING ivfflat"));
        assert!(sql.contains("vector_l2_ops"));
        assert!(sql.contains("lists = 100"));
    }

    #[test]
    fn test_create_gin_index() {
        use prax_schema::ast::IndexType;

        let generator = PostgresSqlGenerator;
        let index =
            IndexDiff::new("idx_tags", "posts", vec!["tags".to_string()]).with_type(IndexType::Gin);

        let sql = generator.create_index(&index);
        assert!(sql.contains("CREATE INDEX"));
        assert!(sql.contains("USING GIN"));
        assert!(sql.contains("idx_tags"));
    }

    #[test]
    fn test_alter_table_add_column() {
        let generator = PostgresSqlGenerator;
        let alter = ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: vec![FieldDiff {
                name: "age".to_string(),
                column_name: "age".to_string(),
                sql_type: "INTEGER".to_string(),
                nullable: true,
                default: None,
                is_primary_key: false,
                is_auto_increment: false,
                is_unique: false,
                vector: None,
                enum_name: None,
                generated: None,
            }],
            drop_fields: Vec::new(),
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        };

        let stmts = generator.alter_table(&alter);
        assert_eq!(stmts.len(), 1);
        assert!(stmts[0].contains("ADD COLUMN"));
        assert!(stmts[0].contains("age"));
    }

    /// A column's order renders after its operator class, a NULLs position
    /// only when it is not the sort order's default; the other dialects
    /// have `DESC` alone.
    #[test]
    fn index_column_orders_render() {
        let order = |sort, nulls| IndexOrder { sort, nulls };
        let index = IndexDiff::new("i", "t", vec!["a".into(), "b".into(), "c".into()]);
        let ordered = index
            .clone()
            .with_opclasses(vec![
                "text_pattern_ops".into(),
                "int4_ops".into(),
                "int4_ops".into(),
            ])
            .with_orders(vec![
                order(SortOrder::Desc, Some(NullsOrder::First)),
                order(SortOrder::Desc, Some(NullsOrder::Last)),
                order(SortOrder::Asc, Some(NullsOrder::First)),
            ])
            .with_predicate("a > 1")
            .unique();
        assert!(!ordered.fits_a_constraint());
        assert_eq!(
            PostgresSqlGenerator.create_index(&ordered),
            "CREATE UNIQUE INDEX \"i\" ON \"t\"(\"a\" text_pattern_ops DESC, \"b\" int4_ops DESC \
             NULLS LAST, \"c\" int4_ops NULLS FIRST) WHERE a > 1;"
        );
        let desc = index.with_orders(vec![
            order(SortOrder::Asc, None),
            order(SortOrder::Desc, None),
            order(SortOrder::Asc, None),
        ]);
        assert_eq!(
            MySqlGenerator.create_index(&desc),
            "CREATE INDEX `i` ON `t`(`a`, `b` DESC, `c`);"
        );
        assert_eq!(
            SqliteGenerator.create_index(&desc),
            "CREATE INDEX \"i\" ON \"t\"(\"a\", \"b\" DESC, \"c\");"
        );
        assert_eq!(
            MssqlGenerator.create_index(&desc),
            "CREATE INDEX [i] ON [t]([a], [b] DESC, [c]);"
        );
    }

    /// Index options render in PostgreSQL's syntax.
    #[test]
    fn test_postgres_create_index_with_options() {
        let generator = PostgresSqlGenerator;
        let idx =
            |cols: &[&str]| IndexDiff::new("i", "t", cols.iter().map(|c| c.to_string()).collect());
        assert_eq!(
            generator.create_index(
                &idx(&["doc"])
                    .with_type(prax_schema::ast::IndexType::Gin)
                    .with_opclass("jsonb_path_ops")
            ),
            "CREATE INDEX \"i\" ON \"t\" USING GIN(\"doc\" jsonb_path_ops);"
        );
        assert_eq!(
            generator.create_index(&idx(&["email"]).with_type(prax_schema::ast::IndexType::Hash)),
            "CREATE INDEX \"i\" ON \"t\" USING HASH(\"email\");"
        );
        assert_eq!(
            generator.create_index(
                &idx(&["emb"])
                    .with_type(prax_schema::ast::IndexType::Hnsw)
                    .with_vector_ops(prax_schema::ast::VectorOps::Cosine)
                    .with_hnsw_m(16)
                    .with_hnsw_ef_construction(64)
            ),
            "CREATE INDEX \"i\" ON \"t\" USING hnsw(\"emb\" vector_cosine_ops) WITH (m = 16, \
             ef_construction = 64);"
        );
        assert_eq!(
            generator.create_index(
                &idx(&["a", "b"])
                    .unique()
                    .nulls_not_distinct()
                    .with_predicate("a > 1")
            ),
            "CREATE UNIQUE INDEX \"i\" ON \"t\"(\"a\", \"b\") NULLS NOT DISTINCT WHERE a > 1;"
        );
    }

    /// A changed index is dropped and created again; the down drops the
    /// new one and creates the old one. A unique one may back a
    /// constraint, which DROP INDEX cannot drop.
    #[test]
    fn test_postgres_changed_index_is_recreated_reversibly() {
        use crate::diff::IndexChange;
        let old = IndexDiff::new("t_email", "t", vec!["email".into()])
            .with_type(prax_schema::ast::IndexType::Hash);
        let new = IndexDiff::new("t_email", "t", vec!["email".into()]);
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "T".into(),
            table_name: "t".into(),
            add_fields: Vec::new(),
            drop_fields: Vec::new(),
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: vec![IndexChange { old, new }],
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });
        let sql = PostgresSqlGenerator.generate(&diff);
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        assert_eq!(
            sql.up,
            "DROP INDEX IF EXISTS \"t_email\";\n\n\
             CREATE INDEX \"t_email\" ON \"t\"(\"email\");"
        );
        assert_eq!(
            sql.down,
            "DROP INDEX IF EXISTS \"t_email\";\n\n\
             CREATE INDEX \"t_email\" ON \"t\" USING HASH(\"email\");"
        );

        let unique = IndexDiff::new("t_u", "t", vec!["email".into()]).unique();
        assert_eq!(
            PostgresSqlGenerator.drop_index_of(&unique),
            "ALTER TABLE \"t\" DROP CONSTRAINT IF EXISTS \"t_u\";\nDROP INDEX IF EXISTS \"t_u\";"
        );
    }

    /// A UNIQUE constraint's index is created, dropped and recreated (by
    /// a down) as the constraint, never with CREATE/DROP INDEX, which
    /// cannot drop it.
    /// A renamed index is renamed back by the down; a UNIQUE constraint's
    /// is renamed as a constraint; it is renamed before a new index takes
    /// its old name, and two that swap names go through a temporary one.
    #[test]
    fn renamed_indexes_are_renamed_reversibly() {
        use crate::diff::IndexChange;
        let g = PostgresSqlGenerator;
        let statements = |sql: &str, separator: &str| -> Vec<String> {
            sql.split(separator).map(str::to_string).collect()
        };
        let title = |name: &str| IndexDiff::new(name, "t", vec!["title".into()]);
        let body = |name: &str| IndexDiff::new(name, "t", vec!["body".into()]);
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "T".into(),
            table_name: "t".into(),
            add_indexes: vec![body("N")],
            rename_indexes: vec![
                IndexChange {
                    old: title("N"),
                    new: title("M"),
                },
                IndexChange {
                    old: IndexDiff::new("t_email_key", "t", vec!["email".into()]).as_constraint(),
                    new: IndexDiff::new("t_email_uq", "t", vec!["email".into()]).as_constraint(),
                },
            ],
            ..Default::default()
        });
        let sql = g.generate(&diff);
        assert_eq!(
            statements(&sql.up, "\n\n"),
            vec![
                "ALTER INDEX \"N\" RENAME TO \"M\";",
                "ALTER TABLE \"t\" RENAME CONSTRAINT \"t_email_key\" TO \"t_email_uq\";",
                "CREATE INDEX \"N\" ON \"t\"(\"body\");",
            ]
        );
        assert_eq!(
            statements(&sql.down, "\n\n"),
            vec![
                "DROP INDEX IF EXISTS \"N\";",
                "ALTER TABLE \"t\" RENAME CONSTRAINT \"t_email_uq\" TO \"t_email_key\";",
                "ALTER INDEX \"M\" RENAME TO \"N\";",
            ]
        );

        // `a` and `b` swap names.
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "T".into(),
            table_name: "t".into(),
            rename_indexes: vec![
                IndexChange {
                    old: title("a"),
                    new: title("b"),
                },
                IndexChange {
                    old: body("b"),
                    new: body("a"),
                },
            ],
            ..Default::default()
        });
        assert_eq!(
            statements(&g.generate(&diff).up, "\n\n"),
            vec![
                "ALTER INDEX \"a\" RENAME TO \"a_prax_rename\";",
                "ALTER INDEX \"b\" RENAME TO \"a\";",
                "ALTER INDEX \"a_prax_rename\" RENAME TO \"b\";",
            ]
        );
    }

    /// A dropped index (a UNIQUE constraint's as a constraint) is restored
    /// by the down, from the database's definition: dropping an index is
    /// reversible.
    #[test]
    fn dropped_indexes_are_restored_by_the_down() {
        let g = PostgresSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "T".into(),
            table_name: "t".into(),
            drop_indexes: vec![
                IndexDiff::new("t_email_key", "t", vec!["email".into()]).as_constraint(),
                IndexDiff::new("t_title_active", "t", vec!["title".into()])
                    .with_predicate("(active = true)"),
            ],
            ..Default::default()
        });
        let sql = g.generate(&diff);
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        assert_eq!(
            sql.down,
            "CREATE INDEX \"t_title_active\" ON \"t\"(\"title\") WHERE (active = true);\n\n\
             ALTER TABLE \"t\" ADD CONSTRAINT \"t_email_key\" UNIQUE (\"email\");"
        );
    }

    /// A unique index with a predicate (or a method, operator class or
    /// storage parameter) is never a UNIQUE constraint's: it is dropped
    /// with DROP INDEX alone. A plain unique index whose form is not known
    /// is dropped both ways; a constraint's with DROP CONSTRAINT.
    #[test]
    fn a_partial_unique_index_is_dropped_as_an_index() {
        use prax_schema::ast::IndexType;
        let g = PostgresSqlGenerator;
        let partial = IndexDiff::new("t_email_live", "t", vec!["email".into()])
            .unique()
            .with_predicate("(deleted_at IS NULL)");
        assert_eq!(
            g.drop_index_of(&partial),
            "DROP INDEX IF EXISTS \"t_email_live\";"
        );
        let gin = IndexDiff::new("t_tags_u", "t", vec!["tags".into()])
            .unique()
            .with_type(IndexType::Hash);
        assert_eq!(g.drop_index_of(&gin), "DROP INDEX IF EXISTS \"t_tags_u\";");
        let plain = IndexDiff::new("t_email_u", "t", vec!["email".into()]).unique();
        assert_eq!(
            g.drop_index_of(&plain),
            "ALTER TABLE \"t\" DROP CONSTRAINT IF EXISTS \"t_email_u\";\n\
             DROP INDEX IF EXISTS \"t_email_u\";"
        );
        assert_eq!(
            g.drop_index_of(&plain.clone().as_constraint()),
            "ALTER TABLE \"t\" DROP CONSTRAINT IF EXISTS \"t_email_u\";"
        );
    }

    /// Across the alters of one migration, indexes and foreign keys are
    /// dropped before any column changes, and created after: a type change
    /// whose old index does not fit the new type, and a relation dropped
    /// with the unique it referenced (in another table, altered first),
    /// both apply.
    /// A new table referencing a column and unique added to an existing
    /// table in the same migration: tables are created without their
    /// foreign keys, which are added once columns, uniques and indexes
    /// exist; the down drops them first and the tables last.
    #[test]
    fn foreign_keys_are_added_after_columns_and_uniques() {
        let schema = |src: &str| prax_schema::validate_schema(src).unwrap();
        let target = || {
            schema(
                "model Org {\n  id Int @id @auto\n  slug String @unique\n  members Member[]\n}\n\
                 model Member {\n  id Int @id @auto\n  orgSlug String\n  \
                 org Org @relation(fields: [orgSlug], references: [slug], map: \"member_org_fk\")\n}\n",
            )
        };
        let at = |text: &str, needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("{needle} not in:\n{text}"))
        };
        // The referenced column is new (its UNIQUE inline), or exists and
        // gains its UNIQUE constraint.
        for (source, unique, undo_unique) in [
            (
                "model Org {\n  id Int @id @auto\n}\n",
                "ADD COLUMN \"slug\" TEXT NOT NULL UNIQUE",
                "DROP COLUMN IF EXISTS \"slug\"",
            ),
            (
                "model Org {\n  id Int @id @auto\n  slug String\n}\n",
                "ADD CONSTRAINT \"Org_slug_key\" UNIQUE",
                "DROP CONSTRAINT IF EXISTS \"Org_slug_key\"",
            ),
        ] {
            let diff = crate::diff::SchemaDiffer::new(target())
                .with_source(schema(source))
                .diff()
                .unwrap();
            let sql = PostgresSqlGenerator.generate(&diff);
            let create = at(&sql.up, "CREATE TABLE \"Member\"");
            let create_end = create + sql.up[create..].find(");").unwrap();
            assert!(
                !sql.up[create..create_end].contains("FOREIGN KEY"),
                "{}",
                sql.up
            );
            let unique = at(&sql.up, unique);
            let fk = at(
                &sql.up,
                "ALTER TABLE \"Member\" ADD CONSTRAINT \"member_org_fk\" FOREIGN KEY",
            );
            assert!(create < unique && unique < fk, "{}", sql.up);

            let drop_fk = at(
                &sql.down,
                "ALTER TABLE \"Member\" DROP CONSTRAINT IF EXISTS \"member_org_fk\"",
            );
            let undo_unique = at(&sql.down, undo_unique);
            let drop_table = at(&sql.down, "DROP TABLE IF EXISTS \"Member\"");
            assert!(
                drop_fk < undo_unique && undo_unique < drop_table,
                "{}",
                sql.down
            );
        }
    }

    #[test]
    fn alters_drop_indexes_first_and_create_them_last() {
        use crate::diff::{FieldAlterDiff, IndexChange};
        let g = PostgresSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "Doc".into(),
            table_name: "Doc".into(),
            alter_fields: vec![FieldAlterDiff {
                name: "body".into(),
                column_name: "body".into(),
                old_type: Some("TEXT".into()),
                new_type: Some("INTEGER".into()),
                old_nullable: Some(false),
                new_nullable: None,
                old_default: None,
                new_default: None,
            }],
            change_indexes: vec![IndexChange {
                old: IndexDiff {
                    index_type: Some(prax_schema::ast::IndexType::Gin),
                    ..IndexDiff::new("idx_Doc_body", "Doc", vec!["body".into()])
                }
                .with_opclass("gin_trgm_ops"),
                new: IndexDiff::new("idx_Doc_body", "Doc", vec!["body".into()]),
            }],
            ..Default::default()
        });
        diff.alter_models.push(ModelAlterDiff {
            name: "Org".into(),
            table_name: "Org".into(),
            drop_indexes: vec![
                IndexDiff::new("Org_code_key", "Org", vec!["code".into()]).as_constraint(),
            ],
            ..Default::default()
        });
        diff.alter_models.push(ModelAlterDiff {
            name: "Member".into(),
            table_name: "Member".into(),
            drop_fields: vec!["orgCode".into()],
            drop_foreign_keys: vec![foreign_key("member_org_fk", "orgCode", "Org", "code")],
            ..Default::default()
        });
        let up = g.generate(&diff).up;
        let at = |needle: &str| {
            up.find(needle)
                .unwrap_or_else(|| panic!("{needle} not in:\n{up}"))
        };
        let drop_fk = at("DROP CONSTRAINT IF EXISTS \"member_org_fk\"");
        let drop_unique = at("DROP CONSTRAINT IF EXISTS \"Org_code_key\"");
        let drop_old = at("DROP INDEX IF EXISTS \"idx_Doc_body\"");
        let retype = at("ALTER COLUMN \"body\" TYPE INTEGER");
        let drop_column = at("DROP COLUMN IF EXISTS \"orgCode\"");
        let create_new = at("CREATE INDEX \"idx_Doc_body\"");
        assert!(drop_fk < drop_unique, "{up}");
        assert!(drop_unique < retype && drop_old < retype, "{up}");
        assert!(drop_fk < drop_column, "{up}");
        assert!(retype < create_new, "{up}");
    }

    fn foreign_key(name: &str, column: &str, table: &str, referenced: &str) -> ForeignKeyDiff {
        ForeignKeyDiff {
            constraint_name: name.into(),
            columns: vec![column.into()],
            referenced_table: table.into(),
            referenced_columns: vec![referenced.into()],
            on_delete: Some("CASCADE".into()),
            on_update: None,
            deferrability: Default::default(),
        }
    }

    /// A foreign key whose definition changes is dropped and added again
    /// under its name, and the down restores the old one; one renamed is
    /// renamed (and renamed back by the down), swaps through a temporary
    /// name.
    #[test]
    fn changed_and_renamed_foreign_keys_roll_back() {
        let old = foreign_key("member_org_fk", "orgId", "Org", "id");
        let new = ForeignKeyDiff {
            on_delete: Some("SET NULL".into()),
            ..old.clone()
        };
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "Member".into(),
            table_name: "Member".into(),
            drop_foreign_keys: vec![old.clone()],
            add_foreign_keys: vec![new],
            ..Default::default()
        });
        let sql = PostgresSqlGenerator.generate(&diff);
        assert_eq!(
            sql.up,
            "ALTER TABLE \"Member\" DROP CONSTRAINT IF EXISTS \"member_org_fk\";\n\n\
             ALTER TABLE \"Member\" ADD CONSTRAINT \"member_org_fk\" FOREIGN KEY (\"orgId\") \
             REFERENCES \"Org\" (\"id\") ON DELETE SET NULL;"
        );
        assert_eq!(
            sql.down,
            "ALTER TABLE \"Member\" DROP CONSTRAINT IF EXISTS \"member_org_fk\";\n\n\
             ALTER TABLE \"Member\" ADD CONSTRAINT \"member_org_fk\" FOREIGN KEY (\"orgId\") \
             REFERENCES \"Org\" (\"id\") ON DELETE CASCADE;"
        );

        let renamed = |from: &str, to: &str| crate::diff::ForeignKeyRename {
            old: ForeignKeyDiff {
                constraint_name: from.into(),
                ..old.clone()
            },
            new: ForeignKeyDiff {
                constraint_name: to.into(),
                ..old.clone()
            },
        };
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "Member".into(),
            table_name: "Member".into(),
            rename_foreign_keys: vec![renamed("Member_orgId_fkey", "fk_Member_orgId")],
            alter_foreign_keys: Vec::new(),
            ..Default::default()
        });
        let sql = PostgresSqlGenerator.generate(&diff);
        assert_eq!(
            sql.up,
            "ALTER TABLE \"Member\" RENAME CONSTRAINT \"Member_orgId_fkey\" TO \"fk_Member_orgId\";"
        );
        assert_eq!(
            sql.down,
            "ALTER TABLE \"Member\" RENAME CONSTRAINT \"fk_Member_orgId\" TO \"Member_orgId_fkey\";"
        );
        assert!(sql.irreversible.is_empty());

        // Two names swapped.
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "Member".into(),
            table_name: "Member".into(),
            rename_foreign_keys: vec![renamed("a", "b"), renamed("b", "a")],
            alter_foreign_keys: Vec::new(),
            ..Default::default()
        });
        let up = PostgresSqlGenerator.generate(&diff).up;
        assert_eq!(
            up,
            "ALTER TABLE \"Member\" RENAME CONSTRAINT \"a\" TO \"a_prax_rename\";\n\n\
             ALTER TABLE \"Member\" RENAME CONSTRAINT \"b\" TO \"a\";\n\n\
             ALTER TABLE \"Member\" RENAME CONSTRAINT \"a_prax_rename\" TO \"b\";"
        );

        // The other dialects drop it and add it under its new name.
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "Member".into(),
            table_name: "Member".into(),
            rename_foreign_keys: vec![renamed("Member_orgId_fkey", "fk_Member_orgId")],
            alter_foreign_keys: Vec::new(),
            ..Default::default()
        });
        let mysql = MySqlGenerator.generate(&diff);
        assert!(
            mysql.up.contains("DROP FOREIGN KEY `Member_orgId_fkey`")
                && mysql.up.contains("ADD CONSTRAINT `fk_Member_orgId`"),
            "{}",
            mysql.up
        );
        assert!(mysql.irreversible.is_empty(), "{:?}", mysql.irreversible);
        let mssql = MssqlGenerator.generate(&diff);
        assert!(
            mssql.up.contains("DROP CONSTRAINT [Member_orgId_fkey]")
                && mssql.up.contains("ADD CONSTRAINT [fk_Member_orgId]"),
            "{}",
            mssql.up
        );
        assert!(mssql.irreversible.is_empty(), "{:?}", mssql.irreversible);
    }

    fn key_field(name: &str, sql_type: &str) -> FieldDiff {
        FieldDiff {
            name: name.into(),
            column_name: name.into(),
            sql_type: sql_type.into(),
            nullable: false,
            default: None,
            is_primary_key: true,
            is_auto_increment: false,
            is_unique: false,
            vector: None,
            enum_name: None,
            generated: None,
        }
    }

    /// An `@id` column is NOT NULL when created and when added, and a
    /// named key is created under its name.
    #[test]
    fn primary_key_columns_are_not_null_and_keys_named() {
        let g = PostgresSqlGenerator;
        let model = ModelDiff {
            name: "T".into(),
            table_name: "T".into(),
            fields: vec![key_field("id", "INTEGER")],
            primary_key: vec!["id".into()],
            primary_key_name: Some("t_pk".into()),
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            comments: Vec::new(),
        };
        assert_eq!(
            g.create_table(&model),
            "CREATE TABLE \"T\" (\n    \"id\" INTEGER NOT NULL,\n    \
             CONSTRAINT \"t_pk\" PRIMARY KEY (\"id\")\n);"
        );
        assert_eq!(
            g.create_table(&ModelDiff {
                primary_key_name: None,
                ..model
            }),
            "CREATE TABLE \"T\" (\n    \"id\" INTEGER NOT NULL,\n    PRIMARY KEY (\"id\")\n);"
        );
    }

    /// A primary key moved to another column: the old key is dropped
    /// before the columns change and the new one added after them (the
    /// down reverses both); a key renamed is renamed.
    #[test]
    fn a_changed_primary_key_is_dropped_and_added() {
        use crate::diff::{PrimaryKeyChange, PrimaryKeyDiff};
        let key = |name: &str, column: &str| PrimaryKeyDiff {
            name: name.into(),
            columns: vec![column.into()],
        };
        let mut uid = key_field("uid", "TEXT");
        uid.default = Some("gen_random_uuid()".into());
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "T".into(),
            table_name: "T".into(),
            add_fields: vec![uid],
            primary_key: Some(PrimaryKeyChange {
                old: Some(key("T_pkey", "id")),
                new: Some(key("T_pkey", "uid")),
            }),
            ..Default::default()
        });
        let sql = PostgresSqlGenerator.generate(&diff);
        assert_eq!(
            sql.up,
            "ALTER TABLE \"T\" DROP CONSTRAINT IF EXISTS \"T_pkey\";\n\n\
             ALTER TABLE \"T\" ADD COLUMN \"uid\" TEXT NOT NULL DEFAULT gen_random_uuid();\n\n\
             ALTER TABLE \"T\" ADD CONSTRAINT \"T_pkey\" PRIMARY KEY (\"uid\");"
        );
        assert_eq!(
            sql.down,
            "ALTER TABLE \"T\" DROP CONSTRAINT IF EXISTS \"T_pkey\";\n\n\
             ALTER TABLE \"T\" DROP COLUMN IF EXISTS \"uid\";\n\n\
             ALTER TABLE \"T\" ADD CONSTRAINT \"T_pkey\" PRIMARY KEY (\"id\");"
        );
        let mysql = MySqlGenerator.generate(&diff);
        assert!(
            mysql.up.starts_with("ALTER TABLE `T` DROP PRIMARY KEY;")
                && mysql
                    .up
                    .ends_with("ALTER TABLE `T` ADD PRIMARY KEY (`uid`);"),
            "{}",
            mysql.up
        );
        let mssql = MssqlGenerator.generate(&diff);
        assert!(
            mssql.up.contains("sys.key_constraints")
                && mssql
                    .up
                    .contains("ALTER TABLE [T] ADD CONSTRAINT [PK_T] PRIMARY KEY ([uid]);"),
            "{}",
            mssql.up
        );
        assert!(
            SqliteGenerator
                .generate(&diff)
                .warnings
                .iter()
                .any(|w| w.contains("primary key of table 'T'"))
        );
        assert!(
            DuckDbSqlGenerator
                .generate(&diff)
                .warnings
                .iter()
                .any(|w| w.contains("primary key of table 'T'"))
        );

        // The old key's column dropped: its key cannot come back.
        diff.alter_models[0].drop_fields = vec!["id".into()];
        let sql = PostgresSqlGenerator.generate(&diff);
        assert!(
            sql.irreversible.iter().any(|s| s.contains("T_pkey")),
            "{:?}",
            sql.irreversible
        );

        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "T".into(),
            table_name: "T".into(),
            primary_key: Some(PrimaryKeyChange {
                old: Some(key("T_pkey", "id")),
                new: Some(key("t_pk", "id")),
            }),
            ..Default::default()
        });
        let sql = PostgresSqlGenerator.generate(&diff);
        assert_eq!(
            sql.up,
            "ALTER TABLE \"T\" RENAME CONSTRAINT \"T_pkey\" TO \"t_pk\";"
        );
        assert_eq!(
            sql.down,
            "ALTER TABLE \"T\" RENAME CONSTRAINT \"t_pk\" TO \"T_pkey\";"
        );
    }

    /// A dropped foreign key loses no data: the down adds it back, with
    /// its actions, when its columns and the ones it references still
    /// exist; when one of them is dropped too, it is irreversible.
    #[test]
    fn dropped_foreign_keys_are_added_back_by_the_down() {
        let member = |drop_fields: Vec<String>| ModelAlterDiff {
            name: "Member".into(),
            table_name: "Member".into(),
            drop_fields,
            drop_foreign_keys: vec![foreign_key("member_org_fk", "orgSlug", "Org", "slug")],
            ..Default::default()
        };
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(member(Vec::new()));
        let sql = PostgresSqlGenerator.generate(&diff);
        assert_eq!(
            sql.up,
            "ALTER TABLE \"Member\" DROP CONSTRAINT IF EXISTS \"member_org_fk\";"
        );
        assert_eq!(
            sql.down,
            "ALTER TABLE \"Member\" ADD CONSTRAINT \"member_org_fk\" FOREIGN KEY (\"orgSlug\") \
             REFERENCES \"Org\" (\"slug\") ON DELETE CASCADE;"
        );
        assert!(sql.irreversible.is_empty());
        let mssql = MssqlGenerator.generate(&diff);
        assert!(
            mssql.down.contains("ADD CONSTRAINT [member_org_fk]"),
            "{}",
            mssql.down
        );
        let mysql = MySqlGenerator.generate(&diff);
        assert!(
            mysql.down.contains("ADD CONSTRAINT `member_org_fk`"),
            "{}",
            mysql.down
        );

        // Its column is dropped: irreversible.
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(member(vec!["orgSlug".into()]));
        let sql = PostgresSqlGenerator.generate(&diff);
        assert!(
            sql.irreversible.iter().any(|s| s.contains("member_org_fk")),
            "{:?}",
            sql.irreversible
        );
        // The referenced table, or the referenced column, is dropped.
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(member(Vec::new()));
        diff.drop_models.push("Org".into());
        let sql = PostgresSqlGenerator.generate(&diff);
        assert!(sql.irreversible.iter().any(|s| s.contains("member_org_fk")));
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(member(Vec::new()));
        diff.alter_models.push(ModelAlterDiff {
            name: "Org".into(),
            table_name: "Org".into(),
            drop_fields: vec!["slug".into()],
            ..Default::default()
        });
        let sql = PostgresSqlGenerator.generate(&diff);
        assert!(sql.irreversible.iter().any(|s| s.contains("member_org_fk")));
    }

    #[test]
    fn test_postgres_constraint_indexes_stay_constraints() {
        use crate::diff::IndexChange;
        let g = PostgresSqlGenerator;
        let constraint = IndexDiff::new("t_email_code", "t", vec!["email".into(), "code".into()])
            .as_constraint();
        assert_eq!(
            g.create_index_of(&constraint),
            "ALTER TABLE \"t\" ADD CONSTRAINT \"t_email_code\" UNIQUE (\"email\", \"code\");"
        );
        assert_eq!(
            g.create_index_of(&constraint.clone().nulls_not_distinct()),
            "ALTER TABLE \"t\" ADD CONSTRAINT \"t_email_code\" UNIQUE NULLS NOT DISTINCT \
             (\"email\", \"code\");"
        );
        assert_eq!(
            g.drop_index_of(&constraint),
            "ALTER TABLE \"t\" DROP CONSTRAINT IF EXISTS \"t_email_code\";"
        );
        // Made a partial unique index: the constraint is dropped, the index
        // created; the down drops the index and adds the constraint back.
        let partial = IndexDiff::new("t_email_code", "t", vec!["email".into(), "code".into()])
            .unique()
            .with_predicate("active");
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "T".into(),
            table_name: "t".into(),
            add_fields: Vec::new(),
            drop_fields: Vec::new(),
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: vec![IndexChange {
                old: constraint.clone(),
                new: partial,
            }],
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });
        let sql = g.generate(&diff);
        assert_eq!(
            sql.up,
            "ALTER TABLE \"t\" DROP CONSTRAINT IF EXISTS \"t_email_code\";\n\n\
             CREATE UNIQUE INDEX \"t_email_code\" ON \"t\"(\"email\", \"code\") WHERE active;"
        );
        assert!(
            sql.down.ends_with(
                "ALTER TABLE \"t\" ADD CONSTRAINT \"t_email_code\" UNIQUE (\"email\", \"code\");"
            ),
            "{}",
            sql.down
        );

        // A dropped constraint is dropped as one.
        diff.alter_models[0].change_indexes.clear();
        diff.alter_models[0]
            .drop_indexes
            .push(IndexDiff::new("t_x_key", "t", vec!["x".into()]).as_constraint());
        assert_eq!(
            g.generate(&diff).up,
            "ALTER TABLE \"t\" DROP CONSTRAINT IF EXISTS \"t_x_key\";"
        );
    }

    /// An index with one operator class per column is created, and
    /// recreated by a down, with each column's own.
    #[test]
    fn test_postgres_per_column_operator_classes() {
        use crate::diff::IndexChange;
        let mixed = IndexDiff::new("t_search", "t", vec!["tenant".into(), "title".into()])
            .with_type(prax_schema::ast::IndexType::Gin)
            .with_opclasses(vec!["int4_ops".into(), "gin_trgm_ops".into()]);
        let create = "CREATE INDEX \"t_search\" ON \"t\" USING GIN(\"tenant\" int4_ops, \
                      \"title\" gin_trgm_ops);";
        assert_eq!(PostgresSqlGenerator.create_index(&mixed), create);
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "T".into(),
            table_name: "t".into(),
            add_fields: Vec::new(),
            drop_fields: Vec::new(),
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: vec![IndexChange {
                old: mixed.clone(),
                new: IndexDiff::new("t_search", "t", vec!["tenant".into(), "title".into()]),
            }],
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });
        let sql = PostgresSqlGenerator.generate(&diff);
        assert!(sql.down.ends_with(create), "{}", sql.down);
    }

    /// A type change on a column with a default drops the default first
    /// (PostgreSQL cannot cast it to the new type: `text DEFAULT 'x'` to an
    /// enum), changes the type, then sets the new default.
    #[test]
    fn test_postgres_alter_column_type_with_a_default_drops_it_first() {
        let generator = PostgresSqlGenerator;
        let field = FieldAlterDiff {
            name: "role".to_string(),
            column_name: "role".to_string(),
            old_type: Some("TEXT".to_string()),
            new_type: Some("\"Role\"".to_string()),
            old_nullable: Some(false),
            new_nullable: None,
            old_default: Some("'x'".to_string()),
            new_default: Some("'a'".to_string()),
        };
        let stmts = generator.alter_column("users", &field);
        assert_eq!(
            stmts,
            vec![
                "ALTER TABLE \"users\" ALTER COLUMN \"role\" DROP DEFAULT;".to_string(),
                "ALTER TABLE \"users\" ALTER COLUMN \"role\" TYPE \"Role\" USING \"role\"::\"Role\";"
                    .to_string(),
                "ALTER TABLE \"users\" ALTER COLUMN \"role\" SET DEFAULT 'a';".to_string(),
            ]
        );
        // A removed default is dropped before the type change, and not set.
        let removed = FieldAlterDiff {
            new_default: None,
            ..field.clone()
        };
        let stmts = generator.alter_column("users", &removed);
        assert_eq!(stmts.len(), 2, "{stmts:?}");
        assert!(stmts[0].ends_with("DROP DEFAULT;"), "{stmts:?}");
        assert!(stmts[1].contains(" TYPE "), "{stmts:?}");
        // Each step's inverse is the opposite default change.
        let steps = generator.alter_column_steps("users", &field);
        assert_eq!(
            steps[0].down.as_deref(),
            Some("ALTER TABLE \"users\" ALTER COLUMN \"role\" SET DEFAULT 'x';")
        );
        assert!(steps[1].down.is_none());
        assert_eq!(
            steps[2].down.as_deref(),
            Some("ALTER TABLE \"users\" ALTER COLUMN \"role\" DROP DEFAULT;")
        );
    }

    #[test]
    fn test_postgres_alter_column_nullable_and_default() {
        // Reference behavior for cross-generator parity: Postgres emits one
        // statement per aspect (type, nullability, default).
        let generator = PostgresSqlGenerator;
        let field = FieldAlterDiff {
            name: "age".to_string(),
            column_name: "age".to_string(),
            old_type: Some("INTEGER".to_string()),
            new_type: Some("BIGINT".to_string()),
            old_nullable: Some(true),
            new_nullable: Some(false),
            old_default: None,
            new_default: Some("0".to_string()),
        };

        let stmts = generator.alter_column("users", &field);
        assert_eq!(stmts.len(), 3);
        assert!(
            stmts
                .iter()
                .any(|s| s.contains("ALTER COLUMN \"age\" TYPE BIGINT"))
        );
        assert!(
            stmts
                .iter()
                .any(|s| s.contains("ALTER COLUMN \"age\" SET NOT NULL"))
        );
        assert!(
            stmts
                .iter()
                .any(|s| s.contains("ALTER COLUMN \"age\" SET DEFAULT 0"))
        );
    }

    #[test]
    fn test_create_view() {
        let generator = PostgresSqlGenerator;
        let view = ViewDiff {
            name: "UserStats".to_string(),
            view_name: "user_stats".to_string(),
            sql_query: "SELECT id, COUNT(*) as post_count FROM users GROUP BY id".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: vec![],
            ..Default::default()
        };

        let sql = generator.create_view(&view, false, false);
        assert!(sql.contains("CREATE OR REPLACE VIEW"));
        assert!(sql.contains("user_stats"));
        assert!(sql.contains("SELECT id"));
        assert!(sql.contains("post_count"));
    }

    #[test]
    fn test_create_materialized_view() {
        let generator = PostgresSqlGenerator;
        let view = ViewDiff {
            name: "UserStats".to_string(),
            view_name: "user_stats".to_string(),
            sql_query: "SELECT id, COUNT(*) as post_count FROM users GROUP BY id".to_string(),
            is_materialized: true,
            refresh_interval: Some("1h".to_string()),
            fields: vec![],
            ..Default::default()
        };

        let sql = generator.create_view(&view, false, false);
        assert!(sql.contains("CREATE MATERIALIZED VIEW"));
        assert!(sql.contains("user_stats"));
        assert!(!sql.contains("OR REPLACE")); // Materialized views don't support OR REPLACE
    }

    #[test]
    fn test_drop_view() {
        let generator = PostgresSqlGenerator;

        let sql = generator.drop_view_of_either_kind("user_stats");
        assert!(sql.contains("DROP VIEW IF EXISTS \"user_stats\";"));
        assert!(sql.contains("DROP MATERIALIZED VIEW \"user_stats\";"));
        assert!(!sql.contains("CASCADE"));
    }

    #[test]
    fn test_refresh_materialized_view() {
        let generator = PostgresSqlGenerator;

        let sql = generator.refresh_materialized_view("user_stats", false);
        assert!(sql.contains("REFRESH MATERIALIZED VIEW"));
        assert!(sql.contains("user_stats"));
        assert!(!sql.contains("CONCURRENTLY"));

        let sql_concurrent = generator.refresh_materialized_view("user_stats", true);
        assert!(sql_concurrent.contains("CONCURRENTLY"));
    }

    #[test]
    fn test_generate_with_views() {
        use crate::diff::SchemaDiff;

        let generator = PostgresSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.create_views.push(ViewDiff {
            name: "ActiveUsers".to_string(),
            view_name: "active_users".to_string(),
            sql_query: "SELECT * FROM users WHERE active = true".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: vec![],
            ..Default::default()
        });

        let sql = generator.generate(&diff);
        assert!(!sql.is_empty());
        assert!(sql.up.contains("CREATE OR REPLACE VIEW"));
        assert!(sql.up.contains("active_users"));
        assert!(sql.down.contains("DROP VIEW"));
    }

    // ==================== MySQL Generator Tests ====================

    /// The `;` ending a view's statement is never inside a comment its SQL
    /// ends with, in any dialect.
    #[test]
    fn test_create_view_sql_ending_in_a_comment() {
        let view = ViewDiff {
            name: "V".to_string(),
            view_name: "v".to_string(),
            sql_query: "SELECT 1 AS id -- tail".to_string(),
            ..Default::default()
        };
        let postgres = PostgresSqlGenerator.create_view(&view, false, false);
        assert!(postgres.contains("SELECT 1 AS id;"), "{postgres}");
        for sql in [
            MySqlGenerator.create_view(&view),
            SqliteGenerator.create_view(&view),
            MssqlGenerator.create_view(&view),
            DuckDbSqlGenerator.create_view(&view),
        ] {
            assert!(sql.contains("-- tail\n;"), "{sql}");
        }
    }

    #[test]
    fn test_mysql_create_view() {
        let generator = MySqlGenerator;
        let view = ViewDiff {
            name: "UserStats".to_string(),
            view_name: "user_stats".to_string(),
            sql_query: "SELECT id, COUNT(*) as post_count FROM users GROUP BY id".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: vec![],
            ..Default::default()
        };

        let sql = generator.create_view(&view);
        assert!(sql.contains("CREATE OR REPLACE VIEW"));
        assert!(sql.contains("`user_stats`"));
        assert!(sql.contains("SELECT id"));
    }

    #[test]
    fn test_mysql_drop_view() {
        let generator = MySqlGenerator;
        let sql = generator.drop_view("user_stats");
        assert!(sql.contains("DROP VIEW IF EXISTS"));
        assert!(sql.contains("`user_stats`"));
    }

    #[test]
    fn test_mysql_generate_with_views() {
        use crate::diff::SchemaDiff;

        let generator = MySqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.create_views.push(ViewDiff {
            name: "ActiveUsers".to_string(),
            view_name: "active_users".to_string(),
            sql_query: "SELECT * FROM users WHERE active = 1".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: vec![],
            ..Default::default()
        });

        let sql = generator.generate(&diff);
        assert!(!sql.is_empty());
        assert!(sql.up.contains("CREATE OR REPLACE VIEW"));
        assert!(sql.up.contains("`active_users`"));
        assert!(sql.down.contains("DROP VIEW"));
    }

    #[test]
    fn test_mysql_create_table() {
        let generator = MySqlGenerator;
        let model = ModelDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            fields: vec![FieldDiff {
                name: "id".to_string(),
                column_name: "id".to_string(),
                sql_type: "INTEGER".to_string(),
                nullable: false,
                default: None,
                is_primary_key: true,
                is_auto_increment: true,
                is_unique: false,
                vector: None,
                enum_name: None,
                generated: None,
            }],
            primary_key: vec!["id".to_string()],
            primary_key_name: None,
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            comments: Vec::new(),
        };

        let sql = generator.create_table(&model);
        assert!(sql.contains("CREATE TABLE `users`"));
        assert!(sql.contains("AUTO_INCREMENT"));
        assert!(sql.contains("ENGINE=InnoDB"));
    }

    #[test]
    fn test_mysql_alter_column_nullable_and_default() {
        let generator = MySqlGenerator;

        // Nullability change only: MODIFY reissues the full definition using
        // the old type from the diff.
        let nullable_only = FieldAlterDiff {
            name: "email".to_string(),
            column_name: "email".to_string(),
            old_type: Some("VARCHAR(255)".to_string()),
            new_type: None,
            old_nullable: Some(false),
            new_nullable: Some(true),
            old_default: None,
            new_default: None,
        };
        let stmts = generator.alter_column("users", &nullable_only);
        assert_eq!(stmts.len(), 1);
        assert_eq!(
            stmts[0],
            "ALTER TABLE `users` MODIFY COLUMN `email` VARCHAR(255) NULL;"
        );

        // Type + nullability + default folded into one MODIFY COLUMN.
        let full = FieldAlterDiff {
            name: "age".to_string(),
            column_name: "age".to_string(),
            old_type: Some("INTEGER".to_string()),
            new_type: Some("BIGINT".to_string()),
            old_nullable: Some(true),
            new_nullable: Some(false),
            old_default: None,
            new_default: Some("0".to_string()),
        };
        let stmts = generator.alter_column("users", &full);
        assert_eq!(stmts.len(), 1);
        assert_eq!(
            stmts[0],
            "ALTER TABLE `users` MODIFY COLUMN `age` BIGINT NOT NULL DEFAULT 0;"
        );

        // No type information at all: limitation comment instead of SQL.
        let no_type = FieldAlterDiff {
            name: "email".to_string(),
            column_name: "email".to_string(),
            old_type: None,
            new_type: None,
            old_nullable: Some(false),
            new_nullable: Some(true),
            old_default: None,
            new_default: None,
        };
        let stmts = generator.alter_column("users", &no_type);
        assert_eq!(stmts.len(), 1);
        assert!(stmts[0].starts_with("--"));
    }

    #[test]
    fn test_mysql_alter_column_type_only_preserves_not_null() {
        // Type-only change on a NOT NULL column, end-to-end through the
        // differ: new_nullable is None (unchanged), so the generator must
        // fall back to old_nullable — MODIFY COLUMN treats an omitted
        // NULL/NOT NULL clause as nullable.
        let source = prax_schema::validate_schema(
            r#"
            model Widget {
                id     Int @id
                rating Int
            }
            "#,
        )
        .unwrap();
        let target = prax_schema::validate_schema(
            r#"
            model Widget {
                id     Int    @id
                rating BigInt
            }
            "#,
        )
        .unwrap();

        let diff = crate::diff::SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        let sql = MySqlGenerator.generate(&diff);

        assert!(
            sql.up
                .contains("ALTER TABLE `Widget` MODIFY COLUMN `rating` BIGINT NOT NULL;"),
            "actual up SQL: {}",
            sql.up
        );
    }

    // ==================== SQLite Generator Tests ====================

    #[test]
    fn test_sqlite_create_view() {
        let generator = SqliteGenerator;
        let view = ViewDiff {
            name: "UserStats".to_string(),
            view_name: "user_stats".to_string(),
            sql_query: "SELECT id, COUNT(*) as post_count FROM users GROUP BY id".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: vec![],
            ..Default::default()
        };

        let sql = generator.create_view(&view);
        assert!(sql.contains("CREATE VIEW IF NOT EXISTS"));
        assert!(sql.contains("\"user_stats\""));
        assert!(sql.contains("SELECT id"));
    }

    #[test]
    fn test_sqlite_drop_view() {
        let generator = SqliteGenerator;
        let sql = generator.drop_view("user_stats");
        assert!(sql.contains("DROP VIEW IF EXISTS"));
        assert!(sql.contains("\"user_stats\""));
    }

    #[test]
    fn test_sqlite_generate_with_views() {
        use crate::diff::SchemaDiff;

        let generator = SqliteGenerator;
        let mut diff = SchemaDiff::default();
        diff.create_views.push(ViewDiff {
            name: "ActiveUsers".to_string(),
            view_name: "active_users".to_string(),
            sql_query: "SELECT * FROM users WHERE active = 1".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: vec![],
            ..Default::default()
        });

        let sql = generator.generate(&diff);
        assert!(!sql.is_empty());
        assert!(sql.up.contains("CREATE VIEW IF NOT EXISTS"));
        assert!(sql.up.contains("\"active_users\""));
        assert!(sql.down.contains("DROP VIEW"));
    }

    #[test]
    fn test_sqlite_create_table_with_autoincrement() {
        let generator = SqliteGenerator;
        let model = ModelDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            fields: vec![FieldDiff {
                name: "id".to_string(),
                column_name: "id".to_string(),
                sql_type: "INTEGER".to_string(),
                nullable: false,
                default: None,
                is_primary_key: true,
                is_auto_increment: true,
                is_unique: false,
                vector: None,
                enum_name: None,
                generated: None,
            }],
            primary_key: vec!["id".to_string()],
            primary_key_name: None,
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            comments: Vec::new(),
        };

        let sql = generator.create_table(&model);
        assert!(sql.contains("CREATE TABLE \"users\""));
        assert!(sql.contains("INTEGER PRIMARY KEY"));
    }

    #[test]
    fn test_sqlite_drop_table_generates_warning() {
        let generator = SqliteGenerator;
        let mut diff = SchemaDiff::default();
        diff.drop_models.push("users".to_string());

        let sql = generator.generate(&diff);
        assert_eq!(sql.warnings.len(), 1);
        assert!(sql.warnings[0].contains("users"));
        assert!(sql.warnings[0].to_lowercase().contains("drop"));
        assert!(sql.warnings[0].to_lowercase().contains("data"));
    }

    #[test]
    fn test_sqlite_drop_column_generates_warning() {
        let generator = SqliteGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: vec!["email".to_string(), "phone".to_string()],
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        assert_eq!(sql.warnings.len(), 2);
        assert!(sql.warnings[0].contains("email"));
        assert!(sql.warnings[0].contains("users"));
        assert!(sql.warnings[0].to_lowercase().contains("drop"));
        assert!(sql.warnings[1].contains("phone"));
        assert!(sql.warnings[1].contains("users"));
    }

    #[test]
    fn test_sqlite_alter_column_type_generates_warning() {
        let generator = SqliteGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: Vec::new(),
            alter_fields: vec![
                FieldAlterDiff {
                    name: "age".to_string(),
                    column_name: "age".to_string(),
                    old_type: Some("INTEGER".to_string()),
                    new_type: Some("TEXT".to_string()),
                    old_nullable: None,
                    new_nullable: None,
                    old_default: None,
                    new_default: None,
                },
                FieldAlterDiff {
                    name: "email".to_string(),
                    column_name: "email".to_string(),
                    old_type: None,
                    new_type: None,
                    old_nullable: Some(true),
                    new_nullable: Some(false),
                    old_default: None,
                    new_default: None,
                },
            ],
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        // The type change, and the nullability change SQLite cannot apply.
        assert_eq!(sql.warnings.len(), 2, "{:?}", sql.warnings);
        assert!(sql.warnings[0].contains("age"));
        assert!(sql.warnings[0].contains("users"));
        assert!(sql.warnings[0].contains("reverse migration"));
        assert!(sql.warnings[0].contains("incompatible"));
        assert!(sql.warnings[1].contains("email") && sql.warnings[1].contains("not applied"));
    }

    #[test]
    fn test_sqlite_add_column_generates_sql() {
        let generator = SqliteGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: vec![FieldDiff {
                name: "age".to_string(),
                column_name: "age".to_string(),
                sql_type: "INTEGER".to_string(),
                nullable: false,
                default: Some("0".to_string()),
                is_primary_key: false,
                is_auto_increment: false,
                is_unique: false,
                vector: None,
                enum_name: None,
                generated: None,
            }],
            drop_fields: Vec::new(),
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        assert!(
            sql.up
                .contains("ALTER TABLE \"users\" ADD COLUMN \"age\" INTEGER NOT NULL DEFAULT 0;"),
            "actual:\n{}",
            sql.up
        );
    }

    #[test]
    fn test_sqlite_drop_column_generates_sql() {
        let generator = SqliteGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: vec!["email".to_string()],
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        assert!(
            sql.up
                .contains("ALTER TABLE \"users\" DROP COLUMN \"email\";"),
            "actual:\n{}",
            sql.up
        );
        // The data-loss warning is still emitted alongside the SQL.
        assert!(
            sql.warnings
                .iter()
                .any(|w| w.contains("email") && w.contains("data in this column will be lost"))
        );
    }

    #[test]
    fn test_sqlite_string_default_containing_true_is_preserved() {
        let generator = SqliteGenerator;
        let field = FieldDiff {
            name: "motto".to_string(),
            column_name: "motto".to_string(),
            sql_type: "TEXT".to_string(),
            nullable: true,
            default: Some("'TRUE NORTH'".to_string()),
            is_primary_key: false,
            is_auto_increment: false,
            is_unique: false,
            vector: None,
            enum_name: None,
            generated: None,
        };

        let sql = generator.column_definition(&field);
        assert!(sql.contains("DEFAULT 'TRUE NORTH'"), "actual: {}", sql);
        assert!(!sql.contains("1 NORTH"), "actual: {}", sql);

        // An exact TRUE token is still rewritten to 1.
        let bool_field = FieldDiff {
            name: "active".to_string(),
            column_name: "active".to_string(),
            sql_type: "BOOLEAN".to_string(),
            nullable: true,
            default: Some("TRUE".to_string()),
            is_primary_key: false,
            is_auto_increment: false,
            is_unique: false,
            vector: None,
            enum_name: None,
            generated: None,
        };
        let sql = generator.column_definition(&bool_field);
        assert!(sql.contains("DEFAULT 1"), "actual: {}", sql);
    }

    #[test]
    fn test_sqlite_multiple_warnings() {
        let generator = SqliteGenerator;
        let mut diff = SchemaDiff::default();

        // Drop a table
        diff.drop_models.push("old_table".to_string());

        // Alter a table with drop column and type change
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: vec!["deprecated_field".to_string()],
            alter_fields: vec![FieldAlterDiff {
                name: "status".to_string(),
                column_name: "status".to_string(),
                old_type: Some("INTEGER".to_string()),
                new_type: Some("TEXT".to_string()),
                old_nullable: None,
                new_nullable: None,
                old_default: None,
                new_default: None,
            }],
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        // Should have 3 warnings: 1 drop table, 1 drop column, 1 type change
        assert_eq!(sql.warnings.len(), 3);

        // Find each warning type
        let drop_table_warning = sql.warnings.iter().find(|w| w.contains("old_table"));
        let drop_column_warning = sql.warnings.iter().find(|w| w.contains("deprecated_field"));
        let type_change_warning = sql
            .warnings
            .iter()
            .find(|w| w.contains("reverse migration"));

        assert!(drop_table_warning.is_some());
        assert!(drop_column_warning.is_some());
        assert!(type_change_warning.is_some());
    }

    #[test]
    fn test_sqlite_generator_emits_virtual_table_for_single_vector_field() {
        use crate::diff::{
            FieldDiff, ModelDiff, SchemaDiff, VectorColumnInfo, VectorDistanceMetric,
            VectorElementType, VectorIndexKind,
        };

        let mut diff = SchemaDiff::default();
        diff.create_models.push(ModelDiff {
            name: "Document".to_string(),
            table_name: "documents".to_string(),
            fields: vec![
                FieldDiff {
                    name: "id".to_string(),
                    column_name: "id".to_string(),
                    sql_type: "INTEGER".to_string(),
                    nullable: false,
                    default: None,
                    is_primary_key: true,
                    is_auto_increment: true,
                    is_unique: false,
                    vector: None,
                    enum_name: None,
                    generated: None,
                },
                FieldDiff {
                    name: "embedding".to_string(),
                    column_name: "embedding".to_string(),
                    sql_type: "BLOB".to_string(),
                    nullable: false,
                    default: None,
                    is_primary_key: false,
                    is_auto_increment: false,
                    is_unique: false,
                    vector: Some(VectorColumnInfo {
                        dimensions: 1536,
                        element_type: VectorElementType::Float4,
                        metric: VectorDistanceMetric::Cosine,
                        index: Some(VectorIndexKind::Hnsw),
                    }),
                    enum_name: None,
                    generated: None,
                },
            ],
            primary_key: vec!["id".to_string()],
            primary_key_name: None,
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = SqliteGenerator.generate(&diff);

        // Main table should NOT contain the vector column.
        assert!(sql.up.contains("CREATE TABLE \"documents\""));
        assert!(!sql.up.contains("\"embedding\" BLOB"));

        // A companion virtual table in sqlite-vector-rs syntax should appear.
        assert!(sql.up.contains(
            "CREATE VIRTUAL TABLE \"documents_embedding_vectors\" USING vector(\
             dim=1536, type=float4, metric=cosine, mode=hnsw);"
        ));
        assert!(!sql.up.contains("rowid_column"));

        // Down migration drops the virtual table before the main table.
        let vt_pos = sql
            .down
            .find("DROP TABLE IF EXISTS \"documents_embedding_vectors\"")
            .unwrap();
        let mt_pos = sql.down.find("DROP TABLE IF EXISTS \"documents\"").unwrap();
        assert!(vt_pos < mt_pos);
    }

    #[test]
    fn test_sqlite_generator_emits_one_virtual_table_per_vector_column() {
        use crate::diff::{
            FieldDiff, ModelDiff, SchemaDiff, VectorColumnInfo, VectorDistanceMetric,
            VectorElementType, VectorIndexKind,
        };

        let mut diff = SchemaDiff::default();
        diff.create_models.push(ModelDiff {
            name: "Document".to_string(),
            table_name: "documents".to_string(),
            fields: vec![
                FieldDiff {
                    name: "id".to_string(),
                    column_name: "id".to_string(),
                    sql_type: "INTEGER".to_string(),
                    nullable: false,
                    default: None,
                    is_primary_key: true,
                    is_auto_increment: true,
                    is_unique: false,
                    vector: None,
                    enum_name: None,
                    generated: None,
                },
                FieldDiff {
                    name: "embedding".to_string(),
                    column_name: "embedding".to_string(),
                    sql_type: "BLOB".to_string(),
                    nullable: false,
                    default: None,
                    is_primary_key: false,
                    is_auto_increment: false,
                    is_unique: false,
                    vector: Some(VectorColumnInfo {
                        dimensions: 1536,
                        element_type: VectorElementType::Float4,
                        metric: VectorDistanceMetric::Cosine,
                        index: Some(VectorIndexKind::Hnsw),
                    }),
                    enum_name: None,
                    generated: None,
                },
                FieldDiff {
                    name: "summary_vec".to_string(),
                    column_name: "summary_vec".to_string(),
                    sql_type: "BLOB".to_string(),
                    nullable: false,
                    default: None,
                    is_primary_key: false,
                    is_auto_increment: false,
                    is_unique: false,
                    vector: Some(VectorColumnInfo {
                        dimensions: 384,
                        element_type: VectorElementType::Float4,
                        metric: VectorDistanceMetric::Cosine,
                        index: Some(VectorIndexKind::Hnsw),
                    }),
                    enum_name: None,
                    generated: None,
                },
            ],
            primary_key: vec!["id".to_string()],
            primary_key_name: None,
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = SqliteGenerator.generate(&diff);

        // sqlite-vector-rs holds one vector per row: one table per field.
        assert!(sql.up.contains(
            "CREATE VIRTUAL TABLE \"documents_embedding_vectors\" USING vector(\
             dim=1536, type=float4, metric=cosine, mode=hnsw);"
        ));
        assert!(sql.up.contains(
            "CREATE VIRTUAL TABLE \"documents_summary_vec_vectors\" USING vector(\
             dim=384, type=float4, metric=cosine, mode=hnsw);"
        ));
        assert!(
            sql.down
                .contains("DROP TABLE IF EXISTS \"documents_embedding_vectors\";")
        );
        assert!(
            sql.down
                .contains("DROP TABLE IF EXISTS \"documents_summary_vec_vectors\";")
        );
    }

    #[test]
    fn test_sqlite_generator_without_vector_fields_produces_no_virtual_table() {
        use crate::diff::{FieldDiff, ModelDiff, SchemaDiff};

        let mut diff = SchemaDiff::default();
        diff.create_models.push(ModelDiff {
            name: "Document".to_string(),
            table_name: "documents".to_string(),
            fields: vec![FieldDiff {
                name: "id".to_string(),
                column_name: "id".to_string(),
                sql_type: "INTEGER".to_string(),
                nullable: false,
                default: None,
                is_primary_key: true,
                is_auto_increment: true,
                is_unique: false,
                vector: None,
                enum_name: None,
                generated: None,
            }],
            primary_key: vec!["id".to_string()],
            primary_key_name: None,
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = SqliteGenerator.generate(&diff);
        assert!(!sql.up.contains("USING vector"));
    }

    // ==================== MSSQL Generator Tests ====================

    #[test]
    fn test_mssql_create_view() {
        let generator = MssqlGenerator;
        let view = ViewDiff {
            name: "UserStats".to_string(),
            view_name: "user_stats".to_string(),
            sql_query: "SELECT id, COUNT(*) as post_count FROM users GROUP BY id".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: vec![],
            ..Default::default()
        };

        let sql = generator.create_view(&view);
        assert!(sql.contains("CREATE OR ALTER VIEW"));
        assert!(sql.contains("[user_stats]"));
        assert!(sql.contains("SELECT id"));
    }

    #[test]
    fn test_mssql_create_indexed_view() {
        let generator = MssqlGenerator;
        let view = ViewDiff {
            name: "UserStats".to_string(),
            view_name: "user_stats".to_string(),
            sql_query: "SELECT id, COUNT(*) as post_count FROM users GROUP BY id".to_string(),
            is_materialized: true,
            refresh_interval: None,
            fields: vec![],
            ..Default::default()
        };

        let sql = generator.create_view(&view);
        assert!(sql.contains("WITH SCHEMABINDING"));
        assert!(sql.contains("[user_stats]"));
        // Should include comment about clustered index
        assert!(sql.contains("CLUSTERED INDEX"));
    }

    #[test]
    fn test_mssql_drop_view() {
        let generator = MssqlGenerator;
        let sql = generator.drop_view("user_stats", false);
        assert!(sql.contains("DROP VIEW IF EXISTS"));
        assert!(sql.contains("[user_stats]"));
    }

    #[test]
    fn test_mssql_generate_with_views() {
        use crate::diff::SchemaDiff;

        let generator = MssqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.create_views.push(ViewDiff {
            name: "ActiveUsers".to_string(),
            view_name: "active_users".to_string(),
            sql_query: "SELECT * FROM users WHERE active = 1".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: vec![],
            ..Default::default()
        });

        let sql = generator.generate(&diff);
        assert!(!sql.is_empty());
        assert!(sql.up.contains("CREATE OR ALTER VIEW"));
        assert!(sql.up.contains("[active_users]"));
        assert!(sql.down.contains("DROP VIEW"));
    }

    #[test]
    fn test_mssql_create_table() {
        let generator = MssqlGenerator;
        let model = ModelDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            fields: vec![FieldDiff {
                name: "id".to_string(),
                column_name: "id".to_string(),
                sql_type: "INTEGER".to_string(),
                nullable: false,
                default: None,
                is_primary_key: true,
                is_auto_increment: true,
                is_unique: false,
                vector: None,
                enum_name: None,
                generated: None,
            }],
            primary_key: vec!["id".to_string()],
            primary_key_name: None,
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            comments: Vec::new(),
        };

        let sql = generator.create_table(&model);
        assert!(sql.contains("CREATE TABLE [users]"));
        assert!(sql.contains("IDENTITY(1,1)"));
        assert!(sql.contains("[PK_users]"));
    }

    #[test]
    fn test_mssql_alter_column_nullable_and_default() {
        let generator = MssqlGenerator;

        // Nullability change only: T-SQL ALTER COLUMN requires the type,
        // taken from old_type when the type itself is unchanged.
        let nullable_only = FieldAlterDiff {
            name: "email".to_string(),
            column_name: "email".to_string(),
            old_type: Some("NVARCHAR(MAX)".to_string()),
            new_type: None,
            old_nullable: Some(false),
            new_nullable: Some(true),
            old_default: None,
            new_default: None,
        };
        let stmts = generator.alter_column("users", &nullable_only, false);
        assert_eq!(stmts.len(), 1);
        assert_eq!(
            stmts[0],
            "ALTER TABLE [users] ALTER COLUMN [email] NVARCHAR(MAX) NULL;"
        );

        // Type + nullability in one ALTER COLUMN.
        let with_type = FieldAlterDiff {
            name: "age".to_string(),
            column_name: "age".to_string(),
            old_type: Some("INT".to_string()),
            new_type: Some("BIGINT".to_string()),
            old_nullable: Some(true),
            new_nullable: Some(false),
            old_default: None,
            new_default: None,
        };
        let stmts = generator.alter_column("users", &with_type, false);
        assert_eq!(stmts.len(), 1);
        assert_eq!(
            stmts[0],
            "ALTER TABLE [users] ALTER COLUMN [age] BIGINT NOT NULL;"
        );

        // New default: any old default constraint is dropped first, then a
        // named one per the DF_<table>_<column> convention is added.
        let with_default = FieldAlterDiff {
            name: "status".to_string(),
            column_name: "status".to_string(),
            old_type: None,
            new_type: None,
            old_nullable: None,
            new_nullable: None,
            old_default: None,
            new_default: Some("0".to_string()),
        };
        let stmts = generator.alter_column("users", &with_default, false);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].contains("sys.default_constraints"), "{}", stmts[0]);
        assert_eq!(
            stmts[1],
            "ALTER TABLE [users] ADD CONSTRAINT [DF_users_status] DEFAULT 0 FOR [status];"
        );
    }

    #[test]
    fn test_mssql_alter_column_type_only_preserves_not_null() {
        // Type-only change on a NOT NULL column, end-to-end through the
        // differ: new_nullable is None (unchanged), so the generator must
        // fall back to old_nullable — ALTER COLUMN treats an omitted
        // NULL/NOT NULL clause as nullable.
        let source = prax_schema::validate_schema(
            r#"
            model Widget {
                id     Int @id
                rating Int
            }
            "#,
        )
        .unwrap();
        let target = prax_schema::validate_schema(
            r#"
            model Widget {
                id     Int    @id
                rating BigInt
            }
            "#,
        )
        .unwrap();

        let diff = crate::diff::SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        let sql = MssqlGenerator.generate(&diff);

        assert!(
            sql.up
                .contains("ALTER TABLE [Widget] ALTER COLUMN [rating] BIGINT NOT NULL;"),
            "actual up SQL: {}",
            sql.up
        );
    }

    #[test]
    fn test_migration_sql_with_warnings() {
        let sql = MigrationSql {
            up: "CREATE TABLE users (id INT);".to_string(),
            down: "DROP TABLE users;".to_string(),
            warnings: vec!["Dropping table 'users' - all data will be lost".to_string()],
            irreversible: Vec::new(),
        };

        assert_eq!(sql.warnings.len(), 1);
        assert!(sql.warnings[0].contains("data will be lost"));
    }

    #[test]
    fn test_mssql_drop_table_generates_warning() {
        let generator = MssqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.drop_models.push("users".to_string());

        let sql = generator.generate(&diff);
        assert_eq!(sql.warnings.len(), 1);
        assert!(sql.warnings[0].contains("users"));
        assert!(sql.warnings[0].to_lowercase().contains("drop"));
        assert!(sql.warnings[0].to_lowercase().contains("data"));
    }

    #[test]
    fn test_mssql_drop_column_generates_warning() {
        let generator = MssqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: vec!["email".to_string(), "phone".to_string()],
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        assert_eq!(sql.warnings.len(), 2);
        assert!(sql.warnings[0].contains("email"));
        assert!(sql.warnings[0].contains("users"));
        assert!(sql.warnings[0].to_lowercase().contains("drop"));
        assert!(sql.warnings[1].contains("phone"));
        assert!(sql.warnings[1].contains("users"));
    }

    #[test]
    fn test_mssql_alter_column_type_generates_warning() {
        let generator = MssqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: Vec::new(),
            alter_fields: vec![
                FieldAlterDiff {
                    name: "age".to_string(),
                    column_name: "age".to_string(),
                    old_type: Some("INTEGER".to_string()),
                    new_type: Some("TEXT".to_string()),
                    old_nullable: None,
                    new_nullable: None,
                    old_default: None,
                    new_default: None,
                },
                FieldAlterDiff {
                    name: "email".to_string(),
                    column_name: "email".to_string(),
                    old_type: None,
                    new_type: None,
                    old_nullable: Some(true),
                    new_nullable: Some(false),
                    old_default: None,
                    new_default: None,
                },
            ],
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        // Should only warn about the type change, not nullable change
        assert_eq!(sql.warnings.len(), 1);
        assert!(sql.warnings[0].contains("age"));
        assert!(sql.warnings[0].contains("users"));
        assert!(sql.warnings[0].contains("reverse migration"));
        assert!(sql.warnings[0].contains("incompatible"));
    }

    #[test]
    fn test_mssql_multiple_warnings() {
        let generator = MssqlGenerator;
        let mut diff = SchemaDiff::default();

        // Drop a table
        diff.drop_models.push("old_table".to_string());

        // Alter a table with drop column and type change
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: vec!["deprecated_field".to_string()],
            alter_fields: vec![FieldAlterDiff {
                name: "status".to_string(),
                column_name: "status".to_string(),
                old_type: Some("INTEGER".to_string()),
                new_type: Some("TEXT".to_string()),
                old_nullable: None,
                new_nullable: None,
                old_default: None,
                new_default: None,
            }],
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        // Should have 3 warnings: 1 drop table, 1 drop column, 1 type change
        assert_eq!(sql.warnings.len(), 3);

        // Find each warning type
        let drop_table_warning = sql.warnings.iter().find(|w| w.contains("old_table"));
        let drop_column_warning = sql.warnings.iter().find(|w| w.contains("deprecated_field"));
        let type_change_warning = sql
            .warnings
            .iter()
            .find(|w| w.contains("reverse migration"));

        assert!(drop_table_warning.is_some());
        assert!(drop_column_warning.is_some());
        assert!(type_change_warning.is_some());
    }

    #[test]
    fn test_migration_sql_no_warnings() {
        let sql = MigrationSql {
            up: "CREATE INDEX idx_email ON users(email);".to_string(),
            down: "DROP INDEX idx_email;".to_string(),
            warnings: Vec::new(),
            irreversible: Vec::new(),
        };

        assert!(sql.warnings.is_empty());
    }

    #[test]
    fn test_sql_has_star_counts_select_list_stars_only() {
        // A select-list star: its columns follow the tables'.
        assert!(sql_has_star("SELECT * FROM people"));
        assert!(sql_has_star("select distinct * from people"));
        assert!(sql_has_star("SELECT ALL * FROM people"));
        assert!(sql_has_star("SELECT DISTINCT ON (id) * FROM people"));
        assert!(sql_has_star("SELECT p.* FROM people p"));
        assert!(sql_has_star("SELECT public.people.* FROM public.people"));
        assert!(sql_has_star("SELECT \"P\".* FROM people \"P\""));
        assert!(sql_has_star("SELECT id, * FROM people"));
        assert!(sql_has_star("SELECT 1 AS one, p.* FROM people p"));
        assert!(sql_has_star(
            "WITH x AS (SELECT id FROM people) SELECT * FROM x"
        ));
        assert!(sql_has_star("SELECT id FROM a UNION SELECT * FROM b"));
        // Not one: an aggregate's argument, arithmetic, a string, a
        // comment.
        assert!(!sql_has_star(
            "SELECT count(*)::int AS n FROM public.people"
        ));
        assert!(!sql_has_star("SELECT count(p.*) AS n FROM people p"));
        assert!(!sql_has_star("SELECT id, age * 2 AS twice FROM people"));
        assert!(!sql_has_star("SELECT id, 2 * age AS twice FROM people"));
        assert!(!sql_has_star("SELECT id, 2 * 3 AS six FROM people"));
        assert!(!sql_has_star("SELECT 2*3 AS six"));
        assert!(!sql_has_star("SELECT p.age * p.id AS x FROM people p"));
        assert!(!sql_has_star("SELECT (age) * 2 AS x FROM people"));
        assert!(!sql_has_star("SELECT '*' AS star, id FROM people"));
        assert!(!sql_has_star("SELECT id FROM people -- SELECT *"));
        assert!(!sql_has_star("SELECT id /* * */ FROM people"));
        assert!(!sql_has_star("SELECT $$*$$ AS s"));
        assert!(!sql_has_star("SELECT id FROM people WHERE age * 2 > 10"));
    }

    #[test]
    fn test_sql_has_star_counts_stars_in_select_lists_at_any_depth() {
        // A select list in parentheses: a set operation's arm, a subquery,
        // a `WITH` query, a scalar subquery.
        assert!(sql_has_star(
            "(SELECT * FROM public.people) UNION ALL (SELECT * FROM public.people)"
        ));
        assert!(sql_has_star("(SELECT * FROM public.people)"));
        assert!(sql_has_star(
            "SELECT id FROM a UNION (SELECT p.* FROM public.people p)"
        ));
        assert!(sql_has_star("SELECT id FROM (SELECT * FROM people) s"));
        assert!(sql_has_star(
            "WITH x AS (SELECT * FROM people) SELECT id FROM x"
        ));
        assert!(sql_has_star("SELECT (SELECT * FROM people LIMIT 1) AS one"));
        assert!(sql_has_star(
            "SELECT id FROM t WHERE id IN (SELECT DISTINCT ON (a, (b)) * FROM u)"
        ));
        // A composite's expansion: `(expr).*`.
        assert!(sql_has_star("SELECT (p).* FROM public.people p"));
        assert!(sql_has_star("SELECT id, (f(p.x)).* FROM people p"));
        assert!(sql_has_star("SELECT a.b.c.* FROM a.b.c"));
        // `TABLE name` is `SELECT * FROM name`.
        assert!(sql_has_star("TABLE public.people"));
        assert!(sql_has_star("table people"));
        assert!(sql_has_star("SELECT id, age FROM a UNION ALL TABLE b"));
        assert!(sql_has_star("WITH x AS (TABLE people) SELECT id FROM x"));
        // A clause keyword inside an aggregate or window call, or after
        // `WITHIN`, does not end the select list.
        assert!(sql_has_star(
            "SELECT mode() WITHIN GROUP (ORDER BY age) AS m, * FROM people GROUP BY id"
        ));
        assert!(sql_has_star(
            "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY age), p.* FROM people p GROUP BY p.id"
        ));
        assert!(sql_has_star(
            "SELECT count(*) FILTER (WHERE age > 1) AS n, p.* FROM people p GROUP BY p.id"
        ));
        assert!(sql_has_star(
            "SELECT rank() OVER (PARTITION BY age ORDER BY id) AS r, * FROM people"
        ));
        // A keyword after `.` or `AS` is an identifier, not a clause.
        assert!(sql_has_star("SELECT p.order AS o, p.* FROM people p"));
        assert!(sql_has_star("SELECT id AS limit, * FROM people"));
        assert!(sql_has_star("SELECT id AS from, p.* FROM people p"));
        assert!(sql_has_star("SELECT t.from, * FROM t"));
        assert!(sql_has_star("SELECT a.into, b.* FROM a, b"));
        assert!(sql_has_star("SELECT id AS group, x.where, * FROM x"));
    }

    #[test]
    fn test_sql_has_star_ignores_stars_outside_select_lists() {
        // A `.*` after the select list.
        assert!(!sql_has_star(
            "SELECT id FROM people p WHERE p.* IS NOT NULL"
        ));
        assert!(!sql_has_star("SELECT id FROM people p ORDER BY p.*"));
        assert!(!sql_has_star("SELECT p.id FROM people p GROUP BY p.*"));
        assert!(!sql_has_star(
            "SELECT id FROM people p GROUP BY id HAVING count(p.*) > 1"
        ));
        // A function's argument or arithmetic, at any depth.
        assert!(!sql_has_star(
            "SELECT id FROM (SELECT count(*) AS n FROM t) s"
        ));
        assert!(!sql_has_star(
            "SELECT id FROM t WHERE (SELECT count(*) FROM u) > 0"
        ));
        assert!(!sql_has_star(
            "SELECT x FROM t WHERE x IN (SELECT y * 2 FROM u)"
        ));
        assert!(!sql_has_star("SELECT (SELECT max(a) FROM u) * 2 AS x"));
        assert!(!sql_has_star(
            "SELECT CASE WHEN a THEN 1 END * 2 AS x FROM t"
        ));
        assert!(!sql_has_star("SELECT row(p.*) AS r FROM people p"));
        assert!(!sql_has_star("SELECT a = ALL (b) * 2 AS x FROM t"));
        assert!(!sql_has_star(
            "SELECT a IS DISTINCT FROM b AS d, 2 * 3 AS six FROM t"
        ));
        // Nothing in a string, quoted identifier, dollar-quoted string or
        // comment, block comments nesting as PostgreSQL's do.
        assert!(!sql_has_star("SELECT /* /* */ * */ id FROM t"));
        assert!(!sql_has_star("SELECT /* a /* b */ c */ id FROM t /* * */"));
        assert!(!sql_has_star("SELECT id FROM t -- (SELECT *)"));
        assert!(!sql_has_star("SELECT 'TABLE t' AS s, '(SELECT *)' AS x"));
        assert!(!sql_has_star("SELECT E'\\' *' AS s"));
        assert!(!sql_has_star("SELECT $q$ (SELECT * FROM t) $q$ AS s"));
        assert!(!sql_has_star("SELECT \"*\" FROM t"));
        assert!(!sql_has_star("SELECT \"table\" FROM t"));
        // A keyword after `.` or `AS` is an identifier.
        assert!(!sql_has_star("SELECT 1 AS table FROM t"));
        assert!(!sql_has_star("SELECT t.table FROM t"));
        assert!(!sql_has_star("SELECT t.select * 2 AS x FROM t"));
        assert!(!sql_has_star("SELECT 1 AS select, t.all * 2 AS x FROM t"));
        assert!(!sql_has_star("SELECT 1 AS distinct, 2 * 3 AS six"));
    }

    #[test]
    fn test_sql_references_finds_identifiers_only() {
        assert!(sql_references("SELECT id FROM a_view", "a_view"));
        assert!(sql_references("SELECT id FROM A_VIEW", "a_view"));
        assert!(sql_references("SELECT id FROM s.\"a_view\" x", "a_view"));
        assert!(sql_references("SELECT * FROM \"AView\"", "AView"));
        assert!(!sql_references("SELECT * FROM AView", "AView"));
        assert!(!sql_references(
            "SELECT 'a_view' -- a_view\n/* a_view */",
            "a_view"
        ));
        assert!(!sql_references("SELECT $x$ a_view $x$, $1", "a_view"));
        assert!(!sql_references("SELECT id FROM a_view2", "a_view"));
    }

    /// Only a relation the SQL reads counts: a name after `FROM`, `JOIN`
    /// or a comma of a `FROM` list (in a subquery too), quoted or not,
    /// qualified or not. A column, alias, function or string that shares
    /// the name does not.
    #[test]
    fn test_sql_references_only_relations_read() {
        let reads = |sql: &str| sql_references(sql, "totals");
        // Columns and qualifiers named like the view.
        assert!(!reads("SELECT totals FROM items"));
        assert!(!reads("SELECT i.totals, \"totals\" FROM items i"));
        assert!(!reads("SELECT totals.x FROM items AS totals"));
        assert!(!reads("SELECT * FROM items WHERE totals > 0"));
        // A function, and an alias.
        assert!(!reads("SELECT * FROM totals(1)"));
        assert!(!reads("SELECT * FROM items totals JOIN other ON true"));
        // A string, a quoted name of another case, an escaped string.
        assert!(!reads("SELECT 'FROM totals' FROM items"));
        assert!(!reads("SELECT 1 FROM \"Totals\""));
        assert!(!reads("SELECT E'\\' FROM totals' FROM items"));
        // Relations read.
        assert!(reads("SELECT * FROM totals"));
        assert!(reads("SELECT * FROM app.totals t"));
        assert!(reads("SELECT * FROM \"app\".\"totals\""));
        assert!(reads("SELECT * FROM ONLY totals"));
        assert!(reads(
            "SELECT * FROM items i LEFT OUTER JOIN totals t ON t.id = i.id"
        ));
        assert!(reads("SELECT * FROM items, other AS o, totals"));
        assert!(reads("SELECT * FROM items i JOIN b ON f(i.a, b.a), totals"));
        assert!(reads(
            "SELECT * FROM items WHERE id IN (SELECT id FROM totals)"
        ));
        assert!(reads("SELECT * FROM (SELECT 1 FROM totals) s"));
        // A comma after the `FROM` list is no relation list.
        assert!(!reads("SELECT (SELECT 1 FROM items), totals FROM other"));
        assert!(!reads("SELECT * FROM items ORDER BY a, totals"));
    }

    /// `FROM` inside a function call's parentheses (`EXTRACT(x FROM col)`,
    /// `TRIM(BOTH FROM col)`, `SUBSTRING(s FROM 1)`, `OVERLAY(... FROM
    /// ...)`) and `IS [NOT] DISTINCT FROM` read no relation; a subquery's
    /// `FROM` still does.
    #[test]
    fn test_sql_references_ignores_from_in_function_calls() {
        let reads = |sql: &str| sql_references(sql, "totals");
        assert!(!reads("SELECT EXTRACT(year FROM totals) FROM items"));
        assert!(!reads("SELECT extract(epoch FROM totals.at) FROM items"));
        assert!(!reads("SELECT TRIM(BOTH FROM totals) FROM items"));
        assert!(!reads("SELECT TRIM(LEADING 'x' FROM totals) FROM items"));
        assert!(!reads("SELECT SUBSTRING(name FROM totals) FROM items"));
        assert!(!reads(
            "SELECT OVERLAY(name PLACING 'x' FROM totals FOR 2) FROM items"
        ));
        assert!(!reads("SELECT a IS DISTINCT FROM totals FROM items"));
        assert!(!reads(
            "SELECT * FROM items WHERE a IS NOT DISTINCT FROM totals"
        ));
        assert!(!reads(
            "SELECT coalesce(EXTRACT(day FROM totals), 0) FROM items"
        ));
        // A subquery inside a call still reads its relation, as does the
        // `FROM` after a call.
        assert!(reads("SELECT coalesce((SELECT max(id) FROM totals), 0)"));
        assert!(reads("SELECT EXTRACT(year FROM at) FROM totals"));
        assert!(reads(
            "SELECT * FROM items WHERE EXISTS (SELECT 1 FROM totals)"
        ));
    }

    /// A dropped view's kind is not known: it is dropped as a materialized
    /// view when the database has one, else as a view.
    #[test]
    fn test_postgres_dropped_view_is_dropped_as_either_kind() {
        let mut diff = SchemaDiff::default();
        diff.drop_views.push("to\"tals".to_string());
        let up = PostgresSqlGenerator.generate(&diff).up;
        assert_eq!(
            up,
            "DO $prax$ BEGIN IF (SELECT relkind FROM pg_class WHERE oid = \
             to_regclass('\"to\"\"tals\"')) = 'm' THEN DROP MATERIALIZED VIEW \"to\"\"tals\"; \
             ELSE DROP VIEW IF EXISTS \"to\"\"tals\"; END IF; END $prax$;"
        );
    }

    /// With the database's view dependencies, the views dropped and the
    /// old form of those recreated are dropped together, each before the
    /// views it reads (an undeclared view a recreated one reads goes
    /// after it), and none with `CASCADE`: a dependant left behind fails
    /// the migration instead of being dropped with it.
    #[test]
    fn test_postgres_view_drops_follow_the_database_dependencies() {
        let mut diff = SchemaDiff::default();
        diff.drop_views.push("base".to_string());
        diff.alter_views.push(ViewDiff {
            name: "Top".to_string(),
            view_name: "top".to_string(),
            sql_query: "SELECT 1 AS id".to_string(),
            ..Default::default()
        });
        diff.view_dependencies = vec![ViewDependency {
            view: "top".to_string(),
            relation: "base".to_string(),
            column: Some("id".to_string()),
        }];
        let up = PostgresSqlGenerator.generate(&diff).up;
        let at = |needle: &str| up.find(needle).unwrap_or_else(|| panic!("{needle}: {up}"));
        assert!(at("DROP VIEW IF EXISTS \"top\"") < at("DROP VIEW IF EXISTS \"base\""));
        assert!(!up.contains("CASCADE"), "{up}");
    }

    #[test]
    fn test_view_dependency_order_puts_a_view_after_what_it_reads() {
        let views = [
            ("c", "SELECT * FROM b"),
            ("b", "SELECT * FROM a"),
            ("x", "SELECT 1"),
            ("a", "SELECT 1"),
        ];
        assert_eq!(view_dependency_order(&views), [2, 3, 1, 0]);
        // A cycle falls back to the given order.
        let cycle = [("p", "SELECT * FROM q"), ("q", "SELECT * FROM p")];
        assert_eq!(view_dependency_order(&cycle), [0, 1]);
    }

    /// New and recreated views are created in dependency order and the
    /// altered ones dropped in reverse; each records its SQL in a comment.
    #[test]
    fn test_postgres_views_follow_their_dependencies() {
        let view = |name: &str, sql: &str| ViewDiff {
            name: name.to_string(),
            view_name: name.to_string(),
            sql_query: sql.to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: Vec::new(),
            ..Default::default()
        };
        let mut diff = SchemaDiff::default();
        diff.create_views
            .push(view("b_view", "SELECT id FROM a_view"));
        diff.alter_views
            .push(view("c_view", "SELECT id FROM d_view"));
        diff.alter_views.push(view("d_view", "SELECT id FROM t"));
        diff.create_views
            .push(view("a_view", "SELECT id FROM c_view"));
        let sql = PostgresSqlGenerator.generate(&diff);
        let at = |needle: &str| sql.up.find(needle).unwrap();
        assert!(at("DROP VIEW IF EXISTS \"c_view\"") < at("DROP VIEW IF EXISTS \"d_view\""));
        let creates = [
            at("VIEW \"d_view\" AS"),
            at("VIEW \"c_view\" AS"),
            at("VIEW \"a_view\" AS"),
            at("VIEW \"b_view\" AS"),
        ];
        assert!(creates.windows(2).all(|w| w[0] < w[1]), "{}", sql.up);
        assert!(
            sql.up.contains(
                "DO $prax_view$ DECLARE rel regclass := '\"b_view\"'::regclass; path text := \
                 current_setting('search_path'); viewdef text; \
                 note text := obj_description(rel, 'pg_class'); BEGIN PERFORM \
                 set_config('search_path', 'pg_catalog', true); viewdef := \
                 pg_get_viewdef(rel); PERFORM set_config('search_path', path, true); \
                 note := CASE WHEN note ~ E'^prax:view:v[12]\\n' THEN NULL \
                 ELSE nullif(coalesce(substring(note from E'^(.*)\\nprax:view:v2\\n'), note), '') END; \
                 EXECUTE format('COMMENT ON VIEW %s IS %L', rel, \
                 coalesce(note || E'\\n', '') || E'prax:view:v2\\n' || \
                 json_build_object('sql', 'SELECT id FROM a_view'::text, 'viewdef', \
                 viewdef)::text); END $prax_view$;"
            ),
            "{}",
            sql.up
        );
    }

    /// A materialized view created or recreated gets its indexes after it
    /// (and its comment); one it loses (the schema does not declare it) is
    /// a warning.
    #[test]
    fn test_postgres_materialized_view_indexes_follow_it() {
        let mut diff = SchemaDiff::default();
        let mut index = IndexDiff::new("idx_stats_total", "stats", vec!["total".to_string()]);
        index.unique = true;
        diff.alter_views.push(ViewDiff {
            name: "Stats".to_string(),
            view_name: "stats".to_string(),
            sql_query: "SELECT 1 AS total".to_string(),
            is_materialized: true,
            indexes: vec![index],
            lost_indexes: vec!["stats_hand".to_string()],
            ..Default::default()
        });
        let sql = PostgresSqlGenerator.generate(&diff);
        let at = |needle: &str| {
            sql.up
                .find(needle)
                .unwrap_or_else(|| panic!("{needle}: {}", sql.up))
        };
        assert!(at("CREATE MATERIALIZED VIEW \"stats\" AS") < at("COMMENT ON MATERIALIZED VIEW"));
        assert!(
            at("COMMENT ON MATERIALIZED VIEW")
                < at("CREATE UNIQUE INDEX \"idx_stats_total\" ON \"stats\"")
        );
        assert!(
            sql.warnings.iter().any(|w| w
                == "Recreating materialized view 'stats' drops its index 'stats_hand', which the \
                    schema does not declare"),
            "{:?}",
            sql.warnings
        );
    }

    /// A view whose definition matches the schema's but whose record is
    /// missing or stale gets its comment written again (its text kept,
    /// then the record), and nothing else: it is not dropped or created.
    #[test]
    fn test_postgres_a_views_record_is_written_again_alone() {
        let mut diff = SchemaDiff::default();
        diff.record_views.push(ViewDiff {
            name: "Ids".to_string(),
            view_name: "ids".to_string(),
            sql_query: "SELECT id FROM people".to_string(),
            is_materialized: true,
            ..Default::default()
        });
        let sql = PostgresSqlGenerator.generate(&diff);
        assert!(
            sql.up
                .starts_with("DO $prax_view$ DECLARE rel regclass := '\"ids\"'::regclass;"),
            "{}",
            sql.up
        );
        assert!(
            sql.up.contains(
                "note text := obj_description(rel, 'pg_class'); BEGIN"
            ) && sql.up.contains(
                "format('COMMENT ON MATERIALIZED VIEW %s IS %L', rel, coalesce(note || E'\\n', '') \
                 || E'prax:view:v2\\n' || json_build_object("
            ),
            "{}",
            sql.up
        );
        assert!(
            !sql.up.contains("DROP") && !sql.up.contains("CREATE"),
            "{}",
            sql.up
        );
        assert!(sql.irreversible.is_empty());
        // Nothing to undo, but the migration can be rolled back.
        assert!(sql.down.contains("COMMENT ON"), "{}", sql.down);
    }

    /// A retype `from` -> `to` of column `age` of `people`.
    fn retype(from: &str, to: &str) -> ModelAlterDiff {
        ModelAlterDiff {
            name: "Person".to_string(),
            table_name: "people".to_string(),
            alter_fields: vec![FieldAlterDiff {
                name: "age".to_string(),
                column_name: "age".to_string(),
                old_type: Some(from.to_string()),
                new_type: Some(to.to_string()),
                old_nullable: None,
                new_nullable: None,
                old_default: None,
                new_default: None,
            }],
            ..Default::default()
        }
    }

    /// Widening an integer column (`SMALLINT` -> `INTEGER` -> `BIGINT`) is
    /// undone by narrowing it back, which fails rather than loses a value
    /// that no longer fits; any other type change has no down.
    #[test]
    fn test_postgres_an_integer_widening_is_reversible() {
        for (from, to) in [
            ("INTEGER", "BIGINT"),
            ("SMALLINT", "INTEGER"),
            ("SMALLINT", "BIGINT"),
        ] {
            let mut diff = SchemaDiff::default();
            diff.alter_models.push(retype(from, to));
            let sql = PostgresSqlGenerator.generate(&diff);
            assert!(
                sql.irreversible.is_empty(),
                "{from}: {:?}",
                sql.irreversible
            );
            assert_eq!(
                sql.down,
                format!(
                    "ALTER TABLE \"people\" ALTER COLUMN \"age\" TYPE {from} USING \"age\"::{from};"
                )
            );
        }
        for (from, to) in [
            ("BIGINT", "INTEGER"),
            ("TEXT", "INTEGER"),
            ("INTEGER", "DOUBLE PRECISION"),
        ] {
            let mut diff = SchemaDiff::default();
            diff.alter_models.push(retype(from, to));
            let sql = PostgresSqlGenerator.generate(&diff);
            assert!(sql.down.is_empty(), "{from} -> {to}: {}", sql.down);
            assert_eq!(sql.irreversible.len(), 1, "{from} -> {to}");
        }
    }

    /// A view recreated keeps what is set on it in the database: before it
    /// is dropped, its privileges (`relacl`, column ones too), owner,
    /// options (`reloptions`), column comments and triggers are captured,
    /// in the migration, into a temporary table dropped at commit; after
    /// it (and its indexes) is created again, they are set again. A view
    /// only created, or only dropped, captures nothing.
    #[test]
    fn test_postgres_recreated_views_keep_their_privileges_and_settings() {
        let mut diff = SchemaDiff::default();
        diff.alter_views.push(ViewDiff {
            name: "Adults".to_string(),
            view_name: "adults".to_string(),
            sql_query: "SELECT id FROM people".to_string(),
            ..Default::default()
        });
        diff.create_views.push(ViewDiff {
            name: "Fresh".to_string(),
            view_name: "fresh".to_string(),
            sql_query: "SELECT 1 AS id".to_string(),
            ..Default::default()
        });
        diff.drop_views.push("gone".to_string());
        let up = PostgresSqlGenerator.generate(&diff).up;
        let at = |needle: &str| up.find(needle).unwrap_or_else(|| panic!("{needle}: {up}"));
        assert!(
            at("-- Recreated views keep") < at("CREATE TEMP TABLE IF NOT EXISTS prax_view_state")
        );
        assert!(up.contains("ON COMMIT DROP"), "{up}");
        let capture = at("INSERT INTO pg_temp.prax_view_state");
        assert!(capture < at("DROP VIEW IF EXISTS \"adults\""));
        assert!(
            at("CREATE OR REPLACE VIEW \"adults\" AS")
                < at("FOR r IN SELECT s.statement, s.position FROM pg_temp.prax_view_state")
        );
        for needle in [
            "aclexplode(c.relacl)",
            "aclexplode(a.attacl)",
            "OWNER TO",
            "pg_options_to_table(c.reloptions)",
            "COMMENT ON COLUMN",
            "pg_get_triggerdef(t.oid)",
            "REVOKE ALL ON",
        ] {
            assert!(up.contains(needle), "{needle}: {up}");
        }
        // Only the recreated view's state is captured and set again.
        assert_eq!(
            up.matches("INSERT INTO pg_temp.prax_view_state").count(),
            1,
            "{up}"
        );
        assert_eq!(
            up.matches("FOR r IN SELECT s.statement, s.position FROM pg_temp.prax_view_state")
                .count(),
            1,
            "{up}"
        );
        assert!(up.contains("'\"adults\"'"), "{up}");
    }

    /// The temporary table capturing a recreated view's state needs the
    /// TEMP privilege on the database: without it (42501) the migration
    /// fails with a message naming the privilege and the grant that gives
    /// it, still as 42501.
    #[test]
    fn test_postgres_view_state_capture_says_temp_is_needed() {
        let mut diff = SchemaDiff::default();
        diff.alter_views.push(ViewDiff {
            name: "Adults".to_string(),
            view_name: "adults".to_string(),
            sql_query: "SELECT id FROM people".to_string(),
            ..Default::default()
        });
        let up = PostgresSqlGenerator.generate(&diff).up;
        let create = up
            .find("CREATE TEMP TABLE IF NOT EXISTS prax_view_state")
            .unwrap_or_else(|| panic!("{up}"));
        let handler = up
            .find(
                "EXCEPTION WHEN insufficient_privilege THEN RAISE EXCEPTION USING ERRCODE = \
                 'insufficient_privilege', MESSAGE = format('recreating a view needs the TEMP \
                 privilege on the database (GRANT TEMP ON DATABASE %I TO %I): %s', \
                 current_database(), current_user, SQLERRM);",
            )
            .unwrap_or_else(|| panic!("{up}"));
        assert!(
            up[..create].ends_with("DO $prax_view_state$ BEGIN "),
            "{up}"
        );
        assert!(create < handler, "{up}");
    }

    /// Views recreated around a type change only it reaches (their
    /// previous form known) are recreated by the down too: it captures
    /// and drops the new form, changes the type back, then creates the
    /// previous form and sets its captured state again, so a widening
    /// under views has a down.
    #[test]
    fn test_postgres_views_recreated_around_a_widening_have_a_mirrored_down() {
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(retype("INTEGER", "BIGINT"));
        let view = ViewDiff {
            name: "Adults".to_string(),
            view_name: "adults".to_string(),
            sql_query: "SELECT id, age FROM people".to_string(),
            reached_by: vec![crate::diff::ViewReach::Column {
                table: "people".to_string(),
                column: "age".to_string(),
            }],
            ..Default::default()
        };
        diff.alter_views.push(ViewDiff {
            previous: Some(Box::new(view.clone())),
            ..view
        });
        let sql = PostgresSqlGenerator.generate(&diff);
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        let down = &sql.down;
        let at = |needle: &str| {
            down.find(needle)
                .unwrap_or_else(|| panic!("{needle}: {down}"))
        };
        assert!(at("INSERT INTO pg_temp.prax_view_state") < at("DROP VIEW IF EXISTS \"adults\""));
        assert!(at("DROP VIEW IF EXISTS \"adults\"") < at("TYPE INTEGER"));
        assert!(at("TYPE INTEGER") < at("CREATE OR REPLACE VIEW \"adults\" AS"));
        assert!(
            at("CREATE OR REPLACE VIEW \"adults\" AS")
                < at("FOR r IN SELECT s.statement, s.position FROM pg_temp.prax_view_state")
        );
        // Without its previous form, the recreation has no down.
        let mut blind = diff.clone();
        blind.alter_views[0].previous = None;
        let sql = PostgresSqlGenerator.generate(&blind);
        assert!(sql.down.is_empty(), "{}", sql.down);
    }

    /// A materialized view's index dropped (a unique one too, which fits a
    /// constraint) is dropped with DROP INDEX alone: a materialized view
    /// has no constraints, and `ALTER TABLE` on one fails (42809). Its
    /// down recreates it with CREATE INDEX.
    #[test]
    fn test_postgres_materialized_view_index_drops_are_drop_index_only() {
        let mut diff = SchemaDiff::default();
        let mut unique = IndexDiff::new("stats_id", "stats", vec!["id".to_string()]);
        unique.unique = true;
        assert!(unique.fits_a_constraint());
        diff.drop_view_indexes.push(unique.clone());
        let mut changed = unique.clone();
        changed.columns = vec!["id".to_string(), "total".to_string()];
        diff.create_indexes.push(changed);
        let sql = PostgresSqlGenerator.generate(&diff);
        assert!(!sql.up.contains("ALTER TABLE"), "{}", sql.up);
        assert!(!sql.down.contains("ALTER TABLE"), "{}", sql.down);
        let at = |needle: &str| {
            sql.up
                .find(needle)
                .unwrap_or_else(|| panic!("{needle}: {}", sql.up))
        };
        assert!(
            at("DROP INDEX IF EXISTS \"stats_id\";")
                < at("CREATE UNIQUE INDEX \"stats_id\" ON \"stats\"(\"id\", \"total\");")
        );
        assert!(
            sql.down
                .contains("CREATE UNIQUE INDEX \"stats_id\" ON \"stats\"(\"id\");"),
            "{}",
            sql.down
        );
    }

    /// A view's comment holds someone's text, if any, then prax's record
    /// after its marker line: the SQL as written and PostgreSQL's
    /// definition. Recreated, the view gets its text back before a new
    /// record.
    #[test]
    fn test_view_comments_keep_their_text_before_the_record() {
        let comment = view_comment(
            Some("Monthly\ntotals"),
            "SELECT 'a\"b'",
            "SELECT 'a\"b'::text;",
        );
        assert_eq!(
            parse_view_comment(&comment),
            ViewComment {
                text: Some("Monthly\ntotals".to_string()),
                sql: Some("SELECT 'a\"b'".to_string()),
                viewdef: Some("SELECT 'a\"b'::text;".to_string()),
            }
        );
        let bare = view_comment(None, "SELECT 1", " SELECT 1;");
        assert!(bare.starts_with("prax:view:v2\n{"), "{bare}");
        assert_eq!(parse_view_comment(&bare).text, None);
        assert_eq!(parse_view_comment(&bare).sql.as_deref(), Some("SELECT 1"));
        // Someone's comment alone, and the first form of the record.
        assert_eq!(
            parse_view_comment("hand written"),
            ViewComment {
                text: Some("hand written".to_string()),
                ..Default::default()
            }
        );
        assert_eq!(
            parse_view_comment("prax:view:v1\nSELECT 1"),
            ViewComment {
                sql: Some("SELECT 1".to_string()),
                ..Default::default()
            }
        );
        // A broken record: its text is kept, the record is not read.
        assert_eq!(
            parse_view_comment("note\nprax:view:v2\nnot json"),
            ViewComment {
                text: Some("note".to_string()),
                ..Default::default()
            }
        );
        // Recreated with its text: the one it had before it was dropped in
        // the database the migration runs on, not one written into it.
        let mut diff = SchemaDiff::default();
        diff.alter_views.push(ViewDiff {
            name: "Totals".to_string(),
            view_name: "totals".to_string(),
            sql_query: "SELECT 1".to_string(),
            is_materialized: true,
            ..Default::default()
        });
        let up = PostgresSqlGenerator.generate(&diff).up;
        assert!(
            up.contains(
                "note text := (SELECT s.statement FROM pg_temp.prax_view_state s \
                 WHERE s.relation = '\"totals\"' AND s.position = 0); BEGIN"
            ),
            "{up}"
        );
    }

    /// What a drop depends on goes first: views before the tables and
    /// columns they read, tables, columns and column type changes before
    /// the enums they use, and extensions after everything.
    #[test]
    fn test_postgres_drops_run_after_what_depends_on_them() {
        let generator = PostgresSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.drop_extensions.push("vector".to_string());
        diff.drop_enums.push("Kind".to_string());
        diff.drop_models.push("gone".to_string());
        diff.drop_views.push("gone_view".to_string());
        diff.alter_views.push(ViewDiff {
            name: "Changed".to_string(),
            view_name: "changed".to_string(),
            sql_query: "SELECT 1".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: Vec::new(),
            ..Default::default()
        });
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: vec!["kind".to_string()],
            alter_fields: vec![FieldAlterDiff {
                name: "other".to_string(),
                column_name: "other".to_string(),
                old_type: Some("\"Kind\"".to_string()),
                new_type: Some("TEXT".to_string()),
                old_nullable: None,
                new_nullable: None,
                old_default: None,
                new_default: None,
            }],
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let up = generator.generate(&diff).up;
        let at = |needle: &str| {
            up.find(needle)
                .unwrap_or_else(|| panic!("{needle} not in:\n{up}"))
        };
        let drop_view = at("DROP VIEW IF EXISTS \"gone_view\"");
        let drop_altered_view = at("DROP VIEW IF EXISTS \"changed\"");
        let drop_table = at("DROP TABLE IF EXISTS \"gone\"");
        let drop_column = at("DROP COLUMN IF EXISTS \"kind\"");
        let retype = at("ALTER COLUMN \"other\" TYPE TEXT");
        let recreate_view = at("CREATE OR REPLACE VIEW \"changed\"");
        let drop_enum = at("DROP TYPE IF EXISTS \"Kind\"");
        let drop_extension = at("DROP EXTENSION IF EXISTS \"vector\"");
        for view in [drop_view, drop_altered_view] {
            assert!(
                view < drop_table && view < drop_column && view < retype,
                "{up}"
            );
        }
        for user in [drop_table, drop_column, retype, recreate_view] {
            assert!(user < drop_enum, "{up}");
        }
        assert!(drop_enum < drop_extension && up.ends_with(";"), "{up}");
        assert!(
            up.trim_end()
                .ends_with("DROP EXTENSION IF EXISTS \"vector\" CASCADE;")
        );
    }

    #[test]
    fn test_postgres_drop_table_generates_warning() {
        let generator = PostgresSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.drop_models.push("users".to_string());

        let sql = generator.generate(&diff);
        assert_eq!(sql.warnings.len(), 1);
        assert!(sql.warnings[0].contains("users"));
        assert!(sql.warnings[0].to_lowercase().contains("drop"));
        assert!(sql.warnings[0].to_lowercase().contains("data"));
    }

    #[test]
    fn test_postgres_drop_column_generates_warning() {
        let generator = PostgresSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: vec!["email".to_string(), "phone".to_string()],
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        assert_eq!(sql.warnings.len(), 2);
        assert!(sql.warnings[0].contains("email"));
        assert!(sql.warnings[0].contains("users"));
        assert!(sql.warnings[0].to_lowercase().contains("drop"));
        assert!(sql.warnings[1].contains("phone"));
        assert!(sql.warnings[1].contains("users"));
    }

    #[test]
    fn test_postgres_alter_column_type_generates_warning() {
        let generator = PostgresSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: Vec::new(),
            alter_fields: vec![
                FieldAlterDiff {
                    name: "age".to_string(),
                    column_name: "age".to_string(),
                    old_type: Some("INTEGER".to_string()),
                    new_type: Some("TEXT".to_string()),
                    old_nullable: None,
                    new_nullable: None,
                    old_default: None,
                    new_default: None,
                },
                FieldAlterDiff {
                    name: "email".to_string(),
                    column_name: "email".to_string(),
                    old_type: None,
                    new_type: None,
                    old_nullable: Some(true),
                    new_nullable: Some(false),
                    old_default: None,
                    new_default: None,
                },
            ],
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        // Should only warn about the type change, not nullable change
        assert_eq!(sql.warnings.len(), 1);
        assert!(sql.warnings[0].contains("age"));
        assert!(sql.warnings[0].contains("users"));
        assert!(sql.warnings[0].contains("reverse migration"));
        assert!(sql.warnings[0].contains("incompatible"));
    }

    #[test]
    fn test_postgres_multiple_warnings() {
        let generator = PostgresSqlGenerator;
        let mut diff = SchemaDiff::default();

        // Drop a table
        diff.drop_models.push("old_table".to_string());

        // Alter a table with drop column and type change
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: vec!["deprecated_field".to_string()],
            alter_fields: vec![FieldAlterDiff {
                name: "status".to_string(),
                column_name: "status".to_string(),
                old_type: Some("INTEGER".to_string()),
                new_type: Some("TEXT".to_string()),
                old_nullable: None,
                new_nullable: None,
                old_default: None,
                new_default: None,
            }],
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        // Should have 3 warnings: 1 drop table, 1 drop column, 1 type change
        assert_eq!(sql.warnings.len(), 3);

        // Find each warning type
        let drop_table_warning = sql.warnings.iter().find(|w| w.contains("old_table"));
        let drop_column_warning = sql.warnings.iter().find(|w| w.contains("deprecated_field"));
        let type_change_warning = sql
            .warnings
            .iter()
            .find(|w| w.contains("reverse migration"));

        assert!(drop_table_warning.is_some());
        assert!(drop_column_warning.is_some());
        assert!(type_change_warning.is_some());
    }

    #[test]
    fn test_mysql_drop_table_generates_warning() {
        let generator = MySqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.drop_models.push("users".to_string());

        let sql = generator.generate(&diff);
        assert_eq!(sql.warnings.len(), 1);
        assert!(sql.warnings[0].contains("users"));
        assert!(sql.warnings[0].to_lowercase().contains("drop"));
        assert!(sql.warnings[0].to_lowercase().contains("data"));
    }

    #[test]
    fn test_mysql_drop_column_generates_warning() {
        let generator = MySqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: vec!["email".to_string(), "phone".to_string()],
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        assert_eq!(sql.warnings.len(), 2);
        assert!(sql.warnings[0].contains("email"));
        assert!(sql.warnings[0].contains("users"));
        assert!(sql.warnings[0].to_lowercase().contains("drop"));
        assert!(sql.warnings[1].contains("phone"));
        assert!(sql.warnings[1].contains("users"));
    }

    #[test]
    fn test_mysql_alter_column_type_generates_warning() {
        let generator = MySqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: Vec::new(),
            alter_fields: vec![
                FieldAlterDiff {
                    name: "age".to_string(),
                    column_name: "age".to_string(),
                    old_type: Some("INTEGER".to_string()),
                    new_type: Some("TEXT".to_string()),
                    old_nullable: None,
                    new_nullable: None,
                    old_default: None,
                    new_default: None,
                },
                FieldAlterDiff {
                    name: "email".to_string(),
                    column_name: "email".to_string(),
                    old_type: None,
                    new_type: None,
                    old_nullable: Some(true),
                    new_nullable: Some(false),
                    old_default: None,
                    new_default: None,
                },
            ],
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        // Should only warn about the type change, not nullable change
        assert_eq!(sql.warnings.len(), 1);
        assert!(sql.warnings[0].contains("age"));
        assert!(sql.warnings[0].contains("users"));
        assert!(sql.warnings[0].contains("reverse migration"));
        assert!(sql.warnings[0].contains("incompatible"));
    }

    #[test]
    fn test_mysql_multiple_warnings() {
        let generator = MySqlGenerator;
        let mut diff = SchemaDiff::default();

        // Drop a table
        diff.drop_models.push("old_table".to_string());

        // Alter a table with drop column and type change
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: vec!["deprecated_field".to_string()],
            alter_fields: vec![FieldAlterDiff {
                name: "status".to_string(),
                column_name: "status".to_string(),
                old_type: Some("INTEGER".to_string()),
                new_type: Some("TEXT".to_string()),
                old_nullable: None,
                new_nullable: None,
                old_default: None,
                new_default: None,
            }],
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let sql = generator.generate(&diff);
        // Should have 3 warnings: 1 drop table, 1 drop column, 1 type change
        assert_eq!(sql.warnings.len(), 3);

        // Find each warning type
        let drop_table_warning = sql.warnings.iter().find(|w| w.contains("old_table"));
        let drop_column_warning = sql.warnings.iter().find(|w| w.contains("deprecated_field"));
        let type_change_warning = sql
            .warnings
            .iter()
            .find(|w| w.contains("reverse migration"));

        assert!(drop_table_warning.is_some());
        assert!(drop_column_warning.is_some());
        assert!(type_change_warning.is_some());
    }

    #[test]
    fn test_duckdb_generator_exists() {
        let generator = DuckDbSqlGenerator;
        let diff = SchemaDiff::default();
        let result = generator.generate(&diff);
        assert!(result.is_empty());
        assert!(result.warnings.is_empty());
    }

    fn fk_only_model(name: &str, refs: &[&str]) -> ModelDiff {
        ModelDiff {
            name: name.to_string(),
            table_name: name.to_string(),
            fields: vec![FieldDiff {
                name: "id".to_string(),
                column_name: "id".to_string(),
                sql_type: "INTEGER".to_string(),
                nullable: false,
                default: None,
                is_primary_key: true,
                is_auto_increment: true,
                is_unique: false,
                vector: None,
                enum_name: None,
                generated: None,
            }],
            primary_key: vec!["id".to_string()],
            primary_key_name: None,
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: refs
                .iter()
                .enumerate()
                .map(|(i, target)| ForeignKeyDiff {
                    constraint_name: format!("{}_fk_{}", name, i),
                    columns: vec![format!("{}_id", target)],
                    referenced_table: (*target).to_string(),
                    referenced_columns: vec!["id".to_string()],
                    on_delete: None,
                    on_update: None,
                    deferrability: Default::default(),
                })
                .collect(),
            checks: Vec::new(),
            comments: Vec::new(),
        }
    }

    /// PostgreSQL's CREATE TABLE folds a unique that repeats the primary
    /// key (or an earlier unique) into it: such a unique is added after the
    /// table by ALTER TABLE, which keeps it; others stay in the table.
    #[test]
    fn postgres_adds_a_unique_repeating_a_key_after_the_table() {
        let schema = prax_schema::parse_schema(
            "model T {\n  id Int @id @unique\n  a Int @unique\n  b Int\n  \
             @@unique([a], map: \"t_a_again\")\n  @@unique([b])\n}\n",
        )
        .unwrap();
        let diff = crate::diff::SchemaDiffer::new(schema).diff().unwrap();
        let sql = PostgresSqlGenerator.generate(&diff).up;
        assert!(sql.contains("\"a\" INTEGER NOT NULL UNIQUE"), "{sql}");
        assert!(
            sql.contains("CONSTRAINT \"uq_T_b\" UNIQUE (\"b\")"),
            "{sql}"
        );
        assert!(
            sql.contains(");\nALTER TABLE \"T\" ADD CONSTRAINT \"T_id_key\" UNIQUE (\"id\");"),
            "{sql}"
        );
        assert!(
            sql.contains("ALTER TABLE \"T\" ADD CONSTRAINT \"t_a_again\" UNIQUE (\"a\");"),
            "{sql}"
        );
    }

    fn create_table_position(sql: &str, table: &str, quote: &str) -> Option<usize> {
        let needle = format!("CREATE TABLE {q}{t}{q}", q = quote, t = table);
        sql.find(&needle)
    }

    #[test]
    fn sqlite_emits_create_table_in_fk_dependency_order() {
        // Reproduces the regression: tracks/playlists reference sync_sources
        // but the differ produced sync_sources last because of HashMap ordering.
        let mut diff = SchemaDiff::default();
        diff.create_models
            .push(fk_only_model("tracks", &["sync_sources"]));
        diff.create_models
            .push(fk_only_model("playlists", &["sync_sources"]));
        diff.create_models.push(fk_only_model("sync_sources", &[]));

        let sql = SqliteGenerator.generate(&diff);

        let pos_sync = create_table_position(&sql.up, "sync_sources", "\"").unwrap();
        let pos_tracks = create_table_position(&sql.up, "tracks", "\"").unwrap();
        let pos_playlists = create_table_position(&sql.up, "playlists", "\"").unwrap();
        assert!(
            pos_sync < pos_tracks,
            "sync_sources must precede tracks:\n{}",
            sql.up
        );
        assert!(
            pos_sync < pos_playlists,
            "sync_sources must precede playlists:\n{}",
            sql.up
        );

        // Down migration drops in reverse order so dependents drop before parents.
        let drop_sync = sql.down.find("\"sync_sources\"").unwrap();
        let drop_tracks = sql.down.find("\"tracks\"").unwrap();
        let drop_playlists = sql.down.find("\"playlists\"").unwrap();
        assert!(
            drop_tracks < drop_sync,
            "tracks must drop before sync_sources:\n{}",
            sql.down
        );
        assert!(
            drop_playlists < drop_sync,
            "playlists must drop before sync_sources:\n{}",
            sql.down
        );
    }

    #[test]
    fn postgres_emits_create_table_in_fk_dependency_order() {
        let mut diff = SchemaDiff::default();
        diff.create_models.push(fk_only_model("orders", &["users"]));
        diff.create_models.push(fk_only_model("users", &[]));

        let sql = PostgresSqlGenerator.generate(&diff);
        let pos_users = create_table_position(&sql.up, "users", "\"").unwrap();
        let pos_orders = create_table_position(&sql.up, "orders", "\"").unwrap();
        assert!(
            pos_users < pos_orders,
            "users must precede orders:\n{}",
            sql.up
        );
    }

    #[test]
    fn mysql_emits_create_table_in_fk_dependency_order() {
        let mut diff = SchemaDiff::default();
        diff.create_models.push(fk_only_model("orders", &["users"]));
        diff.create_models.push(fk_only_model("users", &[]));

        let sql = MySqlGenerator.generate(&diff);
        let pos_users = create_table_position(&sql.up, "users", "`").unwrap();
        let pos_orders = create_table_position(&sql.up, "orders", "`").unwrap();
        assert!(
            pos_users < pos_orders,
            "users must precede orders:\n{}",
            sql.up
        );
    }

    #[test]
    fn mssql_emits_create_table_in_fk_dependency_order() {
        let mut diff = SchemaDiff::default();
        diff.create_models.push(fk_only_model("orders", &["users"]));
        diff.create_models.push(fk_only_model("users", &[]));

        let sql = MssqlGenerator.generate(&diff);
        let pos_users = sql.up.find("CREATE TABLE [users]").unwrap();
        let pos_orders = sql.up.find("CREATE TABLE [orders]").unwrap();
        assert!(
            pos_users < pos_orders,
            "users must precede orders:\n{}",
            sql.up
        );
    }

    #[test]
    fn duckdb_emits_create_table_in_fk_dependency_order() {
        let mut diff = SchemaDiff::default();
        diff.create_models.push(fk_only_model("orders", &["users"]));
        diff.create_models.push(fk_only_model("users", &[]));

        let sql = DuckDbSqlGenerator.generate(&diff);
        let pos_users = create_table_position(&sql.up, "users", "\"").unwrap();
        let pos_orders = create_table_position(&sql.up, "orders", "\"").unwrap();
        assert!(
            pos_users < pos_orders,
            "users must precede orders:\n{}",
            sql.up
        );
    }

    /// A diff that creates an extension, an enum, two tables (`orders`
    /// references `users` and has an enum column), an index and a view.
    fn down_order_diff() -> SchemaDiff {
        let mut diff = SchemaDiff::default();
        diff.create_extensions.push(ExtensionDiff {
            name: "pgcrypto".to_string(),
            schema: None,
            version: None,
        });
        diff.create_enums.push(EnumDiff {
            name: "Role".to_string(),
            values: vec!["USER".to_string(), "ADMIN".to_string()],
        });
        let mut orders = fk_only_model("orders", &["users"]);
        orders.fields.push(FieldDiff {
            name: "role".to_string(),
            column_name: "role".to_string(),
            sql_type: "\"Role\"".to_string(),
            nullable: false,
            default: None,
            is_primary_key: false,
            is_auto_increment: false,
            is_unique: false,
            vector: None,
            enum_name: Some("Role".to_string()),
            generated: None,
        });
        diff.create_models.push(orders);
        diff.create_models.push(fk_only_model("users", &[]));
        diff.create_indexes.push(IndexDiff::new(
            "orders_users_id_idx",
            "orders",
            vec!["users_id".to_string()],
        ));
        diff.create_views.push(ViewDiff {
            name: "OrderView".to_string(),
            view_name: "order_view".to_string(),
            sql_query: "SELECT id FROM orders".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: Vec::new(),
            ..Default::default()
        });
        diff
    }

    /// Assert every needle is in `down`, in the given order.
    fn assert_down_order(dialect: &str, down: &str, needles: &[&str]) {
        let found: Vec<(&str, usize)> = needles
            .iter()
            .map(|n| {
                let p = down
                    .find(n)
                    .unwrap_or_else(|| panic!("{dialect}: `{n}` missing from down:\n{down}"));
                (*n, p)
            })
            .collect();
        for pair in found.windows(2) {
            assert!(
                pair[0].1 < pair[1].1,
                "{dialect}: `{}` must come before `{}` in down:\n{down}",
                pair[0].0,
                pair[1].0
            );
        }
    }

    /// down.sql undoes up.sql in reverse: views, indexes, then tables
    /// (dependents first), then enum types, then extensions. Dropping a type
    /// before the tables that use it fails on PostgreSQL ("cannot drop type
    /// because other objects depend on it"), and dropping an index after its
    /// table fails on MySQL and SQL Server.
    #[test]
    fn down_drops_dependants_before_what_they_depend_on() {
        let diff = down_order_diff();
        let pg = PostgresSqlGenerator.generate(&diff).down;
        assert!(pg.contains("DROP TYPE"), "{pg}");
        // The extension is never dropped (see `down_never_drops_an_extension`).
        assert!(!pg.contains("DROP EXTENSION"), "{pg}");
        assert_down_order(
            "postgres",
            &pg,
            &[
                "DROP VIEW",
                "DROP INDEX",
                "DROP TABLE IF EXISTS \"orders\"",
                "DROP TABLE IF EXISTS \"users\"",
                "DROP TYPE",
            ],
        );
        let duck = DuckDbSqlGenerator.generate(&diff).down;
        assert!(duck.contains("DROP TYPE"), "{duck}");
        assert_down_order(
            "duckdb",
            &duck,
            &[
                "DROP VIEW",
                "DROP INDEX",
                "DROP TABLE IF EXISTS \"orders\"",
                "DROP TABLE IF EXISTS \"users\"",
                "DROP TYPE",
            ],
        );
        let mysql = MySqlGenerator.generate(&diff).down;
        assert_down_order(
            "mysql",
            &mysql,
            &[
                "DROP VIEW",
                "DROP INDEX",
                "DROP TABLE IF EXISTS `orders`",
                "DROP TABLE IF EXISTS `users`",
            ],
        );
        let sqlite = SqliteGenerator.generate(&diff).down;
        assert_down_order(
            "sqlite",
            &sqlite,
            &[
                "DROP VIEW",
                "DROP INDEX",
                "DROP TABLE IF EXISTS \"orders\"",
                "DROP TABLE IF EXISTS \"users\"",
            ],
        );
        let mssql = MssqlGenerator.generate(&diff).down;
        assert_down_order(
            "mssql",
            &mssql,
            &[
                "DROP VIEW",
                "DROP INDEX",
                "DROP TABLE IF EXISTS [orders]",
                "DROP TABLE IF EXISTS [users]",
            ],
        );
    }
}

#[cfg(test)]
mod duckdb_tests {
    use super::*;

    #[test]
    fn test_duckdb_install_extension_generates_sql() {
        let generator = DuckDbSqlGenerator;
        let sql = generator.install_extension("parquet");
        assert_eq!(sql, "INSTALL 'parquet';\nLOAD 'parquet';");
    }

    #[test]
    fn test_duckdb_generate_with_extensions() {
        let generator = DuckDbSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.create_extensions.push(ExtensionDiff {
            name: "parquet".to_string(),
            schema: None,
            version: None,
        });

        let migration = generator.generate(&diff);
        assert!(!migration.up.is_empty());
        assert!(migration.up.contains("INSTALL 'parquet'"));
        assert!(migration.up.contains("LOAD 'parquet'"));

        // Verify down migration comment added
        assert!(!migration.down.is_empty());
        assert!(migration.down.contains("cannot be uninstalled"));
    }

    #[test]
    fn test_duckdb_drop_extension_generates_comment() {
        let generator = DuckDbSqlGenerator;
        let comment = generator.drop_extension("parquet");
        assert!(comment.starts_with("-- Extension"));
        assert!(comment.contains("parquet"));
        assert!(comment.contains("cannot be uninstalled"));
    }

    #[test]
    fn test_duckdb_generate_with_drop_extensions() {
        let generator = DuckDbSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.drop_extensions.push("parquet".to_string());

        let migration = generator.generate(&diff);
        assert!(!migration.up.is_empty());
        assert!(migration.up.starts_with("-- Extension"));
        assert!(migration.up.contains("parquet"));
        assert!(migration.up.contains("cannot be uninstalled"));
    }

    #[test]
    fn test_duckdb_create_enum() {
        let generator = DuckDbSqlGenerator;
        let enum_diff = EnumDiff {
            name: "order_status".to_string(),
            values: vec![
                "pending".to_string(),
                "active".to_string(),
                "archived".to_string(),
            ],
        };

        let sql = generator.create_enum(&enum_diff);
        assert!(sql.contains("CREATE TYPE"));
        assert!(sql.contains("\"order_status\""));
        assert!(sql.contains("ENUM"));
        assert!(sql.contains("'pending'"));
        assert!(sql.contains("'active'"));
        assert!(sql.contains("'archived'"));
    }

    #[test]
    fn test_duckdb_drop_enum() {
        let generator = DuckDbSqlGenerator;
        let sql = generator.drop_enum("order_status");
        assert!(sql.contains("DROP TYPE"));
        assert!(sql.contains("\"order_status\""));
    }

    #[test]
    fn test_duckdb_generate_with_enums() {
        let generator = DuckDbSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.create_enums.push(EnumDiff {
            name: "status".to_string(),
            values: vec!["pending".to_string(), "active".to_string()],
        });

        let migration = generator.generate(&diff);
        assert!(!migration.up.is_empty());
        assert!(migration.up.contains("CREATE TYPE"));
        assert!(migration.up.contains("\"status\""));
        assert!(migration.up.contains("'pending'"));
        assert!(migration.up.contains("'active'"));

        // Check down migration
        assert!(migration.down.contains("DROP TYPE"));
        assert!(migration.down.contains("\"status\""));
    }

    /// Removing enum values recreates the type in one `DO` block: rows
    /// still holding a removed value stop it, and it has no down.
    #[test]
    fn postgres_removing_enum_values_recreates_the_type() {
        let mut diff = SchemaDiff::default();
        diff.alter_enums.push(EnumAlterDiff {
            name: "Role".to_string(),
            remove_values: vec!["ADMIN".to_string(), "it's".to_string()],
            ..Default::default()
        });
        let migration = PostgresSqlGenerator.generate(&diff);
        let up = &migration.up;
        assert!(
            up.starts_with("-- Remove 'ADMIN', 'it''s' from enum \"Role\""),
            "{up}"
        );
        assert!(up.contains("DO $prax$"), "{up}");
        assert!(up.trim_end().ends_with("$prax$;"), "{up}");
        assert!(up.contains("'\"Role\"'::regtype"), "{up}");
        assert!(up.contains("ARRAY['ADMIN', 'it''s']::text[]"), "{up}");
        assert!(up.contains("'Role_prax_new'"), "{up}");
        assert!(up.contains("still holds it"), "{up}");
        assert!(up.contains("RENAME TO"), "{up}");
        assert!(!up.contains("ADD VALUE"), "{up}");
        assert!(migration.down.is_empty());
        assert_eq!(
            migration.irreversible,
            vec!["remove 'ADMIN', 'it''s' from enum \"Role\" (the type is recreated)"]
        );
        assert!(
            migration.warnings.iter().any(|w| w.contains("enum 'Role'")),
            "{:?}",
            migration.warnings
        );
        // Only the migration's statement is in the block: no transaction
        // control a migration step would refuse.
        assert!(crate::txscan::transaction_control_statement(up).is_none());
    }

    /// The replacement type's name stays within PostgreSQL's 63 bytes.
    #[test]
    fn postgres_enum_replacement_name_fits_an_identifier() {
        let name = "e".repeat(63);
        let mut diff = SchemaDiff::default();
        diff.alter_enums.push(EnumAlterDiff {
            name: name.clone(),
            remove_values: vec!["X".to_string()],
            ..Default::default()
        });
        let up = PostgresSqlGenerator.generate(&diff).up;
        assert!(
            up.contains(&format!("'{}_prax_new'", "e".repeat(54))),
            "{up}"
        );
    }

    #[test]
    fn test_duckdb_alter_enum() {
        let generator = DuckDbSqlGenerator;
        let alter = EnumAlterDiff {
            name: "order_status".to_string(),
            add_values: vec!["cancelled".to_string(), "refunded".to_string()],
            remove_values: vec![],
            ..Default::default()
        };

        let stmts = generator.alter_enum(&alter);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].contains("ALTER TYPE"));
        assert!(stmts[0].contains("\"order_status\""));
        assert!(stmts[0].contains("ADD VALUE"));
        assert!(stmts[0].contains("'cancelled'"));
        assert!(!stmts[0].contains("IF NOT EXISTS"));
        assert!(stmts[1].contains("'refunded'"));
    }

    #[test]
    fn test_duckdb_generate_with_alter_enums() {
        let generator = DuckDbSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_enums.push(EnumAlterDiff {
            name: "status".to_string(),
            add_values: vec!["new_status".to_string()],
            remove_values: vec![],
            ..Default::default()
        });

        let migration = generator.generate(&diff);
        assert!(!migration.up.is_empty());
        assert!(migration.up.contains("ALTER TYPE"));
        assert!(migration.up.contains("\"status\""));
        assert!(migration.up.contains("ADD VALUE"));
        assert!(migration.up.contains("'new_status'"));
    }

    #[test]
    fn test_duckdb_generate_with_drop_enums() {
        let generator = DuckDbSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.drop_enums.push("old_status".to_string());

        let migration = generator.generate(&diff);
        assert!(!migration.up.is_empty());
        assert!(migration.up.contains("DROP TYPE"));
        assert!(migration.up.contains("old_status"));
    }

    #[test]
    fn test_duckdb_create_table_with_identity_primary_key() {
        let generator = DuckDbSqlGenerator;
        let model = ModelDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            fields: vec![
                FieldDiff {
                    name: "id".to_string(),
                    column_name: "id".to_string(),
                    sql_type: "BIGINT".to_string(),
                    nullable: false,
                    default: None,
                    is_primary_key: true,
                    is_auto_increment: true,
                    is_unique: false,
                    vector: None,
                    enum_name: None,
                    generated: None,
                },
                FieldDiff {
                    name: "email".to_string(),
                    column_name: "email".to_string(),
                    sql_type: "VARCHAR".to_string(),
                    nullable: false,
                    default: None,
                    is_primary_key: false,
                    is_auto_increment: false,
                    is_unique: false,
                    vector: None,
                    enum_name: None,
                    generated: None,
                },
            ],
            primary_key: vec!["id".to_string()],
            primary_key_name: None,
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            comments: Vec::new(),
        };

        let sql = generator.create_table(&model);
        assert!(sql.contains("CREATE TABLE \"users\""));
        assert!(sql.contains("\"id\" BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY"));
        assert!(sql.contains("\"email\" VARCHAR NOT NULL"));
    }

    #[test]
    fn test_duckdb_create_table_with_list_type() {
        let generator = DuckDbSqlGenerator;
        let model = ModelDiff {
            name: "Product".to_string(),
            table_name: "products".to_string(),
            fields: vec![
                FieldDiff {
                    name: "id".to_string(),
                    column_name: "id".to_string(),
                    sql_type: "BIGINT".to_string(),
                    nullable: false,
                    default: None,
                    is_primary_key: true,
                    is_auto_increment: true,
                    is_unique: false,
                    vector: None,
                    enum_name: None,
                    generated: None,
                },
                FieldDiff {
                    name: "tags".to_string(),
                    column_name: "tags".to_string(),
                    sql_type: "VARCHAR[]".to_string(),
                    nullable: false,
                    default: Some("[]".to_string()),
                    is_primary_key: false,
                    is_auto_increment: false,
                    is_unique: false,
                    vector: None,
                    enum_name: None,
                    generated: None,
                },
            ],
            primary_key: vec!["id".to_string()],
            primary_key_name: None,
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            comments: Vec::new(),
        };

        let sql = generator.create_table(&model);
        assert!(sql.contains("CREATE TABLE \"products\""));
        assert!(sql.contains("\"tags\" VARCHAR[] NOT NULL DEFAULT []"));
    }

    #[test]
    fn test_duckdb_drop_table_generates_warning() {
        let generator = DuckDbSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.drop_models.push("users".to_string());

        let migration = generator.generate(&diff);
        assert_eq!(migration.warnings.len(), 1);
        assert!(migration.warnings[0].contains("Dropping table 'users'"));
        assert!(migration.warnings[0].contains("all data will be lost"));
    }

    #[test]
    fn test_duckdb_alter_table_add_column() {
        let generator = DuckDbSqlGenerator;
        let alter = ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: vec![FieldDiff {
                name: "age".to_string(),
                column_name: "age".to_string(),
                sql_type: "INTEGER".to_string(),
                nullable: true,
                default: None,
                is_primary_key: false,
                is_auto_increment: false,
                is_unique: false,
                vector: None,
                enum_name: None,
                generated: None,
            }],
            drop_fields: Vec::new(),
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        };

        let statements = generator.alter_table(&alter);
        assert_eq!(statements.len(), 1);
        assert!(statements[0].contains("ALTER TABLE \"users\" ADD COLUMN \"age\" INTEGER"));
    }

    #[test]
    fn test_duckdb_drop_column_generates_warning() {
        let generator = DuckDbSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: vec!["old_field".to_string()],
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let migration = generator.generate(&diff);
        assert_eq!(migration.warnings.len(), 1);
        assert!(migration.warnings[0].contains("Dropping column 'old_field'"));
        assert!(migration.warnings[0].contains("users"));
        assert!(migration.warnings[0].contains("data in this column will be lost"));
    }

    #[test]
    fn test_duckdb_type_change_generates_warning() {
        let generator = DuckDbSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            add_fields: Vec::new(),
            drop_fields: Vec::new(),
            alter_fields: vec![FieldAlterDiff {
                name: "age".to_string(),
                column_name: "age".to_string(),
                old_type: Some("INTEGER".to_string()),
                new_type: Some("VARCHAR".to_string()),
                old_nullable: None,
                new_nullable: None,
                old_default: None,
                new_default: None,
            }],
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let migration = generator.generate(&diff);
        assert_eq!(migration.warnings.len(), 1);
        assert!(migration.warnings[0].contains("Changing column 'age'"));
        assert!(migration.warnings[0].contains("users"));
        assert!(migration.warnings[0].contains("reverse migration may fail"));
    }

    #[test]
    fn test_duckdb_create_index() {
        let generator = DuckDbSqlGenerator;
        let index = IndexDiff::new("idx_users_email", "users", vec!["email".to_string()]);

        let sql = generator.create_index(&index);
        assert_eq!(
            sql,
            "CREATE INDEX \"idx_users_email\" ON \"users\"(\"email\");"
        );
    }

    #[test]
    fn test_duckdb_create_unique_index() {
        let generator = DuckDbSqlGenerator;
        let index =
            IndexDiff::new("idx_users_email_unique", "users", vec!["email".to_string()]).unique();

        let sql = generator.create_index(&index);
        assert_eq!(
            sql,
            "CREATE UNIQUE INDEX \"idx_users_email_unique\" ON \"users\"(\"email\");"
        );
    }

    #[test]
    fn test_duckdb_create_index_in_generate() {
        let generator = DuckDbSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.create_indexes.push(IndexDiff::new(
            "idx_posts_user",
            "posts",
            vec!["user_id".to_string()],
        ));

        let migration = generator.generate(&diff);
        assert!(
            migration
                .up
                .contains("CREATE INDEX \"idx_posts_user\" ON \"posts\"(\"user_id\")")
        );
        assert!(
            migration
                .down
                .contains("DROP INDEX IF EXISTS \"idx_posts_user\"")
        );
    }

    #[test]
    fn test_duckdb_create_view() {
        let generator = DuckDbSqlGenerator;
        let view = ViewDiff {
            name: "ActiveUsers".to_string(),
            view_name: "active_users".to_string(),
            sql_query: "SELECT * FROM users WHERE active = true".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: vec![],
            ..Default::default()
        };

        let sql = generator.create_view(&view);
        assert_eq!(
            sql,
            "CREATE VIEW \"active_users\" AS\nSELECT * FROM users WHERE active = true;"
        );
    }

    #[test]
    fn test_duckdb_materialized_view_generates_warning() {
        let generator = DuckDbSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.create_views.push(ViewDiff {
            name: "UserStats".to_string(),
            view_name: "user_stats".to_string(),
            sql_query: "SELECT COUNT(*) FROM users".to_string(),
            is_materialized: true,
            refresh_interval: None,
            fields: vec![],
            ..Default::default()
        });

        let migration = generator.generate(&diff);
        let has_mat_warning = migration
            .warnings
            .iter()
            .any(|w| w.contains("materialized views") && w.contains("user_stats"));
        assert!(
            has_mat_warning,
            "Expected materialized view warning, got: {:?}",
            migration.warnings
        );
        // The view SQL should still be generated as a regular view
        assert!(migration.up.contains("CREATE VIEW \"user_stats\" AS"));
    }

    #[test]
    fn test_duckdb_foreign_key_generates_warning() {
        let generator = DuckDbSqlGenerator;
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(ModelAlterDiff {
            name: "Post".to_string(),
            table_name: "posts".to_string(),
            add_fields: Vec::new(),
            drop_fields: Vec::new(),
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: vec![ForeignKeyDiff {
                constraint_name: "fk_posts_user".to_string(),
                columns: vec!["user_id".to_string()],
                referenced_table: "users".to_string(),
                referenced_columns: vec!["id".to_string()],
                on_delete: None,
                on_update: None,
                deferrability: Default::default(),
            }],
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        });

        let migration = generator.generate(&diff);
        let has_fk_warning = migration
            .warnings
            .iter()
            .any(|w| w.contains("Foreign keys") && w.contains("not enforced"));
        assert!(
            has_fk_warning,
            "Should warn about foreign key enforcement, got: {:?}",
            migration.warnings
        );
    }

    #[test]
    fn test_duckdb_foreign_key_sql_generated() {
        let generator = DuckDbSqlGenerator;
        let alter = ModelAlterDiff {
            name: "Post".to_string(),
            table_name: "posts".to_string(),
            add_fields: Vec::new(),
            drop_fields: Vec::new(),
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: vec![ForeignKeyDiff {
                constraint_name: "fk_posts_user".to_string(),
                columns: vec!["user_id".to_string()],
                referenced_table: "users".to_string(),
                referenced_columns: vec!["id".to_string()],
                on_delete: Some("CASCADE".to_string()),
                on_update: None,
                deferrability: Default::default(),
            }],
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        };

        let stmts = generator.alter_table(&alter);
        assert_eq!(stmts.len(), 1);
        assert!(stmts[0].contains("ALTER TABLE \"posts\" ADD"));
        assert!(stmts[0].contains("CONSTRAINT \"fk_posts_user\""));
        assert!(stmts[0].contains("FOREIGN KEY (\"user_id\")"));
        assert!(stmts[0].contains("REFERENCES \"users\" (\"id\")"));
        assert!(stmts[0].contains("ON DELETE CASCADE"));
    }

    #[test]
    fn sqlite_renders_literal_defaults_correctly() {
        let schema_src = r#"
            model Widget {
                id         Int      @id @auto
                rating     Int      @default(0)
                active     Boolean  @default(true)
                created_at DateTime @default(now())
                status     String   @default("pending")

                @@map("widgets")
            }
        "#;
        let schema = prax_schema::validate_schema(schema_src).unwrap();
        let diff = crate::diff::SchemaDiffer::new(schema).diff().unwrap();
        let sql = SqliteGenerator.generate(&diff);

        assert!(
            sql.up.contains("\"rating\" INTEGER NOT NULL DEFAULT 0"),
            "actual:\n{}",
            sql.up
        );
        assert!(
            sql.up.contains("\"active\" INTEGER NOT NULL DEFAULT 1"),
            "actual:\n{}",
            sql.up
        );
        assert!(
            sql.up.contains("DEFAULT CURRENT_TIMESTAMP"),
            "actual:\n{}",
            sql.up
        );
        assert!(sql.up.contains("DEFAULT 'pending'"), "actual:\n{}", sql.up);
        // No debug leakage:
        assert!(!sql.up.contains("Int("));
        assert!(!sql.up.contains("Boolean("));
        assert!(!sql.up.contains("Function("));
        assert!(!sql.up.contains("Ident("));
    }

    #[test]
    fn sqlite_emits_text_for_enum_columns() {
        let schema_src = r#"
            enum Color { red green blue }
            model Widget {
                id    Int   @id @auto
                color Color @default(red)
                @@map("widgets")
            }
        "#;
        let schema = prax_schema::validate_schema(schema_src).unwrap();
        let diff = crate::diff::SchemaDiffer::new(schema).diff().unwrap();
        let sql = SqliteGenerator.generate(&diff);

        assert!(
            sql.up.contains("\"color\" TEXT NOT NULL DEFAULT 'red'"),
            "actual:\n{}",
            sql.up
        );
        assert!(!sql.up.contains("\"Color\"")); // no quoted enum name as type
    }

    #[test]
    fn sqlite_fk_uses_mapped_table_name() {
        let schema_src = r#"
            model User {
                id    Int    @id @auto
                posts Post[]
                @@map("users")
            }
            model Post {
                id        Int   @id @auto
                author_id Int
                author    User  @relation(fields: [author_id], references: [id], onDelete: Cascade)
                @@map("posts")
            }
        "#;
        let schema = prax_schema::validate_schema(schema_src).unwrap();
        let diff = crate::diff::SchemaDiffer::new(schema).diff().unwrap();
        let sql = SqliteGenerator.generate(&diff);

        assert!(
            sql.up.contains("REFERENCES \"users\""),
            "actual:\n{}",
            sql.up
        );
        assert!(!sql.up.contains("REFERENCES \"User\""));
    }

    /// SQL Server changes no column that a computed one reads.
    #[test]
    fn mssql_adds_a_computed_column_after_the_type_it_reads_changes() {
        let schema = |fields: &str| {
            let model = format!("model T {{\n  id Int @id\n  {fields}\n}}\n");
            prax_schema::parse_schema(&model).unwrap()
        };
        let target = schema("c BigInt\n  g BigInt @generated(\"c * 2\") @stored\n  d Int?");
        let diff = crate::SchemaDiffer::new(target)
            .with_source(schema("c Int"))
            .with_backend(SqlBackend::Mssql)
            .diff()
            .unwrap();
        let up = MssqlGenerator.generate(&diff).up;
        let at = |text: &str| up.find(text).unwrap_or_else(|| panic!("{text}: {up}"));
        assert!(at("ALTER COLUMN [c]") < at("ADD [g]"), "{up}");
        assert!(at("ADD [d]") < at("ADD [g]"), "{up}");
    }

    #[test]
    fn sqlite_emits_create_index_for_model_indexes() {
        let schema_src = r#"
            model Widget {
                id     Int    @id @auto
                name   String
                kind   String

                @@map("widgets")
                @@index([name])
                @@index([kind, name])
            }
        "#;
        let schema = prax_schema::validate_schema(schema_src).unwrap();
        let diff = crate::diff::SchemaDiffer::new(schema).diff().unwrap();
        let sql = SqliteGenerator.generate(&diff);

        assert!(
            sql.up.contains("CREATE INDEX"),
            "no CREATE INDEX in:\n{}",
            sql.up
        );
        assert!(
            sql.up.contains("ON \"widgets\" (\"name\")")
                || sql.up.contains("ON \"widgets\"(\"name\")"),
            "actual:\n{}",
            sql.up
        );
        assert!(sql.up.contains("\"kind\"") && sql.up.contains("\"name\""));
    }

    #[test]
    fn postgres_enum_columns_use_enum_type() {
        let schema_src = r#"
            enum Color { red green blue }
            model Widget {
                id    Int   @id @auto
                color Color @default(red)
                @@map("widgets")
            }
        "#;
        let schema = prax_schema::validate_schema(schema_src).unwrap();
        let diff = crate::diff::SchemaDiffer::new(schema).diff().unwrap();
        let sql = PostgresSqlGenerator.generate(&diff);

        // Postgres should use the quoted enum name as the column type
        assert!(
            sql.up
                .contains("\"color\" \"Color\" NOT NULL DEFAULT 'red'"),
            "actual:\n{}",
            sql.up
        );
    }

    #[test]
    fn postgres_fk_uses_mapped_table_name() {
        let schema_src = r#"
            model User {
                id    Int    @id @auto
                posts Post[]
                @@map("users")
            }
            model Post {
                id        Int   @id @auto
                author_id Int
                author    User  @relation(fields: [author_id], references: [id], onDelete: Cascade)
                @@map("posts")
            }
        "#;
        let schema = prax_schema::validate_schema(schema_src).unwrap();
        let diff = crate::diff::SchemaDiffer::new(schema).diff().unwrap();
        let sql = PostgresSqlGenerator.generate(&diff);

        assert!(
            sql.up.contains("REFERENCES \"users\""),
            "actual:\n{}",
            sql.up
        );
        assert!(!sql.up.contains("REFERENCES \"User\""));
    }
}

/// `down` is the exact inverse of `up`, or absent when `up` holds anything
/// that cannot be undone.
#[cfg(test)]
mod down_inverse_tests {
    use super::*;

    fn field(name: &str, sql_type: &str) -> FieldDiff {
        FieldDiff {
            name: name.to_string(),
            column_name: name.to_string(),
            sql_type: sql_type.to_string(),
            nullable: true,
            default: None,
            is_primary_key: false,
            is_auto_increment: false,
            is_unique: false,
            vector: None,
            enum_name: None,
            generated: None,
        }
    }

    fn alter(table: &str) -> ModelAlterDiff {
        ModelAlterDiff {
            name: table.to_string(),
            table_name: table.to_string(),
            add_fields: Vec::new(),
            drop_fields: Vec::new(),
            alter_fields: Vec::new(),
            recreate_fields: Vec::new(),
            drop_expressions: Vec::new(),
            add_indexes: Vec::new(),
            drop_indexes: Vec::new(),
            change_indexes: Vec::new(),
            rename_indexes: Vec::new(),
            add_foreign_keys: Vec::new(),
            drop_foreign_keys: Vec::new(),
            rename_foreign_keys: Vec::new(),
            alter_foreign_keys: Vec::new(),
            primary_key: None,
            add_checks: Vec::new(),
            drop_checks: Vec::new(),
            rename_checks: Vec::new(),
            comments: Vec::new(),
        }
    }

    fn model(table: &str) -> ModelDiff {
        let mut id = field("id", "INTEGER");
        id.nullable = false;
        id.is_primary_key = true;
        ModelDiff {
            name: table.to_string(),
            table_name: table.to_string(),
            fields: vec![id],
            primary_key: vec!["id".to_string()],
            primary_key_name: None,
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            comments: Vec::new(),
        }
    }

    fn index(name: &str, table: &str, column: &str) -> IndexDiff {
        IndexDiff::new(name, table, vec![column.to_string()])
    }

    fn fk(name: &str, column: &str, table: &str) -> ForeignKeyDiff {
        ForeignKeyDiff {
            constraint_name: name.to_string(),
            columns: vec![column.to_string()],
            referenced_table: table.to_string(),
            referenced_columns: vec!["id".to_string()],
            on_delete: None,
            on_update: None,
            deferrability: Default::default(),
        }
    }

    /// The statements of `sql`, in order.
    fn statements(sql: &str, separator: &str) -> Vec<String> {
        sql.split(separator)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    }

    /// A new `tags` table, and on the existing `users` table a new column, an
    /// index on it and a foreign key from it to `tags`.
    fn create_and_alter_mix() -> SchemaDiff {
        let mut diff = SchemaDiff::default();
        diff.create_models.push(model("tags"));
        let mut users = alter("users");
        users.add_fields.push(field("tag_id", "INTEGER"));
        users
            .add_indexes
            .push(index("users_tag_id_idx", "users", "tag_id"));
        users
            .add_foreign_keys
            .push(fk("users_tag_id_fkey", "tag_id", "tags"));
        diff.alter_models.push(users);
        diff
    }

    #[test]
    fn postgres_down_inverts_a_create_and_alter_mix_in_reverse_order() {
        let sql = PostgresSqlGenerator.generate(&create_and_alter_mix());
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        assert_eq!(
            statements(&sql.down, "\n\n"),
            vec![
                "ALTER TABLE \"users\" DROP CONSTRAINT IF EXISTS \"users_tag_id_fkey\";",
                "DROP INDEX IF EXISTS \"users_tag_id_idx\";",
                "ALTER TABLE \"users\" DROP COLUMN IF EXISTS \"tag_id\";",
                "DROP TABLE IF EXISTS \"tags\";",
            ]
        );
    }

    #[test]
    fn postgres_down_drops_a_new_column_before_its_new_enum_type() {
        let mut diff = SchemaDiff::default();
        diff.create_enums.push(EnumDiff {
            name: "Role".to_string(),
            values: vec!["USER".to_string(), "ADMIN".to_string()],
        });
        let mut users = alter("users");
        let mut role = field("role", "TEXT");
        role.enum_name = Some("Role".to_string());
        users.add_fields.push(role);
        diff.alter_models.push(users);

        let sql = PostgresSqlGenerator.generate(&diff);
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        assert_eq!(
            statements(&sql.down, "\n\n"),
            vec![
                "ALTER TABLE \"users\" DROP COLUMN IF EXISTS \"role\";",
                "DROP TYPE IF EXISTS \"Role\";",
            ]
        );
    }

    #[test]
    fn postgres_down_drops_an_added_fk_before_the_new_table_it_references() {
        let mut diff = SchemaDiff::default();
        diff.create_models.push(model("authors"));
        let mut posts = alter("posts");
        posts
            .add_foreign_keys
            .push(fk("posts_author_fkey", "author_id", "authors"));
        diff.alter_models.push(posts);

        let sql = PostgresSqlGenerator.generate(&diff);
        let down = statements(&sql.down, "\n\n");
        assert_eq!(
            down,
            vec![
                "ALTER TABLE \"posts\" DROP CONSTRAINT IF EXISTS \"posts_author_fkey\";",
                "DROP TABLE IF EXISTS \"authors\";",
            ]
        );
        // No CASCADE anywhere in down: a dependency the order missed fails
        // the rollback instead of being dropped silently.
        assert!(!sql.down.contains("CASCADE"), "{}", sql.down);
    }

    #[test]
    fn postgres_down_restores_defaults_and_relaxes_a_tightened_column() {
        let mut diff = SchemaDiff::default();
        let mut users = alter("users");
        users.alter_fields.push(FieldAlterDiff {
            name: "score".to_string(),
            column_name: "score".to_string(),
            old_type: None,
            new_type: None,
            old_nullable: Some(true),
            new_nullable: Some(false),
            old_default: None,
            new_default: Some("0".to_string()),
        });
        users.alter_fields.push(FieldAlterDiff {
            name: "rank".to_string(),
            column_name: "rank".to_string(),
            old_type: None,
            new_type: None,
            old_nullable: Some(false),
            new_nullable: None,
            old_default: Some("1".to_string()),
            new_default: Some("2".to_string()),
        });
        diff.alter_models.push(users);

        let sql = PostgresSqlGenerator.generate(&diff);
        assert_eq!(
            statements(&sql.down, "\n\n"),
            vec![
                "ALTER TABLE \"users\" ALTER COLUMN \"rank\" SET DEFAULT 1;",
                "ALTER TABLE \"users\" ALTER COLUMN \"score\" DROP DEFAULT;",
                "ALTER TABLE \"users\" ALTER COLUMN \"score\" DROP NOT NULL;",
            ]
        );
    }

    /// One diff per `up` change that has no safe inverse, with the text its
    /// irreversible entry must contain.
    fn irreversible_diffs() -> Vec<(&'static str, SchemaDiff)> {
        let mut cases = Vec::new();

        let mut d = SchemaDiff::default();
        let mut a = alter("users");
        a.drop_fields.push("legacy".to_string());
        d.alter_models.push(a);
        cases.push(("DROP COLUMN", d));

        let mut d = SchemaDiff::default();
        d.drop_models.push("old_table".to_string());
        cases.push(("DROP TABLE", d));

        let mut d = SchemaDiff::default();
        d.drop_enums.push("OldEnum".to_string());
        cases.push(("DROP TYPE", d));

        let mut d = SchemaDiff::default();
        d.alter_enums.push(EnumAlterDiff {
            name: "Role".to_string(),
            add_values: vec!["GUEST".to_string()],
            remove_values: Vec::new(),
            ..Default::default()
        });
        cases.push(("ADD VALUE", d));

        let mut d = SchemaDiff::default();
        let mut a = alter("users");
        a.alter_fields.push(FieldAlterDiff {
            name: "age".to_string(),
            column_name: "age".to_string(),
            old_type: Some("BIGINT".to_string()),
            new_type: Some("INTEGER".to_string()),
            old_nullable: Some(true),
            new_nullable: None,
            old_default: None,
            new_default: None,
        });
        d.alter_models.push(a);
        cases.push(("TYPE INTEGER", d));

        let mut d = SchemaDiff::default();
        d.drop_views.push("report".to_string());
        cases.push(("DROP VIEW", d));

        let mut d = SchemaDiff::default();
        d.alter_views.push(ViewDiff {
            name: "Report".to_string(),
            view_name: "report".to_string(),
            sql_query: "SELECT 1".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: Vec::new(),
            ..Default::default()
        });
        cases.push(("DROP VIEW", d));

        let mut d = SchemaDiff::default();
        d.drop_extensions.push("pg_trgm".to_string());
        cases.push(("DROP EXTENSION", d));

        cases
    }

    #[test]
    fn postgres_any_irreversible_statement_means_no_down() {
        for (needle, mut diff) in irreversible_diffs() {
            // Alongside a reversible change, which must not yield a partial
            // down.
            diff.create_models.push(model("fresh"));
            let sql = PostgresSqlGenerator.generate(&diff);
            assert!(
                sql.down.is_empty(),
                "{needle}: down should be empty, got {}",
                sql.down
            );
            assert_eq!(
                sql.irreversible.len(),
                1,
                "{needle}: {:?}",
                sql.irreversible
            );
            assert!(
                sql.irreversible[0].contains(needle),
                "{needle}: {:?}",
                sql.irreversible
            );
            assert!(!sql.up.is_empty());
        }
    }

    /// MySQL, SQLite and SQL Server create the indexes an alter adds and
    /// recreate the ones it changes, reversibly.
    #[test]
    fn other_dialects_create_and_recreate_altered_indexes() {
        use crate::diff::IndexChange;
        let mut users = alter("users");
        users
            .add_indexes
            .push(IndexDiff::new("users_a_idx", "users", vec!["a".into()]));
        users
            .drop_indexes
            .push(IndexDiff::new("users_gone_idx", "users", vec!["g".into()]));
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(users);
        let sql = MySqlGenerator.generate(&diff);
        assert_eq!(
            sql.up,
            "ALTER TABLE `users` DROP INDEX `users_gone_idx`, ADD INDEX `users_a_idx` (`a`);"
        );
        // A dropped index is recreated by the down.
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        assert_eq!(
            sql.down,
            "ALTER TABLE `users` DROP INDEX `users_a_idx`, ADD INDEX `users_gone_idx` (`g`);"
        );

        let mut users = alter("users");
        users.change_indexes.push(IndexChange {
            old: IndexDiff::new("users_b", "users", vec!["b".into()]),
            new: IndexDiff::new("users_b", "users", vec!["b".into()])
                .with_type(prax_schema::ast::IndexType::FullText),
        });
        let mut diff = SchemaDiff::default();
        diff.alter_models.push(users);
        let sql = MySqlGenerator.generate(&diff);
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        assert_eq!(
            statements(&sql.up, "\n\n"),
            vec!["ALTER TABLE `users` DROP INDEX `users_b`, ADD FULLTEXT INDEX `users_b` (`b`);",]
        );
        assert_eq!(
            statements(&sql.down, "\n\n"),
            vec!["ALTER TABLE `users` DROP INDEX `users_b`, ADD INDEX `users_b` (`b`);",]
        );
        for sql in [
            SqliteGenerator.generate(&diff),
            MssqlGenerator.generate(&diff),
        ] {
            assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
            assert!(
                sql.up.contains("users_b") && sql.down.contains("users_b"),
                "{}",
                sql.up
            );
        }
    }

    #[test]
    fn mysql_down_inverts_reversible_changes_and_refuses_irreversible_ones() {
        // Without the added foreign key, the column and the new table are
        // undone.
        let mut mix = create_and_alter_mix();
        for alter in &mut mix.alter_models {
            alter.add_foreign_keys.clear();
        }
        let sql = MySqlGenerator.generate(&mix);
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        assert_eq!(
            statements(&sql.down, "\n\n"),
            vec![
                "DROP INDEX `users_tag_id_idx` ON `users`;",
                "ALTER TABLE `users` DROP COLUMN `tag_id`;",
                "DROP TABLE IF EXISTS `tags`;",
            ]
        );
        for (needle, diff) in irreversible_diffs() {
            let sql = MySqlGenerator.generate(&diff);
            if sql.up.is_empty() {
                continue; // MySQL has no statement for this change.
            }
            assert!(sql.down.is_empty(), "{needle}: {}", sql.down);
            assert!(!sql.irreversible.is_empty(), "{needle}");
        }
    }

    /// MySQL creates an index for a foreign key added to an existing table
    /// (named after the constraint) unless an index on the table already
    /// supports it, which the diff cannot tell. Dropping only the constraint
    /// would leave that index behind, so the added foreign key has no down:
    /// it is irreversible, with a warning saying why.
    #[test]
    fn mysql_added_foreign_key_is_irreversible() {
        let sql = MySqlGenerator.generate(&create_and_alter_mix());
        assert!(sql.down.is_empty(), "{}", sql.down);
        assert_eq!(sql.irreversible.len(), 1, "{:?}", sql.irreversible);
        assert!(
            sql.irreversible[0].contains("ADD CONSTRAINT `users_tag_id_fkey` FOREIGN KEY"),
            "{:?}",
            sql.irreversible
        );
        assert!(
            sql.warnings
                .iter()
                .any(|w| w.contains("users_tag_id_fkey") && w.contains("index")),
            "{:?}",
            sql.warnings
        );
        // A foreign key in a new table goes with the table.
        let diff = SchemaDiff {
            create_models: create_and_alter_mix().create_models,
            ..Default::default()
        };
        assert!(!diff.create_models.is_empty());
        let sql = MySqlGenerator.generate(&diff);
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        assert!(!sql.down.is_empty());
    }

    /// The down of a migration that installs an extension never drops it
    /// (other objects, and other migrations, may use it), and the extension
    /// does not make the rest of the migration irreversible.
    #[test]
    fn down_never_drops_an_extension() {
        let mut diff = SchemaDiff::default();
        diff.create_extensions.push(ExtensionDiff {
            name: "pgcrypto".to_string(),
            schema: None,
            version: None,
        });
        let only = PostgresSqlGenerator.generate(&diff);
        assert!(
            only.up.contains("CREATE EXTENSION IF NOT EXISTS"),
            "{}",
            only.up
        );
        assert!(only.down.is_empty(), "{}", only.down);
        assert!(only.irreversible.is_empty(), "{:?}", only.irreversible);

        diff.create_models.push(model("fresh"));
        let with_table = PostgresSqlGenerator.generate(&diff);
        assert!(
            with_table.irreversible.is_empty(),
            "{:?}",
            with_table.irreversible
        );
        assert!(
            !with_table.down.contains("EXTENSION"),
            "{}",
            with_table.down
        );
        assert!(
            with_table.down.contains("DROP TABLE IF EXISTS \"fresh\""),
            "{}",
            with_table.down
        );
    }

    #[test]
    fn sqlite_down_inverts_added_columns_and_refuses_irreversible_ones() {
        let sql = SqliteGenerator.generate(&create_and_alter_mix());
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        assert_eq!(
            statements(&sql.down, "\n\n"),
            vec![
                "DROP INDEX IF EXISTS \"users_tag_id_idx\";",
                "ALTER TABLE \"users\" DROP COLUMN \"tag_id\";",
                "DROP TABLE IF EXISTS \"tags\";",
            ]
        );
        // A unique column is one: SQLite adds and drops it with an index.
        let mut diff = SchemaDiff::default();
        let mut users = alter("users");
        let mut email = field("email", "TEXT");
        email.is_unique = true;
        users.add_fields.push(email);
        diff.alter_models.push(users);
        let sql = SqliteGenerator.generate(&diff);
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        assert_eq!(
            statements(&sql.down, "\n\n"),
            vec![
                "DROP INDEX IF EXISTS \"users_email_key\";",
                "ALTER TABLE \"users\" DROP COLUMN \"email\";",
            ]
        );
        // SQLite cannot drop a PRIMARY KEY column.
        let mut diff = SchemaDiff::default();
        let mut users = alter("users");
        let mut email = field("email", "TEXT");
        email.is_primary_key = true;
        users.add_fields.push(email);
        diff.alter_models.push(users);
        let sql = SqliteGenerator.generate(&diff);
        assert!(sql.down.is_empty(), "{}", sql.down);
        assert_eq!(sql.irreversible.len(), 1);
        for (needle, diff) in irreversible_diffs() {
            let sql = SqliteGenerator.generate(&diff);
            if sql.up.is_empty() {
                continue;
            }
            assert!(sql.down.is_empty(), "{needle}: {}", sql.down);
            assert!(!sql.irreversible.is_empty(), "{needle}");
        }
    }

    #[test]
    fn mssql_down_inverts_reversible_changes_and_refuses_irreversible_ones() {
        let sql = MssqlGenerator.generate(&create_and_alter_mix());
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        assert_eq!(
            statements(&sql.down, "\n\nGO\n\n"),
            vec![
                "ALTER TABLE [users] DROP CONSTRAINT [users_tag_id_fkey];",
                "DROP INDEX [users_tag_id_idx] ON [users];",
                "ALTER TABLE [users] DROP COLUMN [tag_id];",
                "DROP TABLE IF EXISTS [tags];",
            ]
        );
        // A column with a (server-named) default constraint is dropped after it.
        let mut diff = SchemaDiff::default();
        let mut users = alter("users");
        let mut flag = field("flag", "BIT");
        flag.default = Some("0".to_string());
        users.add_fields.push(flag);
        diff.alter_models.push(users);
        assert!(
            MssqlGenerator
                .generate(&diff)
                .down
                .ends_with("DROP COLUMN [flag];")
        );
        for (needle, diff) in irreversible_diffs() {
            let sql = MssqlGenerator.generate(&diff);
            if sql.up.is_empty() {
                continue;
            }
            assert!(sql.down.is_empty(), "{needle}: {}", sql.down);
            assert!(!sql.irreversible.is_empty(), "{needle}");
        }
    }

    #[test]
    fn duckdb_down_inverts_reversible_changes_and_refuses_irreversible_ones() {
        let mut diff = create_and_alter_mix();
        // DuckDB cannot drop a constraint from an existing table.
        diff.alter_models[0].add_foreign_keys.clear();
        let sql = DuckDbSqlGenerator.generate(&diff);
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        assert_eq!(
            statements(&sql.down, "\n\n"),
            vec![
                "DROP INDEX IF EXISTS \"users_tag_id_idx\";",
                "ALTER TABLE \"users\" DROP COLUMN \"tag_id\";",
                "DROP TABLE IF EXISTS \"tags\";",
            ]
        );
        assert!(
            DuckDbSqlGenerator
                .generate(&create_and_alter_mix())
                .down
                .is_empty()
        );
        for (needle, diff) in irreversible_diffs() {
            let sql = DuckDbSqlGenerator.generate(&diff);
            if sql.up.is_empty() {
                continue;
            }
            assert!(sql.down.is_empty(), "{needle}: {}", sql.down);
            assert!(!sql.irreversible.is_empty(), "{needle}");
        }
    }

    fn default_removed(column: &str, old: &str) -> SchemaDiff {
        let mut diff = SchemaDiff::default();
        let mut users = alter("users");
        users.alter_fields.push(FieldAlterDiff {
            name: column.to_string(),
            column_name: column.to_string(),
            old_type: None,
            new_type: None,
            old_nullable: Some(false),
            new_nullable: None,
            old_default: Some(old.to_string()),
            new_default: None,
        });
        diff.alter_models.push(users);
        diff
    }

    /// Removing a default drops it; where the dialect has a down, the down
    /// restores the old default.
    #[test]
    fn a_removed_default_is_dropped_by_every_dialect() {
        let diff = default_removed("score", "0");
        for sql in [
            PostgresSqlGenerator.generate(&diff),
            DuckDbSqlGenerator.generate(&diff),
        ] {
            assert_eq!(
                statements(&sql.up, "\n\n"),
                vec!["ALTER TABLE \"users\" ALTER COLUMN \"score\" DROP DEFAULT;"]
            );
            assert_eq!(
                statements(&sql.down, "\n\n"),
                vec!["ALTER TABLE \"users\" ALTER COLUMN \"score\" SET DEFAULT 0;"]
            );
            assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        }
        let mysql = MySqlGenerator.generate(&diff);
        assert!(
            mysql
                .up
                .contains("ALTER TABLE `users` ALTER COLUMN `score` DROP DEFAULT;"),
            "{}",
            mysql.up
        );
        let mssql = MssqlGenerator.generate(&diff);
        assert!(
            mssql.up.contains("sys.default_constraints") && mssql.up.contains("DROP CONSTRAINT"),
            "{}",
            mssql.up
        );
        let sqlite = SqliteGenerator.generate(&diff);
        assert!(
            sqlite
                .warnings
                .iter()
                .any(|w| w.contains("score") && w.contains("default")),
            "{:?}",
            sqlite.warnings
        );
    }

    /// An MSSQL default change drops the old (server-named) default
    /// constraint before adding the new one.
    #[test]
    fn mssql_default_change_drops_the_old_constraint_first() {
        let mut diff = default_removed("score", "0");
        diff.alter_models[0].alter_fields[0].new_default = Some("1".to_string());
        let up = MssqlGenerator.generate(&diff).up;
        let drop = up.find("DROP CONSTRAINT").expect(&up);
        let add = up
            .find("ADD CONSTRAINT [DF_users_score] DEFAULT 1")
            .expect(&up);
        assert!(drop < add, "{up}");
    }

    /// Relaxing NOT NULL is undone by restoring it.
    #[test]
    fn relaxing_not_null_is_reversible() {
        let mut diff = SchemaDiff::default();
        let mut users = alter("users");
        users.alter_fields.push(FieldAlterDiff {
            name: "age".to_string(),
            column_name: "age".to_string(),
            old_type: None,
            new_type: None,
            old_nullable: Some(false),
            new_nullable: Some(true),
            old_default: None,
            new_default: None,
        });
        diff.alter_models.push(users);
        for sql in [
            PostgresSqlGenerator.generate(&diff),
            DuckDbSqlGenerator.generate(&diff),
        ] {
            assert_eq!(
                statements(&sql.up, "\n\n"),
                vec!["ALTER TABLE \"users\" ALTER COLUMN \"age\" DROP NOT NULL;"]
            );
            assert_eq!(
                statements(&sql.down, "\n\n"),
                vec!["ALTER TABLE \"users\" ALTER COLUMN \"age\" SET NOT NULL;"]
            );
            assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
        }
    }

    /// `uuid()` renders as each dialect's UUID generator.
    #[test]
    fn uuid_defaults_use_each_dialects_generator() {
        let mut diff = SchemaDiff::default();
        let mut m = model("users");
        let mut token = field("token", "TEXT");
        token.default = Some("gen_random_uuid()".to_string());
        m.fields.push(token);
        diff.create_models.push(m);
        for (up, expected) in [
            (
                PostgresSqlGenerator.generate(&diff).up,
                "DEFAULT gen_random_uuid()",
            ),
            (
                DuckDbSqlGenerator.generate(&diff).up,
                "DEFAULT gen_random_uuid()",
            ),
            (MySqlGenerator.generate(&diff).up, "DEFAULT (UUID())"),
            (MssqlGenerator.generate(&diff).up, "DEFAULT NEWID()"),
            (
                SqliteGenerator.generate(&diff).up,
                "DEFAULT (lower(hex(randomblob(16))))",
            ),
        ] {
            assert!(up.contains(expected), "{expected}: {up}");
        }
    }
}

/// The statements of indexes, UNIQUE constraints and the foreign keys that
/// reference them, on MySQL and SQL Server.
#[cfg(test)]
mod key_order_tests {
    use super::*;
    use crate::dialect::{SqlBackend, SqlDialect};
    use crate::diff::SchemaDiffer;

    fn migration(backend: SqlBackend, from: Option<&str>, to: &str) -> MigrationSql {
        let parse = |text: &str| prax_schema::parse_schema(text).expect("schema parses");
        let mut differ = SchemaDiffer::new(parse(to)).with_backend(backend);
        if let Some(from) = from {
            differ = differ.with_source(parse(from));
        }
        let diff = differ.diff().expect("diff");
        SqlDialect::for_backend(backend).generate_migration(&diff)
    }

    /// `needles` occur in `sql`, in this order.
    fn assert_in_order(sql: &str, needles: &[&str]) {
        let mut from = 0;
        for needle in needles {
            match sql[from..].find(needle) {
                Some(at) => from += at + needle.len(),
                None => panic!("`{needle}` missing or out of order in:\n{sql}"),
            }
        }
    }

    /// Indexes are replaced in the statement that gives a column of theirs a
    /// type, for a foreign key may need one.
    #[test]
    fn mysql_replaces_an_index_with_the_type_of_its_column() {
        let model =
            |fields: &str| format!("model T {{\n  id Int @id\n  a Int\n  e Int\n  {fields}\n}}\n");
        let from = model(
            "d Int\n  @@index([a, d], map: \"x\")\n  @@index([d], map: \"y\")\n  \
             @@index([e], map: \"z\")",
        );
        let to = model("d BigInt\n  @@index([a, e], map: \"w\")\n  @@index([a], map: \"x\")");
        let sql = migration(SqlBackend::MySql, Some(&from), &to);
        assert_eq!(
            sql.up,
            "ALTER TABLE `T` DROP INDEX `y`, DROP INDEX `z`, DROP INDEX `x`, MODIFY COLUMN `d` \
             BIGINT NOT NULL, ADD INDEX `w` (`a`, `e`), ADD INDEX `x` (`a`);"
        );
        assert_eq!(sql.irreversible.len(), 1, "{:?}", sql.irreversible);
    }

    /// SQL Server drops an index to create it again in a transaction, both
    /// ways, and so a primary key; a statement alone needs none, nor do
    /// changes that only add.
    #[test]
    fn mssql_replaces_an_index_in_a_transaction() {
        let model = |rest: &str| format!("model T {{\n  id Int @id\n  a Int\n  b Int\n{rest}}}\n");
        let (one, two) = (
            model("  @@index([a], map: \"x\")\n"),
            model("  @@index([a, b], map: \"x\")\n"),
        );
        let batch = |drop: &str, create: &str| {
            format!("SET XACT_ABORT ON;\nBEGIN TRANSACTION;\n{drop}\n{create}\nCOMMIT TRANSACTION;")
        };
        let sql = migration(SqlBackend::Mssql, Some(&one), &two);
        assert_eq!(
            sql.up,
            batch(
                "DROP INDEX [x] ON [T];",
                "CREATE INDEX [x] ON [T]([a], [b]);"
            )
        );
        assert_eq!(
            sql.down,
            batch("DROP INDEX [x] ON [T];", "CREATE INDEX [x] ON [T]([a]);")
        );
        for sql in [
            migration(SqlBackend::Mssql, Some(&one), &model("")),
            migration(SqlBackend::Mssql, Some(&model("")), &one),
            migration(
                SqlBackend::Mssql,
                Some(&model("")),
                &model("  c Int?\n  @@index([c], map: \"x\")\n"),
            ),
        ] {
            assert!(!sql.up.contains("TRANSACTION"), "{}", sql.up);
        }

        // Each variable is declared once, and what is lost is still named.
        let from = "model T {\n  id Int @id\n  a Int @default(1)\n  b Int @default(1)\n  \
                    c Int\n  @@index([c, a], map: \"x\")\n}\n";
        let to = "model T {\n  id Int\n  c Int @id\n  @@index([c], map: \"x\")\n}\n";
        let sql = migration(SqlBackend::Mssql, Some(from), to);
        let declared: Vec<&str> = sql
            .up
            .split("DECLARE ")
            .skip(1)
            .filter_map(|s| s.split(' ').next())
            .collect();
        let distinct: std::collections::HashSet<_> = declared.iter().collect();
        assert_eq!((declared.len(), distinct.len()), (3, 3), "{}", sql.up);
        assert!(!sql.up.contains("\nGO\n"), "{}", sql.up);
        assert_eq!(sql.irreversible.len(), 2, "{:?}", sql.irreversible);
    }

    /// All changes of tables are in the transaction, from the first foreign
    /// key dropped to the last one added, whichever table it is of; a view,
    /// which has to be alone in its batch, comes after.
    #[test]
    fn mssql_changes_tables_in_one_transaction() {
        let model = |a: &str, action: &str| {
            format!(
                "model U {{\n  id Int @id\n  {a}\n  t T[]\n}}\n\
                 model T {{\n  id Int @id\n  uId Int\n  \
                 u U @relation(fields: [uId], references: [id]{action})\n}}\n"
            )
        };
        let from = model("a Int?", "");
        let to = model("a BigInt?", ", onDelete: Cascade");
        let sql = migration(SqlBackend::Mssql, Some(&from), &to);
        assert_eq!(
            sql.up,
            "SET XACT_ABORT ON;\nBEGIN TRANSACTION;\n\
             ALTER TABLE [T] DROP CONSTRAINT [fk_T_uId];\n\
             ALTER TABLE [U] ALTER COLUMN [a] BIGINT NULL;\n\
             ALTER TABLE [T] ADD CONSTRAINT [fk_T_uId] FOREIGN KEY ([uId]) \
             REFERENCES [U] ([id]) ON DELETE CASCADE;\nCOMMIT TRANSACTION;"
        );
        assert_eq!(sql.irreversible.len(), 1, "{:?}", sql.irreversible);

        // The foreign key alone, both ways.
        let to = model("a Int?", ", onDelete: Cascade");
        let sql = migration(SqlBackend::Mssql, Some(&from), &to);
        for sql in [&sql.up, &sql.down] {
            assert!(sql.starts_with("SET XACT_ABORT ON;\nBEGIN"), "{sql}");
            assert!(!sql.contains("\nGO\n"), "{sql}");
        }
    }

    /// A computed column that may read one the same batch adds is added by a
    /// batch of its own.
    #[test]
    fn mssql_adds_a_computed_column_after_those_it_reads() {
        let model = |rest: &str| format!("model T {{\n  id Int @id\n  a Int\n{rest}}}\n");
        let computed = |expression: &str| format!("  g Int? @generated(\"{expression}\")\n");
        let up = |rest: &str| migration(SqlBackend::Mssql, Some(&model("")), &model(rest)).up;
        assert_eq!(
            up(&computed("a * 2")),
            "ALTER TABLE [T] ADD [g] AS (a * 2) PERSISTED;"
        );
        let sql = up(&format!("  b Int?\n{}", computed("b + len('x')")));
        assert!(
            sql.ends_with("EXEC(N'ALTER TABLE [T] ADD [g] AS (b + len(''x'')) PERSISTED;');"),
            "{sql}"
        );
    }

    /// The names of prax's variables are numbered, not the same text in a
    /// string or a name.
    #[test]
    fn only_variables_are_numbered() {
        assert_eq!(
            number_variables(
                "DECLARE @prax_drop_default nvarchar(max) = (SELECT N'[@prax_drop_default]' + \
                 [@prax_drop_pk]); IF @prax_drop_default IS NOT NULL EXEC sp_executesql \
                 @prax_drop_default; SELECT 'it''s @prax_drop_pk', @other, '@prax_drop_pk",
                2
            ),
            "DECLARE @prax_drop_default_2 nvarchar(max) = (SELECT N'[@prax_drop_default]' + \
             [@prax_drop_pk]); IF @prax_drop_default_2 IS NOT NULL EXEC sp_executesql \
             @prax_drop_default_2; SELECT 'it''s @prax_drop_pk', @other, '@prax_drop_pk"
        );
    }

    /// An index that keeps its name but loses a column that is dropped goes
    /// before the column, and comes back after: SQLite and SQL Server refuse
    /// to drop a column an index covers. MySQL drops the column last.
    #[test]
    fn a_changed_index_makes_way_for_a_dropped_column() {
        let model = |fields: &str, index: &str| {
            format!("model T {{\n  id Int @id\n  {fields}\n  @@index([{index}], map: \"x\")\n}}\n")
        };
        let from = model("a Int\n  b Int", "a, b");
        for (backend, needles) in [
            (
                SqlBackend::Sqlite,
                ["DROP INDEX", "DROP COLUMN", "CREATE INDEX"],
            ),
            (
                SqlBackend::Mssql,
                ["DROP INDEX", "DROP COLUMN", "CREATE INDEX"],
            ),
            (
                SqlBackend::MySql,
                ["DROP INDEX", "ADD INDEX", "DROP COLUMN"],
            ),
        ] {
            let sql = migration(backend, Some(&from), &model("a Int", "a"));
            assert_in_order(&sql.up, &needles);
            let sql = migration(backend, Some(&model("a Int", "a")), &from);
            assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
            assert_in_order(&sql.down, &["DROP INDEX", "DROP COLUMN"]);
        }
    }

    const PARENT: &str = "model Org {\n  id Int @id\n  code Int\n  workers Worker[]\n\n  \
                          @@unique([code(sort: Desc)], map: \"org_code\")\n}\n";
    const CHILD: &str = "model Worker {\n  id Int @id\n  code Int\n  org Org \
                         @relation(fields: [code], references: [code], map: \"worker_org\")\n}\n";

    /// A foreign key referencing an ordered `@@unique` (a unique index, not
    /// a constraint of CREATE TABLE) is added after the index, and the down
    /// drops it before, whether the tables are new or not.
    #[test]
    fn a_foreign_key_follows_the_unique_index_it_references() {
        let after = format!("{PARENT}{CHILD}");
        let old_parent = "model Org {\n  id Int @id\n  code Int\n}\n";
        let old = format!("{old_parent}model Worker {{\n  id Int @id\n  code Int\n}}\n");
        for backend in [SqlBackend::MySql, SqlBackend::Mssql] {
            for from in [None, Some(old_parent), Some(old.as_str())] {
                let sql = migration(backend, from, &after);
                assert_in_order(&sql.up, &["CREATE UNIQUE INDEX", "FOREIGN KEY"]);
                // MySQL's foreign key added to an existing table has no down.
                if backend == SqlBackend::MySql && from == Some(old.as_str()) {
                    assert_eq!(sql.irreversible.len(), 1, "{:?}", sql.irreversible);
                    continue;
                }
                assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
                let drop = match backend {
                    SqlBackend::MySql => "DROP FOREIGN KEY `worker_org`",
                    _ => "DROP CONSTRAINT [worker_org]",
                };
                assert_in_order(&sql.down, &[drop, "DROP INDEX"]);
            }
        }
    }

    /// Both removed: the foreign key goes before the index, and the down
    /// adds it back after.
    #[test]
    fn a_dropped_foreign_key_goes_before_the_unique_index_it_references() {
        let from = format!("{PARENT}{CHILD}");
        let to = "model Org {\n  id Int @id\n  code Int\n}\n\
                  model Worker {\n  id Int @id\n  code Int\n}\n";
        for backend in [SqlBackend::MySql, SqlBackend::Mssql] {
            let sql = migration(backend, Some(&from), to);
            assert_in_order(&sql.up, &["worker_org", "DROP INDEX"]);
            assert_in_order(&sql.down, &["CREATE UNIQUE INDEX", "FOREIGN KEY"]);
        }
    }

    fn doc(attributes: &str) -> String {
        format!("model Doc {{\n  id Int @id\n  a Int\n  b Int\n\n  {attributes}\n}}\n")
    }

    /// `Doc` with unique `doc_ab` on (a, b), as introspection reads it from
    /// SQL Server: a UNIQUE constraint's index, or one of its own.
    fn introspected_doc(is_constraint: bool) -> prax_schema::Schema {
        use crate::introspect::{
            ColumnInfo, ConstraintInfo, IndexInfo, IntrospectionConfig, SchemaBuilder, TableInfo,
        };
        let column = |name: &str| ColumnInfo {
            name: name.to_string(),
            data_type: "integer".to_string(),
            udt_name: "int4".to_string(),
            character_maximum_length: None,
            numeric_precision: None,
            numeric_scale: None,
            datetime_precision: None,
            is_nullable: false,
            column_default: None,
            generated: None,
            ordinal_position: 0,
            comment: None,
        };
        SchemaBuilder::new(IntrospectionConfig::default())
            .with_tables(vec![TableInfo {
                name: "Doc".to_string(),
                schema: "dbo".to_string(),
                table_type: "BASE TABLE".to_string(),
                comment: None,
            }])
            .with_columns("Doc", vec![column("id"), column("a"), column("b")])
            .with_constraints(
                "Doc",
                vec![ConstraintInfo {
                    name: "PK_Doc".to_string(),
                    constraint_type: "PRIMARY KEY".to_string(),
                    table_name: "Doc".to_string(),
                    columns: vec!["id".to_string()],
                    referenced_table: None,
                    referenced_columns: None,
                    on_delete: None,
                    on_update: None,
                    deferrability: Default::default(),
                }],
            )
            .with_indexes(
                "Doc",
                vec![IndexInfo {
                    name: "doc_ab".to_string(),
                    table_name: "Doc".to_string(),
                    columns: vec!["a".to_string(), "b".to_string()],
                    is_unique: true,
                    is_constraint,
                    index_method: "btree".to_string(),
                    ..Default::default()
                }],
            )
            .build()
            .expect("introspected schema")
            .schema
    }

    /// SQL Server refuses `DROP INDEX` on a UNIQUE constraint's index: a
    /// plain `@@unique` is dropped as a constraint, and comes back as what
    /// the database had.
    #[test]
    fn mssql_drops_a_plain_unique_as_a_constraint() {
        let drop = "ALTER TABLE [Doc] DROP CONSTRAINT IF EXISTS [doc_ab];";
        let add = "ALTER TABLE [Doc] ADD CONSTRAINT [doc_ab] UNIQUE ([a], [b]);";
        let index = "CREATE UNIQUE INDEX [doc_ab] ON [Doc]([a], [b]);";
        let from = |source: prax_schema::Schema, to: &str| {
            let diff = SchemaDiffer::new(prax_schema::parse_schema(to).unwrap())
                .with_source(source)
                .with_backend(SqlBackend::Mssql)
                .diff()
                .expect("diff");
            MssqlGenerator.generate(&diff)
        };
        for (to, created) in [
            (doc(""), None),
            (
                doc("@@unique([a, b(sort: Desc)], map: \"doc_ab\")"),
                Some("CREATE UNIQUE INDEX [doc_ab] ON [Doc]([a], [b] DESC);"),
            ),
        ] {
            for (is_constraint, restored) in [(true, add), (false, index)] {
                let sql = from(introspected_doc(is_constraint), &to);
                assert!(sql.up.contains(drop), "{}", sql.up);
                assert!(sql.down.contains(restored), "{}", sql.down);
                if let Some(created) = created {
                    assert_in_order(&sql.up, &[drop, created]);
                    assert_in_order(&sql.down, &["DROP INDEX [doc_ab] ON [Doc];", restored]);
                }
            }
        }
        // One that cannot be a constraint's is an index.
        let ordered = doc("@@unique([a, b(sort: Desc)], map: \"doc_ab\")");
        let sql = migration(SqlBackend::Mssql, Some(&ordered), &doc(""));
        assert_eq!(sql.up, "DROP INDEX [doc_ab] ON [Doc];");
        // One added is a constraint, as in a new table.
        let plain = doc("@@unique([a, b], map: \"doc_ab\")");
        let sql = migration(SqlBackend::Mssql, Some(&doc("")), &plain);
        assert_eq!(sql.up, add);
    }

    /// SQL Server creates a field's `@unique`, in a new table and on a new
    /// column, under the name the differ gives one.
    #[test]
    fn mssql_creates_a_field_level_unique() {
        let user = |extra: &str| format!("model User {{\n  id Int @id\n{extra}}}\n");
        let unique = "[email] NVARCHAR(450) NOT NULL CONSTRAINT [User_email_key] UNIQUE";
        let with_email = user("  email String @unique\n");
        let sql = migration(SqlBackend::Mssql, None, &with_email);
        assert!(sql.up.contains(unique), "{}", sql.up);
        let sql = migration(SqlBackend::Mssql, Some(&user("")), &with_email);
        assert_eq!(sql.up, format!("ALTER TABLE [User] ADD {unique};"));
        // Dropped with its column, the constraint goes first.
        let sql = migration(SqlBackend::Mssql, Some(&with_email), &user(""));
        assert_in_order(
            &sql.up,
            &[
                "DROP CONSTRAINT IF EXISTS [User_email_key]",
                "DROP COLUMN [email]",
            ],
        );
    }

    /// A `String` in a key, an index or a foreign key is `NVARCHAR(450)` on
    /// SQL Server, which refuses `NVARCHAR(MAX)` there; one with a type of
    /// its own keeps it, and any other is `NVARCHAR(MAX)`.
    #[test]
    fn mssql_sizes_a_string_in_a_key_or_index() {
        let schema = "model Org {\n  code String @id\n  name String\n  slug String\n  \
                      a String\n  sized String @unique @db.VarChar(64)\n  \
                      max String @unique @db.NVarChar\n  members Member[]\n\n  \
                      @@unique([slug, a])\n}\n\
                      model Member {\n  id Int @id\n  tag String\n  orgCode String\n  \
                      org Org @relation(fields: [orgCode], references: [code])\n\n  \
                      @@index([tag])\n}\n";
        let up = migration(SqlBackend::Mssql, None, schema).up;
        for column in [
            "[code] NVARCHAR(450)",
            "[name] NVARCHAR(MAX) NOT NULL",
            "[slug] NVARCHAR(450) NOT NULL",
            "[a] NVARCHAR(450) NOT NULL",
            "[sized] VARCHAR(64) NOT NULL",
            "[max] NVARCHAR(MAX) NOT NULL",
            "[tag] NVARCHAR(450) NOT NULL",
            "[orgCode] NVARCHAR(450) NOT NULL",
        ] {
            assert!(up.contains(column), "{column} not in:\n{up}");
        }
        // Columns retyped to String.
        let doc = |ty: &str, index: &str| {
            format!("model Doc {{\n  id Int @id\n  a {ty}\n  {index}\n}}\n")
        };
        for (index, ty) in [("", "NVARCHAR(MAX)"), ("@@index([a])", "NVARCHAR(450)")] {
            let from = doc("Int", "");
            let up = migration(SqlBackend::Mssql, Some(&from), &doc("String", index)).up;
            let alter = format!("ALTER COLUMN [a] {ty} NOT NULL;");
            assert!(up.contains(&alter), "{up}");
        }
    }

    /// An existing `String` column that gets an index is not changed, and the
    /// warning says how to make it one SQL Server can index. One already
    /// indexed, one added with its index, and an `Int` are not warned about.
    #[test]
    fn mssql_warns_about_an_existing_string_column_put_in_a_key() {
        let doc = |fields: &str| format!("model Doc {{\n  id Int @id\n{fields}}}\n");
        let change = |from: &str, to: &str| {
            let to = prax_schema::parse_schema(&doc(to)).unwrap();
            let diff = SchemaDiffer::new(to.clone())
                .with_source(prax_schema::parse_schema(&doc(from)).unwrap())
                .with_backend(SqlBackend::Mssql)
                .diff()
                .expect("diff");
            let up = MssqlGenerator.generate(&diff).up;
            (up, mssql_key_column_warnings(&diff, &to))
        };
        for (to, null) in [
            ("  a String @unique\n", "NOT NULL"),
            ("  a String\n  @@index([a])\n", "NOT NULL"),
            ("  a String?\n  @@index([a])\n", "NULL"),
        ] {
            let from = to.replace(" @unique", "").replace("  @@index([a])\n", "");
            let (up, warnings) = change(&from, to);
            assert!(!up.contains("ALTER COLUMN"), "{up}");
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            let fix = format!("`ALTER TABLE [Doc] ALTER COLUMN [a] NVARCHAR(450) {null};`");
            assert!(warnings[0].contains(&fix), "{warnings:?}");
        }
        for (from, to) in [
            ("  a String @unique\n", "  a String @unique\n  b String\n"),
            ("", "  a String @unique\n"),
            ("  a Int\n", "  a Int @unique\n"),
            (
                "  a String @db.VarChar(9)\n",
                "  a String @unique @db.VarChar(9)\n",
            ),
        ] {
            let (_, warnings) = change(from, to);
            assert!(warnings.is_empty(), "{warnings:?}");
        }
    }

    /// SQL Server renames a unique in place: dropping it fails while a
    /// foreign key references it.
    #[test]
    fn mssql_renames_an_index_in_place() {
        let schema = |map: &str| {
            format!(
                "model Org {{\n  id Int @id\n  a Int\n  b Int\n  members Member[]\n\n  \
                 @@unique([a, b], map: \"{map}\")\n}}\n\
                 model Member {{\n  id Int @id\n  x Int\n  y Int\n  org Org \
                 @relation(fields: [x, y], references: [a, b], map: \"member_org\")\n}}\n"
            )
        };
        let sql = migration(
            SqlBackend::Mssql,
            Some(&schema("org_old")),
            &schema("org_new"),
        );
        assert_eq!(
            sql.up,
            "EXEC sp_rename N'[Org].[org_old]', N'org_new', N'INDEX';"
        );
        assert_eq!(
            sql.down,
            "EXEC sp_rename N'[Org].[org_new]', N'org_old', N'INDEX';"
        );
    }

    /// SQL Server refuses to drop a column with a default or a UNIQUE
    /// constraint, so they go first: from the up that drops the column, and
    /// from the rollback of one that added it.
    #[test]
    fn mssql_drops_a_columns_constraints_before_it() {
        let user = |extra: &str| format!("model User {{\n  id Int @id\n{extra}}}\n");
        let default = "@prax_drop_default";
        let unique = "DROP CONSTRAINT [User_code_key]";
        let column = "DROP COLUMN [code];";
        for (field, first) in [
            ("  code Int @default(1)\n", vec![default]),
            ("  code Int? @unique\n", vec![unique]),
            ("  code Int @unique @default(1)\n", vec![unique, default]),
        ] {
            let sql = migration(SqlBackend::Mssql, Some(&user("")), &user(field));
            assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);
            assert_in_order(&sql.down, &[&first[..], &[column]].concat());
        }
        let with_default = user("  code Int @default(1)\n");
        let sql = migration(SqlBackend::Mssql, Some(&with_default), &user(""));
        assert_in_order(&sql.up, &[default, column]);
        assert_eq!(sql.irreversible, ["ALTER TABLE [User] DROP COLUMN [code];"]);
    }

    /// SQLite refuses `ADD COLUMN ... UNIQUE`: the column is added plain, and
    /// its unique index created after. The rollback drops them in reverse.
    #[test]
    fn sqlite_adds_a_unique_column_with_an_index() {
        let user = |extra: &str| format!("model User {{\n  id Int @id\n{extra}}}\n");
        let sql = migration(
            SqlBackend::Sqlite,
            Some(&user("")),
            &user("  code Int? @unique\n"),
        );
        assert_eq!(
            sql.up,
            "ALTER TABLE \"User\" ADD COLUMN \"code\" INTEGER;\n\n\
             CREATE UNIQUE INDEX \"User_code_key\" ON \"User\"(\"code\");"
        );
        assert_in_order(
            &sql.down,
            &[
                "DROP INDEX IF EXISTS \"User_code_key\";",
                "ALTER TABLE \"User\" DROP COLUMN \"code\";",
            ],
        );
        // A new table has it inline.
        let sql = migration(SqlBackend::Sqlite, None, &user("  code Int? @unique\n"));
        assert!(sql.up.contains("\"code\" INTEGER UNIQUE"), "{}", sql.up);
    }

    /// SQLite refuses to drop a column an index covers, so the index goes
    /// first; a column created UNIQUE with its table cannot be dropped at
    /// all, which is an error once the drop is to be applied.
    #[test]
    fn sqlite_drops_a_columns_index_first_or_refuses() {
        let doc = |a: &str| format!("model Doc {{\n  id Int @id\n{a}}}\n");
        for a in [
            "  a Int @unique(map: \"doc_a\")\n",
            "  a Int\n  @@index([a], map: \"doc_a\")\n",
        ] {
            let sql = migration(SqlBackend::Sqlite, Some(&doc(a)), &doc(""));
            assert_in_order(
                &sql.up,
                &["DROP INDEX IF EXISTS \"doc_a\"", "DROP COLUMN \"a\""],
            );
        }
        let inline = doc("  a Int @unique(map: \"sqlite_autoindex_Doc_1\")\n");
        let diff = SchemaDiffer::new(prax_schema::parse_schema(&doc("")).unwrap())
            .with_source(prax_schema::parse_schema(&inline).unwrap())
            .with_backend(SqlBackend::Sqlite)
            .diff()
            .expect("diff");
        let error = crate::diff::check_sqlite_column_drops(&diff)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("column \"a\" of \"Doc\"") && error.contains("rebuild the table"),
            "{error}"
        );
    }

    /// MySQL refuses to drop an index a foreign key of the table needs, so a
    /// changed one is replaced in one statement.
    #[test]
    fn mysql_replaces_a_changed_index_in_one_statement() {
        let sql = migration(
            SqlBackend::MySql,
            Some(&doc("@@index([a, b], map: \"doc_ab\")")),
            &doc("@@index([a, b(sort: Desc)], map: \"doc_ab\")"),
        );
        assert_eq!(
            sql.up,
            "ALTER TABLE `Doc` DROP INDEX `doc_ab`, ADD INDEX `doc_ab` (`a`, `b` DESC);"
        );
        assert_eq!(
            sql.down,
            "ALTER TABLE `Doc` DROP INDEX `doc_ab`, ADD INDEX `doc_ab` (`a`, `b`);"
        );
    }
}
