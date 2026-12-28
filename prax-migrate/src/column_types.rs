//! Column types as MySQL, MariaDB and SQL Server report them.
//!
//! Introspection reads a column as the scalar type a schema gives it
//! (`varchar(64)` is a `String`), which says nothing of its length. The type
//! as the database spells it is kept beside it, so that a field with a
//! `@db.*` type can be compared with the column it created.

use prax_schema::Schema;
use prax_schema::ast::{Attribute, AttributeArg, AttributeValue, Field, Ident, Span};

use crate::dialect::SqlBackend;

/// The attribute an introspected field carries its column's type in. No
/// schema declares it.
const COLUMN_TYPE: &str = "prax.columnType";

/// Record that `column` of `table` in `schema`, read from a MySQL, MariaDB
/// or SQL Server database, is of type `sql_type` there (`varchar(64)`,
/// `decimal(10,2)`), for [`SchemaDiffer`](crate::SchemaDiffer) to compare
/// with the `@db.*` type a target schema gives it.
///
/// A field without one is compared by its scalar type alone, so a plain
/// `String` still accepts a column of any length.
pub fn record_column_type(schema: &mut Schema, table: &str, column: &str, sql_type: &str) {
    let span = Span::new(0, 0);
    let field = schema
        .models
        .values_mut()
        .find(|m| m.table_name() == table)
        .and_then(|m| {
            m.fields
                .values_mut()
                .find(|f| !f.is_relation() && crate::diff::field_column_name(f) == column)
        });
    if let Some(field) = field {
        field.attributes.push(Attribute::new(
            Ident::new(COLUMN_TYPE, span),
            vec![AttributeArg::positional(
                AttributeValue::String(sql_type.to_string()),
                span,
            )],
            span,
        ));
    }
}

/// The type [`record_column_type`] recorded for `field`.
pub(crate) fn recorded(field: &Field) -> Option<&str> {
    field.get_attribute(COLUMN_TYPE)?.first_arg()?.as_string()
}

/// Whether a column `backend` reports as `read` is of the type it creates
/// for `declared` (a type as the differ names it). `None` for a backend
/// whose types are not recorded.
pub(crate) fn is_type(backend: SqlBackend, declared: &str, read: &str) -> Option<bool> {
    let canonical: fn(&str) -> String = match backend {
        SqlBackend::MySql => mysql_canonical,
        SqlBackend::Mssql => mssql_canonical,
        SqlBackend::Postgres | SqlBackend::Sqlite | SqlBackend::DuckDb => return None,
    };
    let created = match backend {
        SqlBackend::MySql => crate::sql::mysql_column_type(declared),
        _ => crate::sql::mssql_column_type(declared, false),
    };
    Some(canonical(&created) == canonical(read))
}

/// `NAME(args) rest` in lower case, as `(name, args, rest)`.
fn split(sql_type: &str) -> (String, Vec<String>, String) {
    let lower = sql_type.trim().to_ascii_lowercase();
    match lower.split_once('(') {
        Some((name, tail)) => {
            let (args, rest) = tail.split_once(')').unwrap_or((tail, ""));
            (
                name.trim().to_string(),
                args.split(',').map(|a| a.trim().to_string()).collect(),
                rest.trim().to_string(),
            )
        }
        None => (lower, Vec::new(), String::new()),
    }
}

fn join(name: &str, args: &[String], rest: &str) -> String {
    let mut out = name.to_string();
    if !args.is_empty() {
        out.push_str(&format!("({})", args.join(",")));
    }
    if !rest.is_empty() {
        out.push_str(&format!(" {rest}"));
    }
    out
}

/// `args` with those left out taken from the end of `defaults`.
fn with_defaults(mut args: Vec<String>, defaults: &[&str]) -> Vec<String> {
    for default in defaults.iter().skip(args.len()) {
        args.push((*default).to_string());
    }
    args
}

/// One spelling per MySQL type: synonyms, the display width MariaDB and
/// MySQL 5.7 give integers (but `tinyint(1)`, a boolean), and what a
/// missing length or precision means.
fn mysql_canonical(sql_type: &str) -> String {
    let (name, args, rest) = split(sql_type);
    let (name, args) = match name.as_str() {
        "bool" | "boolean" => ("tinyint", vec!["1".to_string()]),
        "tinyint" if args == ["1"] => ("tinyint", args),
        "integer" => ("int", Vec::new()),
        "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "year" => {
            (name.as_str(), Vec::new())
        }
        "real" | "double precision" => ("double", args),
        "decimal" | "numeric" => ("decimal", with_defaults(args, &["10", "0"])),
        "nvarchar" => ("varchar", args),
        "char" | "binary" | "bit" => (name.as_str(), with_defaults(args, &["1"])),
        "time" | "datetime" | "timestamp" => (name.as_str(), with_defaults(args, &["0"])),
        other => (other, args),
    };
    join(name, &args, &rest)
}

