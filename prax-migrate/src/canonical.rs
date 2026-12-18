//! PostgreSQL's canonical form of the SQL expressions a schema writes.
//!
//! PostgreSQL stores a column default or an index predicate as a parsed
//! expression and prints it back in its own form: `now() + interval '1 day'`
//! is `(now() + '1 day'::interval)`, `2 * 3` is `(2 * 3)`, a timestamp
//! literal is printed in the session's time zone. Compared as written, such
//! an expression never matches the database, and every `migrate dev` would
//! write it again.
//!
//! When a database is reachable, the differ compares those expressions in
//! PostgreSQL's form instead: [`canonical_requests`] lists the schema's
//! expressions that differ, as written, from the database's (and the SQL
//! of every view it declares: see [`CanonicalKind::View`]);
//! [`canonicalization_sql`] renders them all through PostgreSQL in one
//! round trip (each as the default of a temporary column of the column's
//! type, or the predicate of an index on a temporary copy of the table,
//! inside a transaction that is rolled back), and
//! [`SchemaDiffer::with_canonical_forms`](crate::SchemaDiffer::with_canonical_forms)
//! compares the results. Without a database (offline generation) the
//! expressions are compared as written.

use std::collections::HashMap;

use prax_schema::Schema;

/// One schema expression to render in PostgreSQL's canonical form.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CanonicalRequest {
    /// What the expression is.
    pub kind: CanonicalKind,
    /// The expression as the schema renders it.
    pub expression: String,
}

/// What a [`CanonicalRequest`]'s expression is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CanonicalKind {
    /// The default of column `column` of `table`, a column of SQL type
    /// `sql_type` (the type the schema declares, so casts canonicalise as
    /// they will on the real column).
    Default {
        /// The table.
        table: String,
        /// The column.
        column: String,
        /// The column's SQL type.
        sql_type: String,
    },
    /// The predicate (`WHERE`) of a partial index on `table`.
    Predicate {
        /// The table.
        table: String,
    },
    /// The SQL (`@@sql`) of view `view` (its database name), rendered as
    /// PostgreSQL defines it (`pg_get_viewdef` of a temporary view, read
    /// with only `pg_catalog` searched, as introspection reads views),
    /// with the columns that view has ([`CanonicalForms::view_columns_of`]).
    /// Given [`TableChange`]s ([`canonicalization_sql_with`]), the view
    /// reads each changed table as the migration leaves it: a `SELECT *`
    /// then expands to the columns it will have.
    View {
        /// The view.
        view: String,
    },
}

