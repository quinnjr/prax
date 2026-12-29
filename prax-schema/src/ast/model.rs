//! Model definitions for the Prax schema AST.

use std::fmt;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use smol_str::SmolStr;

use super::{Attribute, Documentation, Field, Ident, Schema, Span};

/// Kind of a uniqueness constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    /// A primary key (`@id` / `@@id`).
    Id,
    /// A unique key (`@unique` / `@@unique`).
    Unique,
}

/// One uniqueness constraint of a model (a primary key or unique key).
///
/// Displays as the declaring attribute: `@id`, `@unique`, `@@id` or `@@unique`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UniqueKeySet {
    /// Primary key or unique key.
    pub kind: KeyKind,
    /// Whether it was declared at model level (`@@`) rather than on a field (`@`).
    pub model_level: bool,
    /// Field NAMES (not column names) that make up the key.
    pub fields: Vec<String>,
}

impl fmt::Display for UniqueKeySet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let prefix = if self.model_level { "@@" } else { "@" };
        let name = match self.kind {
            KeyKind::Id => "id",
            KeyKind::Unique => "unique",
        };
        write!(f, "{prefix}{name}")
    }
}

/// A model definition (maps to a database table).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Model {
    /// Model name.
    pub name: Ident,
    /// Model fields.
    pub fields: IndexMap<SmolStr, Field>,
    /// Model-level attributes (prefixed with `@@`).
    pub attributes: Vec<Attribute>,
    /// Documentation comment.
    pub documentation: Option<Documentation>,
    /// Source location.
    pub span: Span,
    /// Source file this model was parsed from (None for single-file path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<crate::loader::SourceId>,
}

impl Model {
    /// What generates `field`, one of this model's: its SQL, over columns.
    pub fn generated(&self, field: &Field) -> Option<super::GeneratedAttribute> {
        let mut generated = field.generated()?;
        let arg = field.get_attribute("generated")?.first_arg();
        if let Some(super::AttributeValue::SearchVector(vector)) = arg {
            generated.expression = vector.sql(|name| {
                self.fields
                    .get(name)
                    .and_then(|f| f.get_attribute("map"))
                    .and_then(|a| a.first_arg())
                    .and_then(|v| v.as_string())
                    .unwrap_or(name)
                    .to_string()
            });
        }
        Some(generated)
    }

    /// The fields with `@increment_on_change([...])`, each with the fields it
    /// watches.
    pub fn change_counters(&self) -> Vec<(&Field, Vec<&Field>)> {
        self.fields
            .values()
            .filter_map(|counter| {
                let watches = counter.get_attribute("increment_on_change")?.first_arg()?;
                let watches = watches.as_field_names()?;
                let watches = watches.into_iter().filter_map(|w| self.fields.get(w));
                Some((counter, watches.collect()))
            })
            .collect()
    }

    /// Whether the model carries any `@@timescale.*` attribute (the bare
    /// `@@timescale` included, so that it can be reported as invalid).
    pub fn declares_timescale(&self) -> bool {
        self.attributes.iter().any(Attribute::is_timescale)
    }

    /// Every uniqueness constraint declared on this model.
    ///
    /// Field-level `@id` / `@unique` yield one set per field (`fields` is that
    /// field's name); model-level `@@id` / `@@unique` yield the listed field
    /// names (positional list or named `fields:` argument). Model-level
    /// attributes whose argument is not a plain field list are skipped.
    pub fn unique_key_sets(&self) -> Vec<UniqueKeySet> {
        let mut sets = Vec::new();
        for f in self.fields.values() {
            for (name, kind) in [("id", KeyKind::Id), ("unique", KeyKind::Unique)] {
                if f.has_attribute(name) {
                    sets.push(UniqueKeySet {
                        kind,
                        model_level: false,
                        fields: vec![f.name().to_string()],
                    });
                }
            }
        }
        for a in &self.attributes {
            let kind = match a.name() {
                "id" => KeyKind::Id,
                "unique" => KeyKind::Unique,
                _ => continue,
            };
            let Some(names) = a.index_key_list().and_then(|v| v.as_field_names()) else {
                continue;
            };
            sets.push(UniqueKeySet {
                kind,
                model_level: true,
                fields: names.into_iter().map(str::to_string).collect(),
            });
        }
        sets
    }

