//! A generated search column: `@generated(tsvector(language: "english",
//! weights: { title: A, content: B }))`.

use serde::{Deserialize, Serialize};
use smol_str::SmolStr;

/// The text search vector of some columns, each with its weight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchVector {
    /// The text search configuration (`english`).
    pub language: String,
    /// Each field searched and its weight (`A` to `D`), in order.
    pub weights: Vec<(SmolStr, SmolStr)>,
}

impl SearchVector {
    /// Its PostgreSQL expression, over the column `column_of` names for
    /// each field.
    pub fn sql(&self, column_of: impl Fn(&str) -> String) -> String {
        let language = self.language.replace('\'', "''");
        let terms: Vec<String> = self
            .weights
            .iter()
            .map(|(field, weight)| {
                let column = column_of(field).replace('"', "\"\"");
                format!(
                    "setweight(to_tsvector('{language}'::regconfig, coalesce(\"{column}\", '')), \
                     '{weight}')"
                )
            })
            .collect();
        terms.join(" || ")
    }

    /// The one PostgreSQL prints as `sql`, over the field `field_of` names
    /// for each column; `None` for any other expression.
    pub fn from_sql(sql: &str, field_of: impl Fn(&str) -> Option<SmolStr>) -> Option<Self> {
        let mut language: Option<&str> = None;
        let mut weights = Vec::new();
        let mut columns = Vec::new();
        for term in sql.split("setweight(to_tsvector('").skip(1) {
            let (term_language, rest) = term.split_once("'::regconfig,")?;
            if language.is_some_and(|l| l != term_language) {
                return None;
            }
            language = Some(term_language);
            let (_, rest) = rest.split_once("COALESCE(")?;
            let quoted = rest.starts_with('"');
            let (column, rest) = match rest.strip_prefix('"') {
                Some(quoted) => quoted.split_once('"')?,
                None => rest.split_once(',')?,
            };
            if !quoted && column.contains(|c: char| !c.is_alphanumeric() && c != '_') {
                return None;
            }
            let (_, weight) = rest.split_once("), '")?;
            let weight = weight.get(..1).filter(|w| "ABCD".contains(w))?;
            let field = field_of(column)?;
            columns.push((field.clone(), column.to_string()));
            weights.push((field, SmolStr::new(weight)));
        }
        let found = Self {
            language: language?.replace("''", "'"),
            weights,
        };
        let column_of = |field: &str| {
            let column = columns.iter().find(|(f, _)| f == field);
            column.map(|(_, c)| c.clone()).unwrap_or_default()
        };
        // Nothing else is in it.
        (bare(&found.sql(column_of)) == bare(sql)).then_some(found)
    }
}

impl std::fmt::Display for SearchVector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let language = crate::parser::escape_prax_string(&self.language);
        let weights: Vec<String> = self
            .weights
            .iter()
            .map(|(field, weight)| format!("{field}: {weight}"))
            .collect();
        write!(
            f,
            "tsvector(language: \"{language}\", weights: {{ {} }})",
            weights.join(", ")
        )
    }
}

/// `sql` without what PostgreSQL adds when it prints a search vector: casts
/// to text types, brackets, the quotes of names and spaces. (Joining
/// vectors and lists of characters groups either way.)
fn bare(sql: &str) -> String {
    let mut sql = sql.to_string();
    for cast in ["character varying", "text", "citext", "\"char\"", "bpchar"] {
        sql = sql.replace(&format!("::{cast}"), "");
    }
    sql.retain(|c| !matches!(c, '(' | ')' | '"' | ' '));
    sql.replace("coalesce", "COALESCE")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(sql: &str) -> Option<SearchVector> {
        SearchVector::from_sql(sql, |c| (c != "secret").then(|| SmolStr::new(c)))
    }

    #[test]
    fn a_search_vector_is_read_as_postgres_prints_it() {
        let title = "setweight(to_tsvector('english'::regconfig, COALESCE(title, ''::text)), \
                     'A'::\"char\")";
        let body = "setweight(to_tsvector('english'::regconfig, (COALESCE(\"Body\", \
                    ''::character varying))::text), 'B'::\"char\")";
        let one = read(title).unwrap();
        assert_eq!(one.language, "english");
        assert_eq!(one.weights, [("title".into(), "A".into())]);
        let both = read(&format!("({title} || {body})")).unwrap();
        assert_eq!(both.weights[1], ("Body".into(), "B".into()));
    }

    #[test]
    fn another_expression_is_not_a_search_vector() {
        let of = |column: &str, language: &str, default: &str| {
            format!(
                "setweight(to_tsvector('{language}'::regconfig, COALESCE({column}, '{default}'\
                 ::text)), 'A'::\"char\")"
            )
        };
        assert!(read(&of("a", "english", "")).is_some());
        for sql in [
            "to_tsvector('english'::regconfig, title)".to_string(),
            of("a", "english", "none"),
            of("secret", "english", ""),
            of("lower(a)", "english", ""),
            format!("({} || {})", of("a", "english", ""), of("b", "simple", "")),
            format!("({} || other)", of("a", "english", "")),
            format!("strip({})", of("a", "english", "")),
        ] {
            assert_eq!(read(&sql), None, "{sql}");
        }
    }
}