/// One spelling per SQL Server type; see [`mysql_canonical`].
fn mssql_canonical(sql_type: &str) -> String {
    let (name, args, rest) = split(sql_type);
    let (name, args) = match name.as_str() {
        "integer" => ("int", args),
        "decimal" | "numeric" => ("decimal", with_defaults(args, &["18", "0"])),
        "double precision" => ("float", args),
        "char" | "varchar" | "nchar" | "nvarchar" | "binary" | "varbinary" => {
            (name.as_str(), with_defaults(args, &["1"]))
        }
        "time" | "datetime2" | "datetimeoffset" => (name.as_str(), with_defaults(args, &["7"])),
        other => (other, args),
    };
    join(name, &args, &rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SchemaDiff, SchemaDiffer};

    fn schema(field: &str) -> Schema {
        prax_schema::parse_schema(&format!("model T {{\n  id Int @id\n  {field}\n}}\n")).unwrap()
    }

    /// The diff from a database whose column `a`, read as `source`, is a
    /// `read` there, to a schema declaring `target`.
    fn diff(backend: SqlBackend, source: &str, read: &str, target: &str) -> SchemaDiff {
        let mut source = schema(source);
        record_column_type(&mut source, "T", "a", read);
        SchemaDiffer::new(schema(target))
            .with_backend(backend)
            .with_source(source)
            .diff()
            .unwrap()
    }

    /// The types each server reports for the columns prax creates, MySQL
    /// 5.7's and MariaDB's integer widths included, and types that differ.
    #[test]
    fn a_reported_type_is_the_declared_one() {
        for (backend, declared, read, same) in [
            (SqlBackend::MySql, "VARCHAR(64)", "varchar(64)", true),
            (SqlBackend::MySql, "VARCHAR(64)", "varchar(65)", false),
            (SqlBackend::MySql, "VARCHAR(64)", "char(64)", false),
            (SqlBackend::MySql, "NVARCHAR(64)", "varchar(64)", true),
            (SqlBackend::MySql, "DECIMAL(10, 2)", "decimal(10,2)", true),
            (SqlBackend::MySql, "DECIMAL(12)", "decimal(12,0)", true),
            (SqlBackend::MySql, "SMALLINT", "smallint(6)", true),
            (SqlBackend::MySql, "SMALLINT", "smallint unsigned", false),
            (SqlBackend::MySql, "TINYINT", "tinyint(4)", true),
            (SqlBackend::MySql, "TINYINT", "tinyint(1)", false),
            (SqlBackend::MySql, "BOOLEAN", "tinyint(1)", true),
            (SqlBackend::MySql, "YEAR", "year(4)", true),
            (SqlBackend::MySql, "REAL", "double", true),
            (SqlBackend::MySql, "TIME", "time", true),
            (SqlBackend::MySql, "TIME(6)", "time", false),
            (SqlBackend::Mssql, "VARCHAR(64)", "varchar(64)", true),
            (SqlBackend::Mssql, "VARCHAR(64)", "nvarchar(64)", false),
            (SqlBackend::Mssql, "NVARCHAR(MAX)", "nvarchar(max)", true),
            (SqlBackend::Mssql, "NVARCHAR(MAX)", "nvarchar(450)", false),
            (SqlBackend::Mssql, "CHAR", "char(1)", true),
            (SqlBackend::Mssql, "DECIMAL(12)", "decimal(12,0)", true),
            (SqlBackend::Mssql, "DATETIME2", "datetime2(7)", true),
            (SqlBackend::Mssql, "TIME(3)", "time(3)", true),
        ] {
            assert_eq!(
                is_type(backend, declared, read),
                Some(same),
                "{backend:?}: {declared} / {read}"
            );
        }
        assert_eq!(is_type(SqlBackend::Postgres, "TEXT", "text"), None);
    }

    /// A `@db.*` type is compared with the column's: the same one is no
    /// change, even of a type introspection has no scalar for; a time
    /// precision of 6 is not taken for the default.
    #[test]
    fn a_native_type_is_compared_with_the_columns() {
        for (source, read, target, same) in [
            ("a String", "varchar(64)", "a String @db.VarChar(64)", true),
            ("a String", "varchar(64)", "a String @db.VarChar(65)", false),
            ("a Time", "time", "a Time @db.Time(6)", false),
            ("a Time", "time(6)", "a Time @db.Time(6)", true),
            ("a Unsupported(\"year\")", "year", "a Int @db.Year", true),
        ] {
            let diff = diff(SqlBackend::MySql, source, read, target);
            assert_eq!(diff.is_empty(), same, "{read} / {target}");
            assert!(diff.warnings.is_empty(), "{:?}", diff.warnings);
        }
    }

    /// Without a `@db.*` type any column its scalar can be read from is
    /// accepted, and so is one with an unsized type.
    #[test]
    fn a_plain_scalar_accepts_any_length() {
        for (backend, read) in [
            (SqlBackend::MySql, "varchar(64)"),
            (SqlBackend::MySql, "text"),
            (SqlBackend::Mssql, "nvarchar(255)"),
        ] {
            for target in ["a String", "a String @db.Text"] {
                assert!(diff(backend, "a String", read, target).is_empty(), "{read}");
            }
        }
    }

    /// Only the nullability changes: MySQL's `MODIFY COLUMN` and SQL
    /// Server's `ALTER COLUMN` need the type, which is the column's own,
    /// and MySQL's the default, which it would drop.
    #[test]
    fn a_nullability_change_keeps_the_type_and_the_default() {
        let source = "a String @default(\"x\")";
        let target = "a String? @default(\"x\") @db.VarChar(64)";
        let diff = diff(SqlBackend::MySql, source, "varchar(64)", target);
        let sql = crate::MySqlGenerator.generate(&diff);
        assert_eq!(
            sql.up,
            "ALTER TABLE `T` MODIFY COLUMN `a` varchar(64) NULL DEFAULT 'x';"
        );
        assert!(sql.warnings.is_empty(), "{:?}", sql.warnings);
        assert_eq!(
            crate::MssqlGenerator
                .generate(&diff)
                .up
                .split("\n\nGO\n\n")
                .next(),
            Some("ALTER TABLE [T] ALTER COLUMN [a] varchar(64) NULL;")
        );
    }
}