    /// Create a new model.
    pub fn new(name: Ident, span: Span) -> Self {
        Self {
            name,
            fields: IndexMap::new(),
            attributes: vec![],
            documentation: None,
            span,
            source_id: None,
        }
    }

    /// Get the model name as a string.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Add a field to the model.
    pub fn add_field(&mut self, field: Field) {
        self.fields.insert(field.name.name.clone(), field);
    }

    /// Get a field by name.
    pub fn get_field(&self, name: &str) -> Option<&Field> {
        self.fields.get(name)
    }

    /// Get the primary key field(s).
    pub fn id_fields(&self) -> Vec<&Field> {
        self.fields.values().filter(|f| f.is_id()).collect()
    }

    /// Get all relation fields.
    pub fn relation_fields(&self) -> Vec<&Field> {
        self.fields.values().filter(|f| f.is_relation()).collect()
    }

    /// Get all scalar (non-relation) fields.
    pub fn scalar_fields(&self) -> Vec<&Field> {
        self.fields.values().filter(|f| !f.is_relation()).collect()
    }

    /// Check if this model has a specific model-level attribute.
    pub fn has_attribute(&self, name: &str) -> bool {
        self.attributes.iter().any(|a| a.is(name))
    }

    /// Get a model-level attribute by name.
    pub fn get_attribute(&self, name: &str) -> Option<&Attribute> {
        self.attributes.iter().find(|a| a.is(name))
    }

    /// Get the database table name (from `@@map` or model name).
    pub fn table_name(&self) -> &str {
        self.get_attribute("map")
            .and_then(|a| a.first_arg())
            .and_then(|v| v.as_string())
            .unwrap_or_else(|| self.name())
    }

    /// Set documentation.
    pub fn with_documentation(mut self, doc: Documentation) -> Self {
        self.documentation = Some(doc);
        self
    }
}

/// An enum definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Enum {
    /// Enum name.
    pub name: Ident,
    /// Enum variants.
    pub variants: Vec<EnumVariant>,
    /// Enum-level attributes.
    pub attributes: Vec<Attribute>,
    /// Documentation comment.
    pub documentation: Option<Documentation>,
    /// Source location.
    pub span: Span,
    /// Source file this enum was parsed from (None for single-file path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<crate::loader::SourceId>,
}

impl Enum {
    /// Create a new enum.
    pub fn new(name: Ident, span: Span) -> Self {
        Self {
            name,
            variants: vec![],
            attributes: vec![],
            documentation: None,
            span,
            source_id: None,
        }
    }

    /// Get the enum name as a string.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// The database type name for this enum: its `@@map("...")` argument when
    /// present, otherwise the enum name. Mirrors [`Model::table_name`] so a
    /// schema whose enum is `RepoRole @@map("repo_role")` emits and references
    /// the real `repo_role` Postgres type instead of `RepoRole`.
    pub fn database_name(&self) -> &str {
        self.attributes
            .iter()
            .find(|a| a.name() == "map")
            .and_then(|a| a.first_arg())
            .and_then(|v| v.as_string())
            .unwrap_or_else(|| self.name.as_str())
    }

    /// Add a variant to the enum.
    pub fn add_variant(&mut self, variant: EnumVariant) {
        self.variants.push(variant);
    }

    /// Get a variant by name.
    pub fn get_variant(&self, name: &str) -> Option<&EnumVariant> {
        self.variants.iter().find(|v| v.name.as_str() == name)
    }

    /// Get the database type name (from `@@map` or enum name).
    pub fn db_name(&self) -> &str {
        self.attributes
            .iter()
            .find(|a| a.is("map"))
            .and_then(|a| a.first_arg())
            .and_then(|v| v.as_string())
            .unwrap_or_else(|| self.name())
    }

    /// Set documentation.
    pub fn with_documentation(mut self, doc: Documentation) -> Self {
        self.documentation = Some(doc);
        self
    }
}

/// An enum variant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnumVariant {
    /// Variant name.
    pub name: Ident,
    /// Variant-level attributes.
    pub attributes: Vec<Attribute>,
    /// Documentation comment.
    pub documentation: Option<Documentation>,
    /// Source location.
    pub span: Span,
}

