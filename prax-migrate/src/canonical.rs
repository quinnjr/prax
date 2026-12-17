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
//! expressions that differ, as written, from the database's;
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
}

/// PostgreSQL's canonical form of schema expressions, as
/// [`canonicalization_sql`] read them back.
#[derive(Debug, Clone, Default)]
pub struct CanonicalForms {
    forms: HashMap<Key, String>,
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
/// the database's, and each index predicate on a table both have.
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
pub fn canonicalization_sql(db_schema: &str, requests: &[CanonicalRequest]) -> String {
    let mut sql =
        String::from("BEGIN;\nCREATE TEMP TABLE _prax_canon_out (n integer, canonical text);\n");
    for (n, request) in requests.iter().enumerate() {
        let temp = format!("_prax_canon_{n}");
        let (create, read) = match &request.kind {
            CanonicalKind::Default { sql_type, .. } => (
                vec![format!(
                    "CREATE TEMP TABLE {temp} (c {sql_type} DEFAULT {})",
                    request.expression
                )],
                format!(
                    "SELECT {n}, pg_get_expr(d.adbin, d.adrelid) FROM pg_attrdef d \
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
                    "SELECT {n}, pg_get_expr(i.indpred, i.indrelid) FROM pg_index i \
                     WHERE i.indrelid = 'pg_temp.{temp}'::regclass"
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
        body.push_str(&format!("  INSERT INTO _prax_canon_out {read};\n"));
        body.push_str("EXCEPTION WHEN OTHERS THEN NULL;\nEND");
        sql.push_str(&format!("DO {};\n", dollar_quote(&body, "prax_canon_do")));
    }
    sql.push_str("SELECT n::text, canonical FROM _prax_canon_out ORDER BY n;\nROLLBACK;\n");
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
    if requests.is_empty() {
        return Ok(CanonicalForms::new());
    }
    let messages = client
        .simple_query(&canonicalization_sql(db_schema, requests))
        .await
        .map_err(|e| {
            crate::MigrationError::Database(format!(
                "failed to read PostgreSQL's form of the schema's expressions: {e}"
            ))
        })?;
    let rows = messages.into_iter().filter_map(|m| match m {
        tokio_postgres::SimpleQueryMessage::Row(row) => {
            let n = row.get(0)?.parse::<usize>().ok()?;
            Some((n, row.get(1)?.to_string()))
        }
        _ => None,
    });
    Ok(CanonicalForms::from_rows(requests, rows))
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
        assert_eq!(sql.matches("EXCEPTION WHEN OTHERS THEN NULL;").count(), 2);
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