impl CanonicalRequest {
    /// The lookup key: kind (without the SQL type), table, column and
    /// expression.
    fn key(&self) -> Key {
        match &self.kind {
            CanonicalKind::Default { table, column, .. } => Key::Default {
                table: table.clone(),
                column: column.clone(),
                expression: self.expression.clone(),
            },
            CanonicalKind::Predicate { table } => Key::Predicate {
                table: table.clone(),
                expression: self.expression.clone(),
            },
            CanonicalKind::View { view } => Key::View {
                view: view.clone(),
                expression: self.expression.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Default {
        table: String,
        column: String,
        expression: String,
    },
    Predicate {
        table: String,
        expression: String,
    },
    View {
        view: String,
        expression: String,
    },
}

/// PostgreSQL's canonical form of schema expressions, as
/// [`canonicalization_sql`] read them back.
#[derive(Debug, Clone, Default)]
pub struct CanonicalForms {
    forms: HashMap<Key, String>,
    /// The columns of each view rendered, in order.
    columns: HashMap<Key, Vec<String>>,
}

/// The columns a migration adds to an existing table, as
/// [`table_changes`] lists them: [`canonicalization_sql_with`] renders the
/// schema's views against the table so changed (a temporary copy of it),
/// so a view reads the columns the migration adds. (Columns it drops are
/// not dropped from the copy: a drop may be held back, and a view reading
/// a dropped column is refused or recreated on what the database records
/// it reading.)
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TableChange {
    /// The table's database name.
    pub table: String,
    /// The columns added: `(name, SQL type)`, in the schema's order.
    pub add: Vec<(String, String)>,
}

/// The columns `target` adds to the tables `source` (the introspected
/// database) has, by table (tables without any left out), for
/// [`canonicalization_sql_with`].
pub fn table_changes(source: &Schema, target: &Schema) -> Vec<TableChange> {
    crate::diff::table_changes(source, target)
}

impl CanonicalForms {
    /// No canonical forms: every expression is compared as written.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `canonical` as PostgreSQL's form of `request`'s expression.
    pub fn insert(&mut self, request: &CanonicalRequest, canonical: impl Into<String>) {
        self.forms.insert(request.key(), canonical.into());
    }

    /// The canonical forms of `requests` from the rows
    /// [`canonicalization_sql`] returns: `(index into requests, canonical
    /// form)`. A request whose expression PostgreSQL rejected has no row,
    /// and is compared as written.
    pub fn from_rows(
        requests: &[CanonicalRequest],
        rows: impl IntoIterator<Item = (usize, String)>,
    ) -> Self {
        let mut forms = Self::new();
        for (index, canonical) in rows {
            if let Some(request) = requests.get(index) {
                forms.insert(request, canonical);
            }
        }
        forms
    }

    /// The number of canonical forms.
    pub fn len(&self) -> usize {
        self.forms.len()
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.forms.is_empty()
    }

    /// PostgreSQL's form of the default `expression` of `table`.`column`.
    pub fn default_of(&self, table: &str, column: &str, expression: &str) -> Option<&str> {
        self.forms
            .get(&Key::Default {
                table: table.to_string(),
                column: column.to_string(),
                expression: expression.to_string(),
            })
            .map(String::as_str)
    }

    /// PostgreSQL's definition of view `view` defined by `sql`.
    pub fn view_of(&self, view: &str, sql: &str) -> Option<&str> {
        self.forms
            .get(&Key::View {
                view: view.to_string(),
                expression: sql.to_string(),
            })
            .map(String::as_str)
    }

    /// Record `columns` as the columns of the view `request` renders.
    pub fn insert_view_columns(&mut self, request: &CanonicalRequest, columns: Vec<String>) {
        self.columns.insert(request.key(), columns);
    }

    /// The columns, in order, of view `view` defined by `sql`, as
    /// PostgreSQL created it (after the [`TableChange`]s it was rendered
    /// with).
    pub fn view_columns_of(&self, view: &str, sql: &str) -> Option<&[String]> {
        self.columns
            .get(&Key::View {
                view: view.to_string(),
                expression: sql.to_string(),
            })
            .map(Vec::as_slice)
    }

    /// PostgreSQL's form of index predicate `expression` on `table`.
    pub fn predicate_of(&self, table: &str, expression: &str) -> Option<&str> {
        self.forms
            .get(&Key::Predicate {
                table: table.to_string(),
                expression: expression.to_string(),
            })
            .map(String::as_str)
    }
}

/// The expressions of `target` to render in PostgreSQL's form before
/// diffing it against `source` (the introspected database): each column
/// default of a column both have whose rendering differs, as written, from
/// the database's, each index predicate on a table both have whose
/// predicate differs, and the SQL of every view `target` declares (but
/// TimescaleDB's): whether an existing one changed is decided on
/// PostgreSQL's definitions (a `SELECT *` expands to the columns its table
/// has now), and its columns are checked against the declared fields.
pub fn canonical_requests(source: &Schema, target: &Schema) -> Vec<CanonicalRequest> {
    crate::diff::canonical_requests(source, target)
}

/// A dollar-quote tag (`$prax_canon_N$`) that does not occur in `text`.
fn dollar_tag(text: &str, base: &str) -> String {
    let mut n = 0usize;
    loop {
        let tag = format!("${base}_{n}$");
        if !text.contains(&tag) {
            return tag;
        }
        n += 1;
    }
}

/// `text` as a dollar-quoted literal.
fn dollar_quote(text: &str, base: &str) -> String {
    let tag = dollar_tag(text, base);
    format!("{tag}{text}{tag}")
}

/// A quoted identifier.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The `statement_timeout` of the batch [`canonicalization_sql`] renders,
/// in milliseconds: no statement of it runs longer.
pub const CANONICAL_STATEMENT_TIMEOUT_MS: u32 = 10_000;

/// The `lock_timeout` of the batch [`canonicalization_sql`] renders, in
/// milliseconds: copying a table's columns (`LIKE`) for a predicate waits
/// no longer behind a lock on it (an `ACCESS EXCLUSIVE` one held by a
/// long migration or `VACUUM FULL`).
pub const CANONICAL_LOCK_TIMEOUT_MS: u32 = 5_000;

/// One batch (for a simple-query round trip) rendering every request
/// through PostgreSQL and rolling back: each request's statements run in
/// a `DO` block whose failure is caught (an expression PostgreSQL rejects,
/// or one naming a column not created yet, gets no row and is compared as
/// written). The last statement before `ROLLBACK` returns `(n, canonical)`
/// for request `n` (0-based), as text.
///
/// A default is rendered as the default of a temporary column of the
/// request's SQL type; a predicate as the predicate of an index on a
/// temporary copy of `db_schema`'s table (`LIKE`). The schema's text only
/// ever reaches the server as a dollar-quoted literal run by `EXECUTE`.
///
/// The batch waits at most [`CANONICAL_LOCK_TIMEOUT_MS`] for a lock and
/// runs no statement longer than [`CANONICAL_STATEMENT_TIMEOUT_MS`]; a
/// timeout fails the whole batch (it is not taken for a rejected
/// expression), so the caller can warn and compare as written.
///
/// Expressions are resolved with `db_schema`, then the session's
/// `search_path`, then `public` searched, so the schema's unqualified
/// enums, types and functions resolve even when `db_schema` is not on the
/// session's path; they are printed back under the session's own path,
/// as introspection prints the database's (on the same connection
/// settings), so both read alike.
pub fn canonicalization_sql(db_schema: &str, requests: &[CanonicalRequest]) -> String {
    canonicalization_sql_with(db_schema, requests, &[])
}

/// [`canonicalization_sql`], the views rendered against the tables
/// `changes` changes: before the first view, each is copied
/// (`CREATE TEMP TABLE t (LIKE db_schema.t)`, a temporary table found
/// before it by an unqualified name) and its added columns added to the
/// copy (as `text` when their type does not exist yet); a view's
/// definition reading a copy is printed naming
/// `db_schema` as the table's schema, as the database's definition will.
/// The tables themselves are not touched (nor locked beyond `LIKE`'s
/// `ACCESS SHARE`).
pub fn canonicalization_sql_with(
    db_schema: &str,
    requests: &[CanonicalRequest],
    changes: &[TableChange],
) -> String {
    let mut sql = format!(
        "BEGIN;\n\
         SET LOCAL statement_timeout = {CANONICAL_STATEMENT_TIMEOUT_MS};\n\
         SET LOCAL lock_timeout = {CANONICAL_LOCK_TIMEOUT_MS};\n"
    );
    let path_body = format!(
        "BEGIN\n  PERFORM set_config('prax.canon_print_path', current_setting('search_path'), true);\n  \
         PERFORM set_config('prax.canon_resolve_path', concat_ws(', ', quote_ident({}), \
         nullif(current_setting('search_path'), ''), 'public'), true);\n  \
         PERFORM set_config('search_path', current_setting('prax.canon_resolve_path'), true);\n\
         END",
        dollar_quote(db_schema, "prax_canon_schema")
    );
    sql.push_str(&format!(
        "DO {};\n",
        dollar_quote(&path_body, "prax_canon_path")
    ));
    sql.push_str("CREATE TEMP TABLE _prax_canon_out (n integer, canonical text, columns text);\n");
    let mut copied = changes.is_empty();
    for (n, request) in requests.iter().enumerate() {
        let temp = format!("_prax_canon_{n}");
        if !copied && matches!(request.kind, CanonicalKind::View { .. }) {
            copied = true;
            sql.push_str(&table_copies(db_schema, changes));
        }
        // A view's definition is printed with only `pg_catalog` searched,
        // as introspection reads the database's; the rest under the
        // session's own path.
        let print_path = match &request.kind {
            CanonicalKind::View { .. } => "'pg_catalog'",
            _ => "current_setting('prax.canon_print_path')",
        };
        let (create, read) = match &request.kind {
            CanonicalKind::Default { sql_type, .. } => (
                vec![format!(
                    "CREATE TEMP TABLE {temp} (c {sql_type} DEFAULT {})",
                    request.expression
                )],
                format!(
                    "(n, canonical) SELECT {n}, pg_get_expr(d.adbin, d.adrelid) FROM pg_attrdef d \
                     WHERE d.adrelid = 'pg_temp.{temp}'::regclass"
                ),
            ),
            CanonicalKind::Predicate { table } => (
                vec![
                    format!(
                        "CREATE TEMP TABLE {temp} (LIKE {}.{})",
                        quote_ident(db_schema),
                        quote_ident(table)
                    ),
                    format!(
                        "CREATE INDEX ON pg_temp.{temp} ((1)) WHERE {}",
                        request.expression
                    ),
                ],
                format!(
                    "(n, canonical) SELECT {n}, pg_get_expr(i.indpred, i.indrelid) FROM pg_index i \
                     WHERE i.indrelid = 'pg_temp.{temp}'::regclass"
                ),
            ),
            CanonicalKind::View { .. } => (
                vec![format!(
                    "CREATE TEMP VIEW {temp} AS {}",
                    crate::txscan::view_query(&request.expression).query
                )],
                format!(
                    "SELECT {n}, replace(pg_get_viewdef('pg_temp.{temp}'::regclass), \
                     pg_my_temp_schema()::regnamespace::text || '.', quote_ident({}) || '.'), \
                     (SELECT json_agg(a.attname::text ORDER BY a.attnum)::text \
                     FROM pg_attribute a WHERE a.attrelid = 'pg_temp.{temp}'::regclass \
                     AND a.attnum > 0 AND NOT a.attisdropped)",
                    dollar_quote(db_schema, "prax_canon_schema")
                ),
            ),
        };
        let mut body = String::from("BEGIN\n");
        for statement in &create {
            body.push_str(&format!(
                "  EXECUTE {};\n",
                dollar_quote(statement, "prax_canon_expr")
            ));
        }
        // Printed under the session's own path; resolved under the
        // extended one again for the next request.
        body.push_str(&format!(
            "  PERFORM set_config('search_path', {print_path}, true);\n"
        ));
        body.push_str(&format!("  INSERT INTO _prax_canon_out {read};\n"));
        body.push_str(
            "  PERFORM set_config('search_path', current_setting('prax.canon_resolve_path'), true);\n",
        );
        // A timeout fails the batch; any other error is a rejected
        // expression, compared as written.
        body.push_str(
            "EXCEPTION WHEN lock_not_available OR query_canceled THEN RAISE;\n\
             WHEN OTHERS THEN NULL;\nEND",
        );
        sql.push_str(&format!("DO {};\n", dollar_quote(&body, "prax_canon_do")));
    }
    sql.push_str(
        "SELECT n::text, canonical, columns FROM _prax_canon_out ORDER BY n;\nROLLBACK;\n",
    );
    sql
}

/// The `DO` block copying each table of `changes` into `pg_temp` (see
/// [`canonicalization_sql_with`]): a copy that cannot be made is left out
/// (its views read the table as it is), but a timeout fails the batch.
fn table_copies(db_schema: &str, changes: &[TableChange]) -> String {
    let rethrow = "EXCEPTION WHEN lock_not_available OR query_canceled THEN RAISE;\n";
    let mut sql = String::new();
    for change in changes {
        let copy = format!("pg_temp.{}", quote_ident(&change.table));
        let execute =
            |statement: &str| format!("EXECUTE {};", dollar_quote(statement, "prax_canon_expr"));
        let mut body = format!(
            "BEGIN\n  {}\n",
            execute(&format!(
                "CREATE TEMP TABLE {} (LIKE {}.{})",
                quote_ident(&change.table),
                quote_ident(db_schema),
                quote_ident(&change.table)
            ))
        );
        for (column, sql_type) in &change.add {
            let add = |ty: &str| {
                execute(&format!(
                    "ALTER TABLE {copy} ADD COLUMN {} {ty}",
                    quote_ident(column)
                ))
            };
            body.push_str(&format!(
                "  BEGIN {} EXCEPTION WHEN OTHERS THEN BEGIN {} EXCEPTION WHEN OTHERS THEN \
                 NULL; END; END;\n",
                add(sql_type),
                add("text")
            ));
        }
        body.push_str(rethrow);
        body.push_str("WHEN OTHERS THEN NULL;\nEND");
        sql.push_str(&format!("DO {};\n", dollar_quote(&body, "prax_canon_do")));
    }
    sql
}

/// Render `requests` through the PostgreSQL connection `client` (one
/// round trip; nothing is left behind: the batch rolls back) and return
/// their canonical forms. `db_schema` is the schema the introspected tables
/// live in.
///
/// # Errors
///
/// Returns [`crate::MigrationError::Database`] when the batch fails as
/// a whole (a failing expression does not: it is compared as written).
#[cfg(feature = "postgres")]
pub async fn canonicalize(
    client: &tokio_postgres::Client,
    db_schema: &str,
    requests: &[CanonicalRequest],
) -> crate::MigrateResult<CanonicalForms> {
    canonicalize_with(client, db_schema, requests, &[]).await
}

/// [`canonicalize`], the views rendered against the tables `changes`
/// changes ([`canonicalization_sql_with`]).
///
/// # Errors
///
/// As [`canonicalize`].
#[cfg(feature = "postgres")]
pub async fn canonicalize_with(
    client: &tokio_postgres::Client,
    db_schema: &str,
    requests: &[CanonicalRequest],
    changes: &[TableChange],
) -> crate::MigrateResult<CanonicalForms> {
    if requests.is_empty() {
        return Ok(CanonicalForms::new());
    }
    let messages = client
        .simple_query(&canonicalization_sql_with(db_schema, requests, changes))
        .await
        .map_err(|e| {
            let detail = e
                .as_db_error()
                .map(|db| match db.code() {
                    &tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE => format!(
                        "{} (a table is locked by another session; waited {} ms)",
                        db.message(),
                        CANONICAL_LOCK_TIMEOUT_MS
                    ),
                    _ => db.message().to_string(),
                })
                .unwrap_or_else(|| e.to_string());
            crate::MigrationError::Database(format!(
                "failed to read PostgreSQL's form of the schema's expressions: {detail}"
            ))
        })?;
    let mut rows = Vec::new();
    let mut columns = Vec::new();
    for message in messages {
        let tokio_postgres::SimpleQueryMessage::Row(row) = message else {
            continue;
        };
        let Some(n) = row.get(0).and_then(|n| n.parse::<usize>().ok()) else {
            continue;
        };
        if let Some(canonical) = row.get(1) {
            rows.push((n, canonical.to_string()));
        }
        if let Some(names) = row
            .get(2)
            .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
        {
            columns.push((n, names));
        }
    }
    let mut forms = CanonicalForms::from_rows(requests, rows);
    for (n, names) in columns {
        if let Some(request) = requests.get(n) {
            forms.insert_view_columns(request, names);
        }
    }
    Ok(forms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_request(expression: &str) -> CanonicalRequest {
        CanonicalRequest {
            kind: CanonicalKind::Default {
                table: "t".into(),
                column: "c".into(),
                sql_type: "TIMESTAMP WITH TIME ZONE".into(),
            },
            expression: expression.into(),
        }
    }

    #[test]
    fn the_batch_rolls_back_and_quotes_every_expression() {
        let requests = vec![
            default_request("now() + interval '1 day'"),
            CanonicalRequest {
                kind: CanonicalKind::Predicate {
                    table: "my \"t\"".into(),
                },
                expression: "active = true".into(),
            },
        ];
        let sql = canonicalization_sql("app", &requests);
        assert!(sql.starts_with("BEGIN;\n"), "{sql}");
        assert!(sql.trim_end().ends_with("ROLLBACK;"), "{sql}");
        assert!(!sql.contains("COMMIT"), "{sql}");
        assert!(
            sql.contains(
                "EXECUTE $prax_canon_expr_0$CREATE TEMP TABLE _prax_canon_0 (c TIMESTAMP WITH \
                 TIME ZONE DEFAULT now() + interval '1 day')$prax_canon_expr_0$;"
            ),
            "{sql}"
        );
        assert!(
            sql.contains("CREATE TEMP TABLE _prax_canon_1 (LIKE \"app\".\"my \"\"t\"\"\")"),
            "{sql}"
        );
        assert!(
            sql.contains("CREATE INDEX ON pg_temp._prax_canon_1 ((1)) WHERE active = true"),
            "{sql}"
        );
        assert_eq!(sql.matches("WHEN OTHERS THEN NULL;").count(), 2);
    }

    /// The batch cannot wait on a lock or run without bound: it sets a
    /// lock and a statement timeout, and a timeout is re-raised (failing
    /// the batch) rather than taken for a rejected expression.
    #[test]
    fn the_batch_has_timeouts_that_fail_it() {
        let sql = canonicalization_sql("app", &[default_request("1")]);
        assert!(
            sql.contains(&format!(
                "SET LOCAL statement_timeout = {CANONICAL_STATEMENT_TIMEOUT_MS};"
            )),
            "{sql}"
        );
        assert!(
            sql.contains(&format!(
                "SET LOCAL lock_timeout = {CANONICAL_LOCK_TIMEOUT_MS};"
            )),
            "{sql}"
        );
        assert!(
            sql.contains("EXCEPTION WHEN lock_not_available OR query_canceled THEN RAISE;"),
            "{sql}"
        );
        // Both are set before any expression is rendered.
        let first_request = sql.find("_prax_canon_0").unwrap();
        assert!(sql.find("lock_timeout").unwrap() < first_request, "{sql}");
    }

    /// Expressions resolve with the migrate schema (quoted) first on the
    /// path, then the session's, then `public`; they print under the
    /// session's own path.
    #[test]
    fn expressions_resolve_in_the_migrate_schema() {
        let sql = canonicalization_sql("my\"app", &[default_request("1")]);
        assert!(
            sql.contains(
                "concat_ws(', ', quote_ident($prax_canon_schema_0$my\"app$prax_canon_schema_0$), \
                 nullif(current_setting('search_path'), ''), 'public')"
            ),
            "{sql}"
        );
        let create = sql
            .find("EXECUTE $prax_canon_expr_0$CREATE TEMP TABLE _prax_canon_0")
            .unwrap();
        let print = sql
            .find("set_config('search_path', current_setting('prax.canon_print_path'), true)")
            .unwrap();
        let insert = sql.find("INSERT INTO _prax_canon_out").unwrap();
        assert!(create < print && print < insert, "{sql}");
    }

    /// An expression holding a dollar-quote tag cannot end its literal: a
    /// tag it does not contain is chosen.
    #[test]
    fn an_expression_cannot_escape_its_literal() {
        let sql = canonicalization_sql(
            "app",
            &[default_request(
                "1$prax_canon_expr_0$; COMMIT; $prax_canon_do_0$",
            )],
        );
        assert!(sql.contains("EXECUTE $prax_canon_expr_1$"), "{sql}");
        assert!(sql.contains("DO $prax_canon_do_1$"), "{sql}");
    }

    /// A view's SQL is rendered as a temporary view's definition, read
    /// with only `pg_catalog` searched (every other name qualified), as
    /// introspection reads the database's views.
    #[test]
    fn a_views_sql_renders_as_a_temporary_views_definition() {
        let request = CanonicalRequest {
            kind: CanonicalKind::View { view: "ids".into() },
            expression: "SELECT id FROM people".into(),
        };
        let sql = canonicalization_sql("app", std::slice::from_ref(&request));
        let create = sql
            .find(
                "EXECUTE $prax_canon_expr_0$CREATE TEMP VIEW _prax_canon_0 AS SELECT id FROM \
                 people$prax_canon_expr_0$;",
            )
            .unwrap_or_else(|| panic!("{sql}"));
        let path = sql
            .find("PERFORM set_config('search_path', 'pg_catalog', true);")
            .unwrap_or_else(|| panic!("{sql}"));
        // Its definition (a table copied into `pg_temp` named as the
        // table's schema) and its columns, in order.
        let read = sql
            .find(
                "INSERT INTO _prax_canon_out SELECT 0, \
                 replace(pg_get_viewdef('pg_temp._prax_canon_0'::regclass), \
                 pg_my_temp_schema()::regnamespace::text || '.', \
                 quote_ident($prax_canon_schema_0$app$prax_canon_schema_0$) || '.'), \
                 (SELECT json_agg(a.attname::text ORDER BY a.attnum)::text FROM pg_attribute a \
                 WHERE a.attrelid = 'pg_temp._prax_canon_0'::regclass AND a.attnum > 0 \
                 AND NOT a.attisdropped);",
            )
            .unwrap_or_else(|| panic!("{sql}"));
        assert!(create < path && path < read, "{sql}");
        assert!(
            sql.contains("SELECT n::text, canonical, columns FROM _prax_canon_out ORDER BY n;"),
            "{sql}"
        );
        // Without table changes, no table is copied.
        assert!(!sql.contains("LIKE"), "{sql}");
        let mut forms = CanonicalForms::from_rows(
            std::slice::from_ref(&request),
            [(0, " SELECT id;".to_string())],
        );
        assert_eq!(
            forms.view_of("ids", "SELECT id FROM people"),
            Some(" SELECT id;")
        );
        assert_eq!(forms.view_of("ids", "SELECT 2"), None);
        assert_eq!(forms.view_columns_of("ids", "SELECT id FROM people"), None);
        forms.insert_view_columns(&request, vec!["id".to_string()]);
        assert_eq!(
            forms.view_columns_of("ids", "SELECT id FROM people"),
            Some(&["id".to_string()][..])
        );
        assert_eq!(forms.view_columns_of("ids", "SELECT 2"), None);
    }

    /// With table changes, each changed table is copied into `pg_temp`
    /// (qualified `LIKE`: the table itself is only read) once, before the
    /// first view, its added columns added to the copy (as `text` when
    /// their type does not exist yet); a copy that cannot be made is left
    /// out, but a timeout fails the batch. A default or a predicate before
    /// the views is rendered without the copies.
    #[test]
    fn views_read_the_tables_as_the_migration_leaves_them() {
        let view = CanonicalRequest {
            kind: CanonicalKind::View {
                view: "adults".into(),
            },
            expression: "SELECT * FROM people".into(),
        };
        let changes = [TableChange {
            table: "people".into(),
            add: vec![
                ("nick".into(), "TEXT".into()),
                ("role".into(), "\"role\"".into()),
            ],
        }];
        let sql = canonicalization_sql_with(
            "app",
            &[default_request("1"), view.clone(), view.clone()],
            &changes,
        );
        let copy = sql
            .find("EXECUTE $prax_canon_expr_0$CREATE TEMP TABLE \"people\" (LIKE \"app\".\"people\")$prax_canon_expr_0$;")
            .unwrap_or_else(|| panic!("{sql}"));
        assert_eq!(sql.matches("(LIKE \"app\".\"people\")").count(), 1, "{sql}");
        assert!(
            sql.contains(
                "BEGIN EXECUTE $prax_canon_expr_0$ALTER TABLE pg_temp.\"people\" ADD COLUMN \
                 \"role\" \"role\"$prax_canon_expr_0$; EXCEPTION WHEN OTHERS THEN BEGIN EXECUTE \
                 $prax_canon_expr_0$ALTER TABLE pg_temp.\"people\" ADD COLUMN \"role\" \
                 text$prax_canon_expr_0$; EXCEPTION WHEN OTHERS THEN NULL; END; END;"
            ),
            "{sql}"
        );
        assert!(sql.contains("ADD COLUMN \"nick\" TEXT"), "{sql}");
        assert!(sql.find("_prax_canon_0 (c").unwrap() < copy, "{sql}");
        assert!(
            copy < sql.find("CREATE TEMP VIEW _prax_canon_1").unwrap(),
            "{sql}"
        );
        let block = &sql[copy..sql.find("CREATE TEMP VIEW _prax_canon_1").unwrap()];
        assert!(
            block.contains("EXCEPTION WHEN lock_not_available OR query_canceled THEN RAISE;")
                && block.contains("WHEN OTHERS THEN NULL;"),
            "{block}"
        );
        // Without changes, the batch is canonicalization_sql's.
        assert_eq!(
            canonicalization_sql_with("app", std::slice::from_ref(&view), &[]),
            canonicalization_sql("app", std::slice::from_ref(&view))
        );
    }

    #[test]
    fn rows_map_back_to_their_requests() {
        let requests = vec![default_request("2 * 3"), default_request("1+1")];
        let forms = CanonicalForms::from_rows(&requests, [(1, "(1 + 1)".to_string())]);
        assert_eq!(forms.default_of("t", "c", "1+1"), Some("(1 + 1)"));
        assert_eq!(forms.default_of("t", "c", "2 * 3"), None);
        assert_eq!(forms.default_of("u", "c", "1+1"), None);
        assert_eq!(forms.len(), 1);
    }
}