impl EnumVariant {
    /// Create a new enum variant.
    pub fn new(name: Ident, span: Span) -> Self {
        Self {
            name,
            attributes: vec![],
            documentation: None,
            span,
        }
    }

    /// Get the variant name as a string.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Get the database value (from `@map` or variant name).
    pub fn db_value(&self) -> &str {
        self.attributes
            .iter()
            .find(|a| a.is("map"))
            .and_then(|a| a.first_arg())
            .and_then(|v| v.as_string())
            .unwrap_or_else(|| self.name())
    }
}

/// A composite type definition (for embedded documents / JSON).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompositeType {
    /// Type name.
    pub name: Ident,
    /// Type fields.
    pub fields: IndexMap<SmolStr, Field>,
    /// Documentation comment.
    pub documentation: Option<Documentation>,
    /// Source location.
    pub span: Span,
    /// Source file this type was parsed from (None for single-file path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<crate::loader::SourceId>,
}

impl CompositeType {
    /// Create a new composite type.
    pub fn new(name: Ident, span: Span) -> Self {
        Self {
            name,
            fields: IndexMap::new(),
            documentation: None,
            span,
            source_id: None,
        }
    }

    /// Get the type name as a string.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Add a field to the type.
    pub fn add_field(&mut self, field: Field) {
        self.fields.insert(field.name.name.clone(), field);
    }

    /// Get a field by name.
    pub fn get_field(&self, name: &str) -> Option<&Field> {
        self.fields.get(name)
    }

    /// Set documentation.
    pub fn with_documentation(mut self, doc: Documentation) -> Self {
        self.documentation = Some(doc);
        self
    }
}

/// A view definition (read-only model mapping to a database view).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct View {
    /// View name.
    pub name: Ident,
    /// View fields.
    pub fields: IndexMap<SmolStr, Field>,
    /// View-level attributes.
    pub attributes: Vec<Attribute>,
    /// Documentation comment.
    pub documentation: Option<Documentation>,
    /// Source location.
    pub span: Span,
    /// Source file this view was parsed from (None for single-file path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<crate::loader::SourceId>,
}

impl View {
    /// Whether the view carries any `@@timescale.*` attribute (the bare
    /// `@@timescale` included, so that it can be reported as invalid).
    pub fn declares_timescale(&self) -> bool {
        self.attributes.iter().any(Attribute::is_timescale)
    }

    /// Resolve the SQL defining this view: the inline `@@sql` attribute if
    /// present, otherwise a top-level `@@sql` definition (`schema.raw_sql`)
    /// whose name matches the view's database name (`@@map`) or model name.
    fn written_sql<'a>(&'a self, schema: &'a Schema) -> Option<&'a str> {
        let raw = || {
            schema
                .raw_sql
                .iter()
                .find(|r| r.name.as_str() == self.view_name() || r.name.as_str() == self.name())
                .map(|r| r.sql.as_str())
        };
        self.sql_query().or_else(raw)
    }

    /// The query of this view: its SQL, or what comes after `AS` in one that
    /// is the whole statement (`CREATE VIEW name AS SELECT ...`).
    pub fn resolved_sql<'a>(&'a self, schema: &'a Schema) -> Option<&'a str> {
        let sql = self.written_sql(schema)?;
        let statement = ViewStatement::read(sql).and_then(Result::ok);
        Some(statement.map_or(sql, |s| s.query))
    }

    /// Why its SQL, a whole statement, does not create this view.
    pub(crate) fn statement_problem(&self, schema: &Schema) -> Option<String> {
        let sql = self.written_sql(schema)?;
        if after_comments(sql).is_empty() {
            return Some("its @@sql has no query".to_string());
        }
        let Ok(statement) = ViewStatement::read(sql)? else {
            return Some(
                "its @@sql is a statement that says more than CREATE VIEW name AS: write only its \
                 query"
                    .to_string(),
            );
        };
        let name = self.view_name();
        let unqualified = name.rsplit('.').next().unwrap_or(name);
        let is_it = |name: &str| statement.name.eq_ignore_ascii_case(name);
        if !is_it(name) && !is_it(unqualified) {
            return Some(format!(
                "its @@sql creates view \"{}\", but its name is \"{name}\"",
                statement.name
            ));
        }
        (statement.is_materialized != self.is_materialized()).then(|| {
            let (does, needs) = match statement.is_materialized {
                true => ("creates a materialized view", "is not"),
                false => ("does not create a materialized view", "is"),
            };
            format!("its @@sql {does}, but it {needs} @@materialized")
        })
    }

