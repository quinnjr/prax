//! The comments of tables and columns (`@@comment`, `@comment`), on
//! PostgreSQL.

use prax_schema::ast::{Attribute, Field, Model};

use crate::diff::field_column_name;

/// A comment that is set, changed or removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentDiff {
    /// The column it is on; the table itself when `None`.
    pub column: Option<String>,
    /// The comment there now.
    pub old: Option<String>,
    /// The comment it becomes; `None` for none.
    pub new: Option<String>,
    /// Whether the column is new too, so there is nothing to go back to.
    pub with_column: bool,
}

/// The text of the comment among `attributes`: `None` when they have none,
/// and an empty one for "no comment".
fn declared(attributes: &[Attribute]) -> Option<&str> {
    let comment = attributes.iter().find(|a| a.is("comment"))?;
    comment.first_arg()?.as_string()
}

/// The fields of `model` that are columns.
fn columns(model: &Model) -> impl Iterator<Item = &Field> {
    model.fields.values().filter(|f| !f.is_relation())
}

/// The comments of a new table.
pub(crate) fn of_new_table(model: &Model) -> Vec<CommentDiff> {
    let table = (None, declared(&model.attributes));
    let fields = columns(model).map(|f| (Some(field_column_name(f)), declared(&f.attributes)));
    std::iter::once(table)
        .chain(fields)
        .filter_map(|(column, text)| {
            Some(CommentDiff {
                column: column.map(str::to_string),
                old: None,
                new: Some(text.filter(|t| !t.is_empty())?.to_string()),
                with_column: true,
            })
        })
        .collect()
}

/// The comments of `target`'s table and columns, each by its column with
/// the text `source`, the table in the database, has there and the one
/// `target` declares, and whether the column is new.
fn paired<'a>(
    source: &'a Model,
    target: &'a Model,
) -> impl Iterator<Item = (Option<&'a str>, Option<&'a str>, Option<&'a str>, bool)> {
    let read = |attributes| declared(attributes).filter(|text| !text.is_empty());
    let table = (
        None,
        read(&source.attributes),
        declared(&target.attributes),
        false,
    );
    let fields = columns(target).map(move |field| {
        let name = field_column_name(field);
        let before = columns(source).find(|f| field_column_name(f) == name);
        (
            Some(name),
            before.and_then(|f| read(&f.attributes)),
            declared(&field.attributes),
            before.is_none(),
        )
    });
    std::iter::once(table).chain(fields)
}

/// The comments that change from `source`, the table in the database, to
/// `target`. One `target` says nothing of is left (see [`undeclared`]).
pub(crate) fn changes(source: &Model, target: &Model) -> Vec<CommentDiff> {
    paired(source, target)
        .filter_map(|(column, old, new, with_column)| {
            let new = Some(new?).filter(|text| !text.is_empty());
            (old != new).then(|| CommentDiff {
                column: column.map(str::to_string),
                old: old.map(str::to_string),
                new: new.map(str::to_string),
                with_column,
            })
        })
        .collect()
}

/// What of `source`, the table in the database, has a comment that `target`
/// says nothing of, as `table` or `table.column`.
pub(crate) fn undeclared(source: &Model, target: &Model) -> Vec<String> {
    let table = target.table_name();
    paired(source, target)
        .filter(|(_, old, new, _)| old.is_some() && new.is_none())
        .map(|(column, ..)| column.map_or(table.to_string(), |c| format!("{table}.{c}")))
        .collect()
}

/// Each comment of `model`, as a message that only PostgreSQL has them.
pub(crate) fn unsupported(model: &Model, backend: crate::SqlBackend) -> Vec<String> {
    let message = |at: &str, name: String| {
        format!("{name}: {at}comment is not supported on {backend:?}, only on PostgreSQL")
    };
    let table = declared(&model.attributes).map(|_| message("@@", model.name().to_string()));
    let fields = columns(model)
        .filter(|f| declared(&f.attributes).is_some())
        .map(|f| message("@", format!("{}.{}", model.name(), f.name())));
    table.into_iter().chain(fields).collect()
}

#[cfg(test)]
mod tests {
    use crate::dialect::SqlBackend;
    use crate::diff::SchemaDiffer;
    use crate::sql::PostgresSqlGenerator;

    fn schema(field: &str, model: &str) -> prax_schema::Schema {
        let text = format!("model T {{\n  id Int @id\n  n Int {field}\n  {model}\n}}\n");
        prax_schema::validate_schema(&text).unwrap()
    }

    #[test]
    fn only_postgres_has_comments() {
        let diff = |backend, field, model| {
            let differ = SchemaDiffer::new(schema(field, model)).with_backend(backend);
            differ.diff().map_err(|e| e.to_string())
        };
        for backend in [
            SqlBackend::MySql,
            SqlBackend::Sqlite,
            SqlBackend::Mssql,
            SqlBackend::DuckDb,
        ] {
            let error = diff(backend, "@comment(\"x\")", "").unwrap_err();
            assert!(error.contains("T.n: @comment is not supported"), "{error}");
            let error = diff(backend, "", "@@comment(\"x\")").unwrap_err();
            assert!(error.contains("T: @@comment is not supported"), "{error}");
        }
        assert!(diff(SqlBackend::Postgres, "@comment(\"x\")", "").is_ok());
    }

    #[test]
    fn comments_change_in_place() {
        let sql = |from: (&str, &str), to: (&str, &str)| {
            let diff = SchemaDiffer::new(schema(to.0, to.1))
                .with_source(schema(from.0, from.1))
                .with_backend(SqlBackend::Postgres)
                .diff()
                .unwrap();
            let warnings = diff.warnings.clone();
            (PostgresSqlGenerator.generate(&diff), warnings)
        };
        let (out, _) = sql(
            ("@comment(\"a\")", ""),
            ("@comment(\"it's\")", "@@comment(\"t\")"),
        );
        assert_eq!(
            out.up.trim(),
            "COMMENT ON TABLE \"T\" IS 't';\n\nCOMMENT ON COLUMN \"T\".\"n\" IS 'it''s';"
        );
        assert_eq!(
            out.down.trim(),
            "COMMENT ON COLUMN \"T\".\"n\" IS 'a';\n\nCOMMENT ON TABLE \"T\" IS NULL;"
        );
        let (out, warnings) = sql(("@comment(\"a\")", "@@comment(\"t\")"), ("", ""));
        assert_eq!(out.up.trim(), "");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("T, T.n"), "{warnings:?}");
        let (out, warnings) = sql(("@comment(\"a\")", ""), ("@comment(\"\")", ""));
        assert_eq!(out.up.trim(), "COMMENT ON COLUMN \"T\".\"n\" IS NULL;");
        assert!(warnings.is_empty(), "{warnings:?}");
    }
}