    /// Create a new view.
    pub fn new(name: Ident, span: Span) -> Self {
        Self {
            name,
            fields: IndexMap::new(),
            attributes: vec![],
            documentation: None,
            span,
            source_id: None,
        }
    }

    /// Get the view name as a string.
    pub fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Add a field to the view.
    pub fn add_field(&mut self, field: Field) {
        self.fields.insert(field.name.name.clone(), field);
    }

    /// Get the database view name (from `@@map` or view name).
    pub fn view_name(&self) -> &str {
        self.attributes
            .iter()
            .find(|a| a.is("map"))
            .and_then(|a| a.first_arg())
            .and_then(|v| v.as_string())
            .unwrap_or_else(|| self.name())
    }

    /// Get the SQL query that defines the view (from `@@sql` attribute).
    pub fn sql_query(&self) -> Option<&str> {
        self.attributes
            .iter()
            .find(|a| a.is("sql"))
            .and_then(|a| a.first_arg())
            .and_then(|v| v.as_string())
    }

    /// Check if the view is materialized (has `@@materialized` attribute).
    pub fn is_materialized(&self) -> bool {
        self.attributes.iter().any(|a| a.is("materialized"))
    }

    /// Get the refresh interval for materialized views (from `@@refreshInterval`).
    pub fn refresh_interval(&self) -> Option<&str> {
        self.attributes
            .iter()
            .find(|a| a.is("refreshInterval"))
            .and_then(|a| a.first_arg())
            .and_then(|v| v.as_string())
    }

    /// Set documentation.
    pub fn with_documentation(mut self, doc: Documentation) -> Self {
        self.documentation = Some(doc);
        self
    }
}

/// `sql` without the comments and spaces it begins with.
fn after_comments(sql: &str) -> &str {
    let mut sql = sql.trim_start();
    loop {
        let end = match sql {
            s if s.starts_with("--") => s.find('\n'),
            s if s.starts_with("/*") => s.find("*/").map(|end| end + 2),
            _ => return sql,
        };
        sql = sql[end.unwrap_or(sql.len())..].trim_start();
    }
}

/// A statement that creates a view, `CREATE VIEW name AS query`.
struct ViewStatement<'a> {
    is_materialized: bool,
    /// Without its schema and quotes.
    name: String,
    query: &'a str,
}

impl<'a> ViewStatement<'a> {
    /// Read `sql`; `None` when it is no `CREATE`, but a query, and an error
    /// when it is another one.
    fn read(sql: &'a str) -> Option<Result<Self, ()>> {
        /// `sql` after `words`, each a whole word.
        fn after<'a>(sql: &'a str, words: &[&str]) -> Option<&'a str> {
            words.iter().try_fold(sql, |sql, word| {
                let sql = after_comments(sql);
                let is_word = sql.get(..word.len())?.eq_ignore_ascii_case(word);
                let rest = sql.get(word.len()..)?;
                let ends = |c: char| c.is_whitespace() || c == '(';
                (is_word && rest.starts_with(ends)).then_some(rest)
            })
        }
        let create = after(sql, &["CREATE"])?;
        let read = || {
            let mut rest = create;
            for replace in [["OR", "REPLACE"], ["OR", "ALTER"]] {
                rest = after(rest, &replace).unwrap_or(rest);
            }
            let materialized = after(rest, &["MATERIALIZED"]);
            rest = after(materialized.unwrap_or(rest), &["VIEW"])?;
            rest = after(rest, &["IF", "NOT", "EXISTS"]).unwrap_or(rest);
            rest = after_comments(rest);
            let mut closing = None;
            let mut name = String::new();
            let end = rest.char_indices().find(|&(at, c)| {
                match closing {
                    Some(quote) if c == quote => closing = None,
                    Some(_) => name.push(c),
                    None if matches!(c, '"' | '`') => closing = Some(c),
                    None if c == '[' => closing = Some(']'),
                    None if c == '.' => name.clear(),
                    // `app . view` is one name.
                    None if c.is_whitespace() => {
                        let is_dot = |s: &str| s.trim_end().ends_with('.');
                        return !is_dot(&rest[..at]) && !rest[at..].trim_start().starts_with('.');
                    }
                    None if c == '(' => return true,
                    None => name.push(c),
                }
                false
            });
            let (end, _) = end?;
            Some(Self {
                is_materialized: materialized.is_some(),
                name,
                query: after(&rest[end..], &["AS"])?.trim_start(),
            })
        };
        Some(read().ok_or(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{
        Attribute, AttributeArg, AttributeValue, FieldType, ScalarType, TypeModifier,
    };

    fn make_span() -> Span {
        Span::new(0, 10)
    }

    fn make_ident(name: &str) -> Ident {
        Ident::new(name, make_span())
    }

    fn make_field(name: &str, field_type: FieldType, modifier: TypeModifier) -> Field {
        Field::new(make_ident(name), field_type, modifier, vec![], make_span())
    }

    fn make_id_field() -> Field {
        let mut field = make_field(
            "id",
            FieldType::Scalar(ScalarType::Int),
            TypeModifier::Required,
        );
        field
            .attributes
            .push(Attribute::simple(make_ident("id"), make_span()));
        field
            .attributes
            .push(Attribute::simple(make_ident("auto"), make_span()));
        field
    }

    fn make_attribute(name: &str) -> Attribute {
        Attribute::simple(make_ident(name), make_span())
    }

    fn make_attribute_with_string(name: &str, value: &str) -> Attribute {
        Attribute::new(
            make_ident(name),
            vec![AttributeArg::positional(
                AttributeValue::String(value.into()),
                make_span(),
            )],
            make_span(),
        )
    }

    // ==================== Model Tests ====================

    /// A view's SQL is its query, with or without the statement around it.
    #[test]
    fn a_view_definition_is_its_query() {
        for (sql, query) in [
            ("SELECT 1", "SELECT 1"),
            ("CREATE VIEW v AS SELECT 1", "SELECT 1"),
            (
                "CREATE VIEW app . v /* it */\n-- so\nAS SELECT 1",
                "SELECT 1",
            ),
            (
                "\n create or replace view \"My As\"\n AS\n SELECT 1",
                "SELECT 1",
            ),
            (
                "CREATE MATERIALIZED VIEW IF NOT EXISTS a.v AS SELECT 1",
                "SELECT 1",
            ),
            ("-- mine\n/* it */ CREATE VIEW v AS SELECT 1", "SELECT 1"),
            ("CREATE VIEW v AS(SELECT 1)", "(SELECT 1)"),
            ("-- mine\nSELECT 1", "-- mine\nSELECT 1"),
            (
                "WITH a AS (SELECT 1) SELECT * FROM a",
                "WITH a AS (SELECT 1) SELECT * FROM a",
            ),
        ] {
            let statement = super::ViewStatement::read(sql).and_then(Result::ok);
            assert_eq!(statement.map_or(sql, |s| s.query), query, "{sql}");
        }
    }

    #[test]
    fn test_model_new() {
        let model = Model::new(make_ident("User"), make_span());

        assert_eq!(model.name(), "User");
        assert!(model.fields.is_empty());
        assert!(model.attributes.is_empty());
        assert!(model.documentation.is_none());
    }

    #[test]
    fn test_model_name() {
        let model = Model::new(make_ident("BlogPost"), make_span());
        assert_eq!(model.name(), "BlogPost");
    }

    #[test]
    fn test_model_add_field() {
        let mut model = Model::new(make_ident("User"), make_span());
        let field = make_field(
            "email",
            FieldType::Scalar(ScalarType::String),
            TypeModifier::Required,
        );

        model.add_field(field);

        assert_eq!(model.fields.len(), 1);
        assert!(model.fields.contains_key("email"));
    }

    #[test]
    fn test_model_add_multiple_fields() {
        let mut model = Model::new(make_ident("User"), make_span());
        model.add_field(make_id_field());
        model.add_field(make_field(
            "email",
            FieldType::Scalar(ScalarType::String),
            TypeModifier::Required,
        ));
        model.add_field(make_field(
            "name",
            FieldType::Scalar(ScalarType::String),
            TypeModifier::Optional,
        ));

        assert_eq!(model.fields.len(), 3);
    }

    #[test]
    fn test_model_get_field() {
        let mut model = Model::new(make_ident("User"), make_span());
        model.add_field(make_field(
            "email",
            FieldType::Scalar(ScalarType::String),
            TypeModifier::Required,
        ));

        let field = model.get_field("email");
        assert!(field.is_some());
        assert_eq!(field.unwrap().name(), "email");

        assert!(model.get_field("nonexistent").is_none());
    }

    #[test]
    fn test_model_id_fields() {
        let mut model = Model::new(make_ident("User"), make_span());
        model.add_field(make_id_field());
        model.add_field(make_field(
            "email",
            FieldType::Scalar(ScalarType::String),
            TypeModifier::Required,
        ));

        let id_fields = model.id_fields();
        assert_eq!(id_fields.len(), 1);
        assert_eq!(id_fields[0].name(), "id");
    }

    #[test]
    fn test_model_id_fields_none() {
        let mut model = Model::new(make_ident("User"), make_span());
        model.add_field(make_field(
            "email",
            FieldType::Scalar(ScalarType::String),
            TypeModifier::Required,
        ));

        let id_fields = model.id_fields();
        assert!(id_fields.is_empty());
    }

    #[test]
    fn test_model_relation_fields() {
        let mut model = Model::new(make_ident("Post"), make_span());
        model.add_field(make_id_field());
        model.add_field(make_field(
            "title",
            FieldType::Scalar(ScalarType::String),
            TypeModifier::Required,
        ));
        model.add_field(make_field(
            "author",
            FieldType::Model("User".into()),
            TypeModifier::Required,
        ));

        let rel_fields = model.relation_fields();
        assert_eq!(rel_fields.len(), 1);
        assert_eq!(rel_fields[0].name(), "author");
    }

    #[test]
    fn test_model_scalar_fields() {
        let mut model = Model::new(make_ident("Post"), make_span());
        model.add_field(make_id_field());
        model.add_field(make_field(
            "title",
            FieldType::Scalar(ScalarType::String),
            TypeModifier::Required,
        ));
        model.add_field(make_field(
            "author",
            FieldType::Model("User".into()),
            TypeModifier::Required,
        ));

        let scalar_fields = model.scalar_fields();
        assert_eq!(scalar_fields.len(), 2);
    }

    #[test]
    fn test_model_has_attribute() {
        let mut model = Model::new(make_ident("User"), make_span());
        model.attributes.push(make_attribute("map"));

        assert!(model.has_attribute("map"));
        assert!(!model.has_attribute("index"));
    }

    #[test]
    fn test_model_get_attribute() {
        let mut model = Model::new(make_ident("User"), make_span());
        model
            .attributes
            .push(make_attribute_with_string("map", "users"));

        let attr = model.get_attribute("map");
        assert!(attr.is_some());
        assert!(attr.unwrap().is("map"));

        assert!(model.get_attribute("index").is_none());
    }

    #[test]
    fn test_model_table_name_default() {
        let model = Model::new(make_ident("User"), make_span());
        assert_eq!(model.table_name(), "User");
    }

    #[test]
    fn test_model_table_name_mapped() {
        let mut model = Model::new(make_ident("User"), make_span());
        model
            .attributes
            .push(make_attribute_with_string("map", "app_users"));

        assert_eq!(model.table_name(), "app_users");
    }

    #[test]
    fn test_model_with_documentation() {
        let model = Model::new(make_ident("User"), make_span())
            .with_documentation(Documentation::new("Represents a user", make_span()));

        assert!(model.documentation.is_some());
        assert_eq!(model.documentation.unwrap().text, "Represents a user");
    }

    // ==================== Enum Tests ====================

    #[test]
    fn test_enum_new() {
        let e = Enum::new(make_ident("Role"), make_span());

        assert_eq!(e.name(), "Role");
        assert!(e.variants.is_empty());
        assert!(e.attributes.is_empty());
        assert!(e.documentation.is_none());
    }

    #[test]
    fn test_enum_add_variant() {
        let mut e = Enum::new(make_ident("Role"), make_span());
        e.add_variant(EnumVariant::new(make_ident("Admin"), make_span()));
        e.add_variant(EnumVariant::new(make_ident("User"), make_span()));

        assert_eq!(e.variants.len(), 2);
    }

    #[test]
    fn test_enum_get_variant() {
        let mut e = Enum::new(make_ident("Role"), make_span());
        e.add_variant(EnumVariant::new(make_ident("Admin"), make_span()));
        e.add_variant(EnumVariant::new(make_ident("User"), make_span()));

        let variant = e.get_variant("Admin");
        assert!(variant.is_some());
        assert_eq!(variant.unwrap().name(), "Admin");

        assert!(e.get_variant("Moderator").is_none());
    }

    #[test]
    fn test_enum_db_name_default() {
        let e = Enum::new(make_ident("Role"), make_span());
        assert_eq!(e.db_name(), "Role");
    }

    #[test]
    fn test_enum_db_name_mapped() {
        let mut e = Enum::new(make_ident("Role"), make_span());
        e.attributes
            .push(make_attribute_with_string("map", "user_role"));

        assert_eq!(e.db_name(), "user_role");
    }

    #[test]
    fn test_enum_with_documentation() {
        let e = Enum::new(make_ident("Role"), make_span())
            .with_documentation(Documentation::new("User roles", make_span()));

        assert!(e.documentation.is_some());
    }

    // ==================== EnumVariant Tests ====================

    #[test]
    fn test_enum_variant_new() {
        let variant = EnumVariant::new(make_ident("Admin"), make_span());

        assert_eq!(variant.name(), "Admin");
        assert!(variant.attributes.is_empty());
        assert!(variant.documentation.is_none());
    }

    #[test]
    fn test_enum_variant_db_value_default() {
        let variant = EnumVariant::new(make_ident("Admin"), make_span());
        assert_eq!(variant.db_value(), "Admin");
    }

    #[test]
    fn test_enum_variant_db_value_mapped() {
        let mut variant = EnumVariant::new(make_ident("Admin"), make_span());
        variant
            .attributes
            .push(make_attribute_with_string("map", "ADMIN_USER"));

        assert_eq!(variant.db_value(), "ADMIN_USER");
    }

    // ==================== CompositeType Tests ====================

    #[test]
    fn test_composite_type_new() {
        let ct = CompositeType::new(make_ident("Address"), make_span());

        assert_eq!(ct.name(), "Address");
        assert!(ct.fields.is_empty());
        assert!(ct.documentation.is_none());
    }

    #[test]
    fn test_composite_type_add_field() {
        let mut ct = CompositeType::new(make_ident("Address"), make_span());
        ct.add_field(make_field(
            "street",
            FieldType::Scalar(ScalarType::String),
            TypeModifier::Required,
        ));
        ct.add_field(make_field(
            "city",
            FieldType::Scalar(ScalarType::String),
            TypeModifier::Required,
        ));

        assert_eq!(ct.fields.len(), 2);
    }

    #[test]
    fn test_composite_type_get_field() {
        let mut ct = CompositeType::new(make_ident("Address"), make_span());
        ct.add_field(make_field(
            "city",
            FieldType::Scalar(ScalarType::String),
            TypeModifier::Required,
        ));

        let field = ct.get_field("city");
        assert!(field.is_some());
        assert_eq!(field.unwrap().name(), "city");

        assert!(ct.get_field("country").is_none());
    }

    #[test]
    fn test_composite_type_with_documentation() {
        let ct = CompositeType::new(make_ident("Address"), make_span())
            .with_documentation(Documentation::new("Mailing address", make_span()));

        assert!(ct.documentation.is_some());
    }

    // ==================== View Tests ====================

    #[test]
    fn test_view_new() {
        let view = View::new(make_ident("UserStats"), make_span());

        assert_eq!(view.name(), "UserStats");
        assert!(view.fields.is_empty());
        assert!(view.attributes.is_empty());
        assert!(view.documentation.is_none());
    }

    #[test]
    fn test_view_add_field() {
        let mut view = View::new(make_ident("UserStats"), make_span());
        view.add_field(make_field(
            "user_id",
            FieldType::Scalar(ScalarType::Int),
            TypeModifier::Required,
        ));
        view.add_field(make_field(
            "post_count",
            FieldType::Scalar(ScalarType::Int),
            TypeModifier::Required,
        ));

        assert_eq!(view.fields.len(), 2);
    }

    #[test]
    fn test_view_view_name_default() {
        let view = View::new(make_ident("UserStats"), make_span());
        assert_eq!(view.view_name(), "UserStats");
    }

    #[test]
    fn test_view_view_name_mapped() {
        let mut view = View::new(make_ident("UserStats"), make_span());
        view.attributes
            .push(make_attribute_with_string("map", "v_user_statistics"));

        assert_eq!(view.view_name(), "v_user_statistics");
    }

    #[test]
    fn test_view_with_documentation() {
        let view = View::new(make_ident("UserStats"), make_span()).with_documentation(
            Documentation::new("Aggregated user statistics", make_span()),
        );

        assert!(view.documentation.is_some());
    }

    // ==================== Equality Tests ====================

    #[test]
    fn test_model_equality() {
        let model1 = Model::new(make_ident("User"), make_span());
        let model2 = Model::new(make_ident("User"), make_span());

        assert_eq!(model1, model2);
    }

    #[test]
    fn test_model_inequality() {
        let model1 = Model::new(make_ident("User"), make_span());
        let model2 = Model::new(make_ident("Post"), make_span());

        assert_ne!(model1, model2);
    }

    #[test]
    fn test_enum_equality() {
        let enum1 = Enum::new(make_ident("Role"), make_span());
        let enum2 = Enum::new(make_ident("Role"), make_span());

        assert_eq!(enum1, enum2);
    }

    #[test]
    fn test_enum_variant_equality() {
        let v1 = EnumVariant::new(make_ident("Admin"), make_span());
        let v2 = EnumVariant::new(make_ident("Admin"), make_span());
        let v3 = EnumVariant::new(make_ident("User"), make_span());

        assert_eq!(v1, v2);
        assert_ne!(v1, v3);
    }

    #[test]
    fn test_composite_type_equality() {
        let ct1 = CompositeType::new(make_ident("Address"), make_span());
        let ct2 = CompositeType::new(make_ident("Address"), make_span());

        assert_eq!(ct1, ct2);
    }

    #[test]
    fn test_view_equality() {
        let v1 = View::new(make_ident("Stats"), make_span());
        let v2 = View::new(make_ident("Stats"), make_span());

        assert_eq!(v1, v2);
    }

    #[test]
    fn test_unique_key_sets() {
        let mut model = Model::new(make_ident("T"), make_span());
        let mut id = make_id_field();
        id.attributes
            .push(Attribute::simple(make_ident("unique"), make_span()));
        model.add_field(id);
        model.attributes.push(Attribute::new(
            make_ident("unique"),
            vec![AttributeArg::positional(
                AttributeValue::FieldRefList(vec!["id".into(), "ts".into()]),
                make_span(),
            )],
            make_span(),
        ));
        model.attributes.push(Attribute::new(
            make_ident("id"),
            vec![AttributeArg::named(
                make_ident("fields"),
                AttributeValue::Array(vec![AttributeValue::Ident("ts".into())]),
                make_span(),
            )],
            make_span(),
        ));
        let sets = model.unique_key_sets();
        let got: Vec<(String, Vec<&str>)> = sets
            .iter()
            .map(|s| (s.to_string(), s.fields.iter().map(String::as_str).collect()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("@id".to_string(), vec!["id"]),
                ("@unique".to_string(), vec!["id"]),
                ("@@unique".to_string(), vec!["id", "ts"]),
                ("@@id".to_string(), vec!["ts"]),
            ]
        );
    }

    #[test]
    fn test_declares_timescale() {
        let mut model = Model::new(make_ident("T"), make_span());
        assert!(!model.declares_timescale());
        model
            .attributes
            .push(Attribute::simple(make_ident("map"), make_span()));
        assert!(!model.declares_timescale());
        model
            .attributes
            .push(Attribute::simple(make_ident("timescale"), make_span()));
        assert!(model.declares_timescale());

        let mut view = View::new(make_ident("V"), make_span());
        assert!(!view.declares_timescale());
        view.attributes.push(Attribute::simple(
            make_ident("timescale.continuous"),
            make_span(),
        ));
        assert!(view.declares_timescale());
    }
}
