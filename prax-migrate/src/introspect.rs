//! Database introspection for reverse-engineering schemas.
//!
//! This module provides functionality to introspect an existing database
//! and generate a Prax schema from its structure.

use std::collections::HashMap;

use prax_schema::Schema;
use prax_schema::ast::{
    Attribute, AttributeArg, AttributeValue, Enum, EnumVariant, Field, FieldType, Ident,
    IndexField, IndexKey, IndexOrder, Model, ScalarType, Span, TypeModifier, View,
};

use crate::checks::{CheckInfo, check_attribute, unmanaged_check_attribute};
use crate::error::MigrateResult;

/// Result of introspecting a database.
#[derive(Debug, Clone)]
pub struct IntrospectionResult {
    /// The generated schema.
    pub schema: Schema,
    /// Tables that were skipped.
    pub skipped_tables: Vec<SkippedTable>,
    /// Warnings generated during introspection.
    pub warnings: Vec<String>,
}

/// A table that was skipped during introspection.
#[derive(Debug, Clone)]
pub struct SkippedTable {
    /// Table name.
    pub name: String,
    /// Reason it was skipped.
    pub reason: String,
}

/// Configuration for introspection.
#[derive(Debug, Clone)]
pub struct IntrospectionConfig {
    /// Schema to introspect (default: "public").
    pub database_schema: String,
    /// Tables to include (empty = all).
    pub include_tables: Vec<String>,
    /// Tables to exclude. The default excludes migration tracking tables:
    /// `_prax_migrations`, `_prax_migrations_legacy` (where adoption moves
    /// a legacy tracking table, [`crate::adopt::DEFAULT_RENAME_TO`]),
    /// `_prax_migrations_v1_backup` (where the V1 upgrade moves a V1 table,
    /// [`crate::v1_backup_table`]), `_prisma_migrations` and
    /// `schema_migrations`.
    pub exclude_tables: Vec<String>,
    /// Whether to include views.
    pub include_views: bool,
    /// Whether to include enums.
    pub include_enums: bool,
}

impl Default for IntrospectionConfig {
    fn default() -> Self {
        Self {
            database_schema: "public".to_string(),
            include_tables: Vec::new(),
            exclude_tables: vec![
                "_prax_migrations".to_string(),
                crate::adopt::DEFAULT_RENAME_TO.to_string(),
                crate::bootstrap::backup_table("_prax_migrations"),
                "_prisma_migrations".to_string(),
                "schema_migrations".to_string(),
            ],
            include_views: true,
            include_enums: true,
        }
    }
}

impl IntrospectionConfig {
    /// Create a new introspection config.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the database schema to introspect.
    pub fn database_schema(mut self, schema: impl Into<String>) -> Self {
        self.database_schema = schema.into();
        self
    }

    /// Include only these tables.
    pub fn include_tables(mut self, tables: Vec<String>) -> Self {
        self.include_tables = tables;
        self
    }

    /// Exclude these tables.
    pub fn exclude_tables(mut self, tables: Vec<String>) -> Self {
        self.exclude_tables = tables;
        self
    }

    /// Exclude one more table, keeping the existing exclusions (e.g. a
    /// custom adoption `rename_to`).
    pub fn exclude_table(mut self, table: impl Into<String>) -> Self {
        let table = table.into();
        if !self.exclude_tables.contains(&table) {
            self.exclude_tables.push(table);
        }
        self
    }

    /// Whether to include views.
    pub fn include_views(mut self, include: bool) -> Self {
        self.include_views = include;
        self
    }

    /// Whether to include enums.
    pub fn include_enums(mut self, include: bool) -> Self {
        self.include_enums = include;
        self
    }

    /// Check if a table should be included.
    pub fn should_include_table(&self, name: &str) -> bool {
        if self.exclude_tables.contains(&name.to_string()) {
            return false;
        }
        if self.include_tables.is_empty() {
            return true;
        }
        self.include_tables.contains(&name.to_string())
    }
}

/// Raw table information from the database.
#[derive(Debug, Clone)]
pub struct TableInfo {
    /// Table name.
    pub name: String,
    /// Table schema (e.g., "public").
    pub schema: String,
    /// Table type ("BASE TABLE" or "VIEW").
    pub table_type: String,
    /// Table comment.
    pub comment: Option<String>,
}

/// Raw column information from the database.
#[derive(Debug, Clone)]
pub struct ColumnInfo {
    /// Column name.
    pub name: String,
    /// Data type (e.g., "integer", "character varying").
    pub data_type: String,
    /// Full UDT name (e.g., "int4", "varchar").
    pub udt_name: String,
    /// Character maximum length (for varchar, etc.).
    pub character_maximum_length: Option<i32>,
    /// Numeric precision.
    pub numeric_precision: Option<i32>,
    /// Numeric scale (`numeric(p, s)`).
    pub numeric_scale: Option<i32>,
    /// Fractional-seconds precision of a time or timestamp column.
    pub datetime_precision: Option<i32>,
    /// Whether the column is nullable.
    pub is_nullable: bool,
    /// Default value expression.
    pub column_default: Option<String>,
    /// What generates the column, as the database prints it, if anything.
    pub generated: Option<prax_schema::ast::GeneratedAttribute>,
    /// Ordinal position.
    pub ordinal_position: i32,
    /// Column comment.
    pub comment: Option<String>,
}

/// Raw constraint information from the database.
#[derive(Debug, Clone)]
pub struct ConstraintInfo {
    /// Constraint name.
    pub name: String,
    /// Constraint type (PRIMARY KEY, UNIQUE, FOREIGN KEY, CHECK).
    pub constraint_type: String,
    /// Table name.
    pub table_name: String,
    /// Columns in the constraint.
    pub columns: Vec<String>,
    /// Referenced table (for foreign keys).
    pub referenced_table: Option<String>,
    /// Referenced columns (for foreign keys).
    pub referenced_columns: Option<Vec<String>>,
    /// On delete action (for foreign keys).
    pub on_delete: Option<String>,
    /// On update action (for foreign keys).
    pub on_update: Option<String>,
    /// When a foreign key is checked (PostgreSQL's `DEFERRABLE`); written
    /// on the relation as `deferrable:`, as a schema declares it, so the
    /// differ compares it with the schema's.
    pub deferrability: crate::diff::Deferrability,
}

/// Raw enum information from the database.
#[derive(Debug, Clone)]
pub struct EnumInfo {
    /// Enum name.
    pub name: String,
    /// Enum values.
    pub values: Vec<String>,
    /// Schema the enum belongs to.
    pub schema: String,
}

/// Raw index information from the database.
#[derive(Debug, Clone, Default)]
pub struct IndexInfo {
    /// Index name.
    pub name: String,
    /// Table name.
    pub table_name: String,
    /// Columns in the index.
    pub columns: Vec<String>,
    /// The keys that are expressions, as PostgreSQL prints them, one per
    /// column (`None` for one that is a column); empty when all are.
    pub expressions: Vec<Option<String>>,
    /// How each column sorts, one per column; empty when every one is
    /// ascending with NULLs last.
    pub orders: Vec<IndexOrder>,
    /// Whether the index is unique.
    pub is_unique: bool,
    /// Whether this is a primary key index.
    pub is_primary: bool,
    /// Index method (btree, hash, etc.).
    pub index_method: String,
    /// The columns' operator classes when one is not its type's default:
    /// one, when every column has the same, else one per column (default
    /// ones included). Empty when all are defaults.
    pub opclasses: Vec<String>,
    /// The columns' operator classes when every one is its type's default:
    /// one, when every column has the same, else one per column.
    pub default_opclasses: Vec<String>,
    /// Partial index predicate, as PostgreSQL prints it
    /// (`pg_get_expr(indpred, indrelid)`).
    pub predicate: Option<String>,
    /// Whether NULLs compare equal (`NULLS NOT DISTINCT`).
    pub nulls_not_distinct: bool,
    /// Storage parameters (`WITH (...)`), as `name=value`.
    pub options: Vec<String>,
    /// Whether the index is a UNIQUE constraint's (PostgreSQL,
    /// SQL Server), which `DROP INDEX` cannot drop.
    pub is_constraint: bool,
    /// Why a schema cannot declare the index as it is (a key that is an
    /// expression, `INCLUDE` columns), when it cannot:
    /// `columns` then does not describe it, so it is not compared at all.
    /// The schema built from it marks it `unmanaged`, and the differ never
    /// drops, changes or recreates it.
    pub unsupported: Option<String>,
}

/// Trait for database introspection.
#[async_trait::async_trait]
pub trait Introspector: Send + Sync {
    /// Get all tables in the database.
    async fn get_tables(&self, config: &IntrospectionConfig) -> MigrateResult<Vec<TableInfo>>;

    /// Get columns for a table.
    async fn get_columns(&self, table: &str, schema: &str) -> MigrateResult<Vec<ColumnInfo>>;

    /// Get constraints for a table.
    async fn get_constraints(
        &self,
        table: &str,
        schema: &str,
    ) -> MigrateResult<Vec<ConstraintInfo>>;

    /// Get indexes for a table.
    async fn get_indexes(&self, table: &str, schema: &str) -> MigrateResult<Vec<IndexInfo>>;

    /// Get all enums in the database.
    async fn get_enums(&self, schema: &str) -> MigrateResult<Vec<EnumInfo>>;
}

/// Build a Prax schema from introspection data.
pub struct SchemaBuilder {
    config: IntrospectionConfig,
    tables: Vec<TableInfo>,
    columns: HashMap<String, Vec<ColumnInfo>>,
    constraints: HashMap<String, Vec<ConstraintInfo>>,
    indexes: HashMap<String, Vec<IndexInfo>>,
    checks: HashMap<String, Vec<CheckInfo>>,
    enums: Vec<EnumInfo>,
    postgres_native_types: bool,
}

impl SchemaBuilder {
    /// Create a new schema builder.
    pub fn new(config: IntrospectionConfig) -> Self {
        Self {
            config,
            tables: Vec::new(),
            columns: HashMap::new(),
            constraints: HashMap::new(),
            indexes: HashMap::new(),
            checks: HashMap::new(),
            enums: Vec::new(),
            postgres_native_types: false,
        }
    }

    /// Express PostgreSQL column types the field's scalar type does not
    /// already imply as `@db.*` native types, from the column's udt name and
    /// its length, precision and scale: `varchar(n)` is `@db.VarChar(n)`,
    /// `bpchar(n)` `@db.Char(n)`, `numeric(p, s)` `@db.Decimal(p, s)`,
    /// `float4` `@db.Real`, `int2` `@db.SmallInt`, `timestamp`
    /// `@db.Timestamp`, and a time or timestamp precision other than the
    /// default 6 is carried as `(p)`. A target schema declaring those types
    /// then diffs empty against the database it created.
    ///
    /// Only for columns read from PostgreSQL with their real udt names.
    pub fn with_postgres_native_types(mut self) -> Self {
        self.postgres_native_types = true;
        self
    }

    /// Add table information.
    pub fn with_tables(mut self, tables: Vec<TableInfo>) -> Self {
        self.tables = tables;
        self
    }

    /// Add column information for a table.
    pub fn with_columns(mut self, table: &str, columns: Vec<ColumnInfo>) -> Self {
        self.columns.insert(table.to_string(), columns);
        self
    }

    /// Add constraint information for a table.
    pub fn with_constraints(mut self, table: &str, constraints: Vec<ConstraintInfo>) -> Self {
        self.constraints.insert(table.to_string(), constraints);
        self
    }

    /// Add index information for a table.
    pub fn with_indexes(mut self, table: &str, indexes: Vec<IndexInfo>) -> Self {
        self.indexes.insert(table.to_string(), indexes);
        self
    }

    /// Set the CHECK constraints of a table, as PostgreSQL prints them.
    pub fn with_checks(mut self, table: &str, checks: Vec<CheckInfo>) -> Self {
        self.checks.insert(table.to_string(), checks);
        self
    }

    /// Add enum information.
    pub fn with_enums(mut self, enums: Vec<EnumInfo>) -> Self {
        self.enums = enums;
        self
    }

    /// Build the schema from the collected information.
    pub fn build(self) -> MigrateResult<IntrospectionResult> {
        let mut schema = Schema::new();
        let mut skipped_tables = Vec::new();
        let mut warnings = Vec::new();
        // Indexes a schema cannot declare, by (table, index): reported
        // sorted, whatever order they were read in.
        let mut unmanaged = Vec::new();

        // Add enums first (they may be referenced by columns)
        if self.config.include_enums {
            for enum_info in &self.enums {
                let prax_enum = self.build_enum(enum_info);
                schema.add_enum(prax_enum);
            }
        }

        // Each table's model name: tables whose names make one (`order_line`
        // and `"OrderLine"`) each get one of their own.
        let (model_names, name_warnings) = self.model_names();
        warnings.extend(name_warnings);

        // Build models from tables
        for table in &self.tables {
            if !self.config.should_include_table(&table.name) {
                skipped_tables.push(SkippedTable {
                    name: table.name.clone(),
                    reason: "Excluded by configuration".to_string(),
                });
                continue;
            }

            // Skip views if not configured
            if table.table_type == "VIEW" && !self.config.include_views {
                continue;
            }

            // Views get the distinct View AST rather than being flattened
            // into ordinary models (see build_view).
            if table.table_type == "VIEW" {
                match self.build_view(table) {
                    Ok(view) => {
                        schema.add_view(view);
                    }
                    Err(e) => {
                        warnings.push(format!("Failed to build view for '{}': {}", table.name, e));
                        skipped_tables.push(SkippedTable {
                            name: table.name.clone(),
                            reason: e.to_string(),
                        });
                    }
                }
                continue;
            }

            match self.build_model(table, &model_names, &mut unmanaged) {
                Ok(model) => {
                    schema.add_model(model);
                }
                Err(e) => {
                    warnings.push(format!("Failed to build model for '{}': {}", table.name, e));
                    skipped_tables.push(SkippedTable {
                        name: table.name.clone(),
                        reason: e.to_string(),
                    });
                }
            }
        }

        self.add_expression_indexes(&mut schema, &mut unmanaged);
        self.add_checks(&mut schema, &mut unmanaged);
        unmanaged.sort();
        warnings.extend(unmanaged.into_iter().map(|(_, warning)| warning));

        Ok(IntrospectionResult {
            schema,
            skipped_tables,
            warnings,
        })
    }

    /// Declare each table's indexes with a key that is an expression on its
    /// model, once every enum they may name is known. One no schema can
    /// declare is kept as unmanaged, and reported.
    fn add_expression_indexes(
        &self,
        schema: &mut Schema,
        unmanaged: &mut Vec<((String, String), String)>,
    ) {
        let span = Span::new(0, 0);
        let mut declared = Vec::new();
        for (key, model) in &schema.models {
            let table = model.table_name();
            let indexes = self.indexes.get(table).into_iter().flatten();
            for index in indexes.filter(|i| i.expressions.iter().any(Option::is_some)) {
                let method = index.index_method.to_ascii_lowercase();
                // Reported with the others.
                let is_reported = model.attributes.iter().any(|a| {
                    a.get_arg("unmanaged").is_some()
                        && a.get_arg("map").and_then(|v| v.as_string()) == Some(&index.name)
                });
                if is_reported
                    || index.unsupported.is_some()
                    || prax_schema::ast::IndexType::from_str(&method).is_none()
                {
                    continue;
                }
                let attribute = match index_keys_value(index, model, schema) {
                    Some(keys) => {
                        let name = if index.is_unique { "unique" } else { "index" };
                        let map = AttributeValue::String(index.name.clone());
                        let mut args = vec![
                            AttributeArg::positional(keys, span),
                            AttributeArg::named(Ident::new("map", span), map, span),
                        ];
                        args.extend(index_option_args(index, &method, span));
                        Attribute::new(Ident::new(name, span), args, span)
                    }
                    None => {
                        unmanaged.push((
                            (table.to_string(), index.name.clone()),
                            format!(
                                "index \"{}\" on \"{table}\" has {EXPRESSION_KEY}, which a prax \
                                 schema cannot declare: migrations leave it as it is",
                                index.name
                            ),
                        ));
                        unmanaged_index_attribute(&index.name)
                    }
                };
                declared.push((key.clone(), attribute));
            }
        }
        for (key, attribute) in declared {
            if let Some(model) = schema.models.get_mut(&key) {
                model.attributes.push(attribute);
            }
        }
    }

    /// Declare each table's CHECK constraints on its model, once every enum
    /// their conditions may name is known. One no schema can declare is
    /// kept as unmanaged, and reported.
    fn add_checks(&self, schema: &mut Schema, unmanaged: &mut Vec<((String, String), String)>) {
        let mut declared = Vec::new();
        for (key, model) in &schema.models {
            let table = model.table_name();
            for check in self.checks.get(table).into_iter().flatten() {
                let attribute = check_attribute(check, model, schema).unwrap_or_else(|| {
                    unmanaged.push((
                        (table.to_string(), check.name.clone()),
                        format!(
                            "check constraint \"{}\" on \"{table}\" has a condition a prax \
                             schema cannot declare: migrations leave it as it is",
                            check.name
                        ),
                    ));
                    unmanaged_check_attribute(check)
                });
                declared.push((key.clone(), attribute));
            }
        }
        for (key, attribute) in declared {
            if let Some(model) = schema.models.get_mut(&key) {
                model.attributes.push(attribute);
            }
        }
    }

    /// The model name of each table the schema gets (not a view, not
    /// excluded): its name PascalCased, unless tables' names make one name
    /// (`order_line` and `"OrderLine"` are both `OrderLine`). Then the one
    /// named so exactly (else the first by name) keeps it and the others
    /// are suffixed (`OrderLine2`, ...), each with a warning: none is
    /// dropped, and each model's `@@map` names its table.
    fn model_names(&self) -> (HashMap<String, String>, Vec<String>) {
        let mut by_name: std::collections::BTreeMap<String, Vec<&str>> =
            std::collections::BTreeMap::new();
        for table in self
            .tables
            .iter()
            .filter(|t| t.table_type != "VIEW" && self.config.should_include_table(&t.name))
        {
            let tables = by_name.entry(to_pascal_case(&table.name)).or_default();
            if !tables.contains(&table.name.as_str()) {
                tables.push(&table.name);
            }
        }
        let mut taken: std::collections::HashSet<String> = by_name.keys().cloned().collect();
        let mut names = HashMap::new();
        let mut warnings = Vec::new();
        for (name, mut tables) in by_name {
            tables.sort_by_key(|t| (*t != name, *t));
            let mut suffix = 2;
            for table in &tables[1..] {
                let model = loop {
                    let candidate = format!("{name}{suffix}");
                    suffix += 1;
                    if taken.insert(candidate.clone()) {
                        break candidate;
                    }
                };
                warnings.push(format!(
                    "tables \"{}\" and \"{table}\" both make model name {name}: table \"{table}\" \
                     is model {model} (@@map(\"{table}\")); rename the model if you like",
                    tables[0]
                ));
                names.insert((*table).to_string(), model);
            }
            names.insert(tables[0].to_string(), name);
        }
        (names, warnings)
    }

    /// Build an enum from database enum info.
    fn build_enum(&self, info: &EnumInfo) -> Enum {
        let span = Span::new(0, 0);
        let name = Ident::new(to_pascal_case(&info.name), span);
        let mut prax_enum = Enum::new(name, span);

        // Always emit @@map with the real enum type name, mirroring
        // `build_model` above. `Enum::database_name()` falls back to the
        // (PascalCased) enum name when no `@@map` is present, so without
        // this a Postgres enum `user_role` would generate/diff SQL against
        // a type named `UserRole` — which doesn't exist in the live
        // database — while the real `user_role` type is left untouched.
        prax_enum.attributes.push(Attribute::new(
            Ident::new("map", span),
            vec![AttributeArg::positional(
                AttributeValue::String(info.name.clone()),
                span,
            )],
            span,
        ));

        let sanitized = sanitize_variants(&info.values);
        for (raw, value) in info.values.iter().zip(sanitized) {
            let mut variant = EnumVariant::new(Ident::new(value.clone(), span), span);
            // `EnumVariant::db_value()` falls back to the variant name when
            // no `@map` is present — the same fallback gap `Enum::@@map`
            // above fixes for the enum's own name. A raw value that needed
            // sanitizing (e.g. MySQL's `"in-progress"` -> `in_progress`)
            // must pin the real value here, or generated SQL uses the
            // sanitized name instead of the value actually stored in the
            // database.
            if &value != raw {
                variant.attributes.push(Attribute::new(
                    Ident::new("map", span),
                    vec![AttributeArg::positional(
                        AttributeValue::String(raw.clone()),
                        span,
                    )],
                    span,
                ));
            }
            prax_enum.add_variant(variant);
        }

        prax_enum
    }

    /// The `comment` attribute for `text`, on PostgreSQL.
    fn comment(&self, text: Option<&str>) -> Option<Attribute> {
        let text = text.filter(|t| self.postgres_native_types && !t.is_empty())?;
        let span = Span::new(0, 0);
        let text = AttributeArg::positional(AttributeValue::String(text.to_string()), span);
        Some(Attribute::new(
            Ident::new("comment", span),
            vec![text],
            span,
        ))
    }

    /// Build a model from table info. Each index a schema cannot declare
    /// adds its warning to `unmanaged`, keyed by (table, index).
    fn build_model(
        &self,
        table: &TableInfo,
        model_names: &HashMap<String, String>,
        unmanaged: &mut Vec<((String, String), String)>,
    ) -> MigrateResult<Model> {
        let span = Span::new(0, 0);
        let model_of = |table: &str| {
            model_names
                .get(table)
                .cloned()
                .unwrap_or_else(|| to_pascal_case(table))
        };
        let name = Ident::new(model_of(&table.name), span);
        let mut model = Model::new(name, span);

        // Always emit @@map with the real table name. The AST `table_name()`
        // returns the model name when no `@@map` is present and does *not*
        // lowercase it, so a table `users` reverse-engineered to model `Users`
        // would otherwise report its table as `Users`. Pinning `@@map` makes
        // the database table name authoritative — essential for diffing an
        // introspected schema (keyed by table name) without spurious churn.
        model.attributes.push(Attribute::new(
            Ident::new("map", span),
            vec![AttributeArg::positional(
                AttributeValue::String(table.name.clone()),
                span,
            )],
            span,
        ));
        model
            .attributes
            .extend(self.comment(table.comment.as_deref()));

        // Get columns for this table
        let columns = self.columns.get(&table.name).cloned().unwrap_or_default();

        // Get constraints for this table
        let constraints = self
            .constraints
            .get(&table.name)
            .cloned()
            .unwrap_or_default();

        // Find primary key columns
        let pk_columns: Vec<&str> = constraints
            .iter()
            .filter(|c| c.constraint_type == "PRIMARY KEY")
            .flat_map(|c| c.columns.iter().map(|s| s.as_str()))
            .collect();

        // Find unique columns
        let unique_columns: Vec<&str> = constraints
            .iter()
            .filter(|c| c.constraint_type == "UNIQUE")
            .filter(|c| c.columns.len() == 1)
            .flat_map(|c| c.columns.iter().map(|s| s.as_str()))
            .collect();

        // Build fields from columns. A column whose type prax cannot map
        // (an `interval`, a range, PostGIS `geometry`, ...) is kept as an
        // `Unsupported` field, so the differ neither re-adds it (the
        // database has it) nor drops it (the schema cannot declare it).
        // Columns whose names are one field name (`"id"` and `"ID"`) each
        // get one of their own ([`column_field_names`]).
        let field_names = column_field_names(&columns);
        let field_of = |column: &str| {
            field_names
                .get(column)
                .cloned()
                .unwrap_or_else(|| field_name_for_column(column))
        };
        for column in &columns {
            model.add_field(self.build_field(
                column,
                field_of(&column.name),
                &pk_columns,
                &unique_columns,
            )?);
        }

        // A composite primary key is `@@id` over its columns, in key order
        // (its fields are not `@id`: a field's `@id` is a key of its own
        // column alone). On PostgreSQL the key's own name is read too, as
        // `map:`, so a key the schema names differently is renamed; there
        // a single-column key is an `@@id` as well as its field's `@id`.
        if let Some(key) = constraints
            .iter()
            .find(|c| c.constraint_type == "PRIMARY KEY" && !c.columns.is_empty())
            && (self.postgres_native_types || key.columns.len() > 1)
        {
            let mut args = vec![AttributeArg::positional(
                AttributeValue::FieldRefList(
                    key.columns.iter().map(|c| field_of(c).into()).collect(),
                ),
                span,
            )];
            if self.postgres_native_types {
                args.push(AttributeArg::named(
                    Ident::new("map", span),
                    AttributeValue::String(key.name.clone()),
                    span,
                ));
            }
            model
                .attributes
                .push(Attribute::new(Ident::new("id", span), args, span));
        }

        // Synthesize relation fields from foreign key constraints.
        for fk in constraints.iter().filter(|c| {
            c.constraint_type == "FOREIGN KEY"
                && c.referenced_table.is_some()
                && c.referenced_columns.is_some()
        }) {
            let referenced = fk
                .referenced_table
                .as_deref()
                .and_then(|t| self.columns.get(t))
                .map(|c| column_field_names(c))
                .unwrap_or_default();
            let field =
                Self::build_relation_field(fk, &columns, &model, &field_of, &referenced, &model_of);
            model.add_field(field);
        }

        // Emit @@index / @@unique / @unique from the collected indexes.
        // Primary-key indexes are already represented by @id on the pk fields.
        let indexes = self.indexes.get(&table.name).cloned().unwrap_or_default();
        for index in &indexes {
            if index.is_primary {
                continue;
            }

            // An index a schema cannot declare as it is (an expression key,
            // INCLUDE columns, or a method prax does not know, such as an
            // extension's `bloom`) is kept as `unmanaged`: read as its
            // plain columns it would be a different index, so it is never
            // compared, and the differ neither drops nor recreates it (nor
            // creates a schema index of the same name).
            let method = index.index_method.to_ascii_lowercase();
            let unmanaged_reason = match &index.unsupported {
                Some(reason) => Some(reason.clone()),
                None if prax_schema::ast::IndexType::from_str(&method).is_none() => {
                    Some(format!("method `{method}`"))
                }
                // Left alone as the column is.
                None => index.columns.iter().find_map(|c| {
                    match &model.get_field(&field_of(c))?.field_type {
                        FieldType::Unsupported(name) => Some(format!("a column of type `{name}`")),
                        _ => None,
                    }
                }),
            };
            if let Some(reason) = unmanaged_reason {
                unmanaged.push((
                    (table.name.clone(), index.name.clone()),
                    format!(
                        "index \"{}\" on \"{}\" has {reason}, which a prax schema cannot \
                         declare: migrations leave it as it is",
                        index.name, table.name
                    ),
                ));
                model
                    .attributes
                    .push(unmanaged_index_attribute(&index.name));
                continue;
            }
            // See [`Self::add_expression_indexes`].
            if index.expressions.iter().any(Option::is_some) {
                continue;
            }

            // Index attributes reference *field* names (diff.rs maps them
            // back to column names via @map); skip columns that produced no
            // field (e.g. expression indexes) and drop empty indexes.
            let fields: Vec<IndexField> = index
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let order = index.orders.get(i).copied().unwrap_or_default();
                    IndexField::with_order(field_of(c), order.normalized())
                })
                .filter(|f| model.get_field(&f.name).is_some())
                .collect();
            if fields.is_empty() {
                continue;
            }

            let options = index_option_args(index, &method, span);
            // `defaultOps:` only says which operator class an explicit
            // `ops:` would match: it does not set the index apart.
            // Nor does `constraint:`. A column's order does.
            let plain = fields.iter().all(|f| f.order().is_default())
                && options.iter().all(|a| {
                    a.name
                        .as_ref()
                        .is_some_and(|n| matches!(n.as_str(), "defaultOps" | "constraint"))
                });

            // Single-column UNIQUE constraints map to field-level @unique,
            // matching how they are emitted (unless they have options, e.g.
            // a predicate), named with `map:` unless PostgreSQL's
            // inline-constraint name (`<table>_<column>_key`). On
            // PostgreSQL, where whether an index is a constraint's is read,
            // a unique index that is not one stays an `@@unique`. A second
            // one on the column is an `@@unique` of its own, never folded
            // into the first.
            let backs_constraint = constraints.iter().any(|c| {
                c.constraint_type == "UNIQUE" && c.name == index.name && c.columns.len() == 1
            });
            let a_constraint =
                index.is_constraint || backs_constraint || !self.postgres_native_types;
            if index.is_unique && fields.len() == 1 && plain && a_constraint {
                let default_name = format!("{}_{}_key", table.name, index.columns[0]);
                let args = if index.name == default_name {
                    Vec::new()
                } else {
                    vec![AttributeArg::named(
                        Ident::new("map", span),
                        AttributeValue::String(index.name.clone()),
                        span,
                    )]
                };
                // The index of a UNIQUE constraint the field's `@unique`
                // already stands for (`backs_constraint`): name it.
                if let Some(field) = model.fields.get_mut(&fields[0].name)
                    && (backs_constraint || !field.has_attribute("unique"))
                {
                    field.attributes.retain(|a| !a.is("unique"));
                    field
                        .attributes
                        .push(Attribute::new(Ident::new("unique", span), args, span));
                    continue;
                }
            }

            let attr_name = if index.is_unique { "unique" } else { "index" };
            model.attributes.push(Attribute::new(
                Ident::new(attr_name, span),
                vec![
                    AttributeArg::positional(AttributeValue::from_index_fields(fields), span),
                    // Preserve the database index name; diff.rs reads `map`
                    // as the custom index name when diffing.
                    AttributeArg::named(
                        Ident::new("map", span),
                        AttributeValue::String(index.name.clone()),
                        span,
                    ),
                ]
                .into_iter()
                .chain(options)
                .collect(),
                span,
            ));
        }

        Ok(model)
    }

    /// Build a view from table info.
    ///
    /// The `Introspector` trait does not capture view definitions, so no
    /// `@@sql` body can be emitted. That is safe to round-trip: the
    /// migration diff engine skips views without `@@sql` (see
    /// `diff.rs::view_to_diff`), so introspected views are documented in the
    /// schema but never (incorrectly) recreated as tables.
    fn build_view(&self, table: &TableInfo) -> MigrateResult<View> {
        let span = Span::new(0, 0);
        let name = Ident::new(to_pascal_case(&table.name), span);
        let mut view = View::new(name, span);

        // Add @@map attribute if the view name differs from the AST name
        // (same rule as models).
        let view_name = to_pascal_case(&table.name);
        if table.name != view_name && table.name != to_snake_case(&view_name) {
            view.attributes.push(Attribute::new(
                Ident::new("map", span),
                vec![AttributeArg::positional(
                    AttributeValue::String(table.name.clone()),
                    span,
                )],
                span,
            ));
        }

        // Views carry no constraints, so pk/unique sets are empty.
        let columns = self.columns.get(&table.name).cloned().unwrap_or_default();
        let field_names = column_field_names(&columns);
        for column in &columns {
            let name = field_names
                .get(&column.name)
                .cloned()
                .unwrap_or_else(|| field_name_for_column(&column.name));
            let field = self.build_field(column, name, &[], &[])?;
            view.add_field(field);
        }

        Ok(view)
    }

    /// Build a relation field from a foreign key constraint.
    ///
    /// Emits a model-typed field carrying
    /// `@relation(fields: [fk_cols], references: [ref_cols])` on the child
    /// (FK-holding) model — the exact shape `diff.rs::extract_foreign_keys`
    /// reads back when diffing. The back-relation field on the parent model
    /// is intentionally not synthesized; the schema validator does not
    /// require it.
    ///
    /// `field_of` names the field of one of the table's columns;
    /// `referenced` maps the referenced table's columns to their fields;
    /// `model_of` names a table's model.
    fn build_relation_field(
        fk: &ConstraintInfo,
        columns: &[ColumnInfo],
        model: &Model,
        field_of: &dyn Fn(&str) -> String,
        referenced: &HashMap<String, String>,
        model_of: &dyn Fn(&str) -> String,
    ) -> Field {
        let span = Span::new(0, 0);
        let referenced_table = fk.referenced_table.as_deref().unwrap_or_default();
        let referenced_columns = fk.referenced_columns.as_deref().unwrap_or_default();

        // Relation field name: for a single-column FK like `author_id`, use
        // the column prefix (`author`); otherwise fall back to the
        // camelCased referenced model name. Collisions (e.g. multiple FKs to
        // the same table) get a numeric suffix.
        let base = if fk.columns.len() == 1 {
            fk.columns[0]
                .strip_suffix("_id")
                .filter(|s| !s.is_empty())
                .map(String::from)
        } else {
            None
        }
        .unwrap_or_else(|| to_camel_case(&to_pascal_case(referenced_table)));
        let base = if is_valid_field_identifier(&base) {
            base
        } else {
            field_name_for_column(&base)
        };

        let mut field_name = base.clone();
        let mut suffix = 2;
        while model.get_field(&field_name).is_some() {
            field_name = format!("{base}_{suffix}");
            suffix += 1;
        }

        // The relation is optional when any FK column is nullable.
        let modifier = if fk
            .columns
            .iter()
            .any(|col| columns.iter().any(|c| &c.name == col && c.is_nullable))
        {
            TypeModifier::Optional
        } else {
            TypeModifier::Required
        };

        // The referential actions, as a schema writes them (`Cascade`);
        // `NO ACTION`, the default, is left out.
        let action = |sql: Option<&str>| match sql.map(|a| a.trim().to_ascii_uppercase()) {
            Some(a) if a == "CASCADE" => Some("Cascade"),
            Some(a) if a == "RESTRICT" => Some("Restrict"),
            Some(a) if a == "SET NULL" => Some("SetNull"),
            Some(a) if a == "SET DEFAULT" => Some("SetDefault"),
            _ => None,
        };
        let actions: Vec<AttributeArg> = [
            ("onDelete", action(fk.on_delete.as_deref())),
            ("onUpdate", action(fk.on_update.as_deref())),
        ]
        .into_iter()
        .filter_map(|(name, action)| {
            action.map(|a| {
                AttributeArg::named(
                    Ident::new(name, span),
                    AttributeValue::Ident(a.into()),
                    span,
                )
            })
        })
        .collect();

        let deferrability = fk.deferrability.as_argument().map(|value| {
            AttributeArg::named(
                Ident::new("deferrable", span),
                AttributeValue::Ident(value.into()),
                span,
            )
        });
        let attributes = vec![Attribute::new(
            Ident::new("relation", span),
            vec![
                AttributeArg::named(
                    Ident::new("fields", span),
                    AttributeValue::FieldRefList(
                        fk.columns.iter().map(|c| field_of(c).into()).collect(),
                    ),
                    span,
                ),
                AttributeArg::named(
                    Ident::new("references", span),
                    AttributeValue::FieldRefList(
                        referenced_columns
                            .iter()
                            .map(|c| {
                                referenced
                                    .get(c)
                                    .cloned()
                                    .unwrap_or_else(|| field_name_for_column(c))
                                    .into()
                            })
                            .collect(),
                    ),
                    span,
                ),
                // Preserve the database constraint name so the diff engine
                // (which keys foreign keys by constraint name) matches this
                // FK against the same relation in a target schema instead of
                // proposing a drop/add. Without this, diff.rs auto-derives
                // `fk_<table>_<cols>`, which will not match a real DB name.
                AttributeArg::named(
                    Ident::new("map", span),
                    AttributeValue::String(fk.name.clone()),
                    span,
                ),
            ]
            .into_iter()
            .chain(actions)
            .chain(deferrability)
            .collect(),
            span,
        )];

        Field::new(
            Ident::new(field_name, span),
            FieldType::Model(model_of(referenced_table).into()),
            modifier,
            attributes,
            span,
        )
    }

    /// Build a field from column info.
    fn build_field(
        &self,
        column: &ColumnInfo,
        field_name: String,
        pk_columns: &[&str],
        unique_columns: &[&str],
    ) -> MigrateResult<Field> {
        let span = Span::new(0, 0);
        // The Prax field name ([`column_field_names`]); a column named
        // otherwise keeps its name with @map below.
        let needs_map = field_name != column.name;
        let name = Ident::new(field_name, span);

        // Map SQL type to Prax type; a PostgreSQL array (`_text`) is a list
        // of its element type.
        let (field_type, is_list) = self.column_field_type(column);

        // Determine modifier
        let modifier = match (is_list, column.is_nullable) {
            (true, true) => TypeModifier::OptionalList,
            (true, false) => TypeModifier::List,
            (false, true) => TypeModifier::Optional,
            (false, false) => TypeModifier::Required,
        };

        let mut attributes = Vec::new();

        // Add @id if this column alone is the primary key (a composite key
        // is the model's `@@id`), and `@auto` if a key column is a serial.
        if pk_columns.contains(&column.name.as_str()) {
            if pk_columns.len() == 1 {
                attributes.push(Attribute::simple(Ident::new("id", span), span));
            }

            // Check for auto-increment
            if let Some(default) = &column.column_default
                && (default.contains("nextval") || default.contains("SERIAL"))
            {
                attributes.push(Attribute::simple(Ident::new("auto", span), span));
            }
        }

        // Add @unique if this is a unique column
        if unique_columns.contains(&column.name.as_str()) {
            attributes.push(Attribute::simple(Ident::new("unique", span), span));
        }

        // Add @db.<Type>(args) when the column's type is not the one its
        // scalar implies.
        if self.postgres_native_types
            && let Some((name, args)) = postgres_native_type(column)
        {
            attributes.push(Attribute::new(
                Ident::new(format!("db.{name}"), span),
                args.into_iter()
                    .map(|n| AttributeArg::positional(AttributeValue::Int(i64::from(n)), span))
                    .collect(),
                span,
            ));
        }

        // Add @default if there's a default value. A PostgreSQL default is
        // read in full (a sequence's `nextval(...)` included: the differ
        // matches it against an auto-increment target); elsewhere
        // auto-increment defaults are skipped.
        let parsed = match &column.column_default {
            Some(default) if self.postgres_native_types => parse_postgres_default(default),
            Some(default) if !default.contains("nextval") => parse_default_value(default),
            _ => None,
        };
        if let Some(value) = parsed {
            attributes.push(Attribute::new(
                Ident::new("default", span),
                vec![AttributeArg::positional(value, span)],
                span,
            ));
        }

        if let Some(generated) = &column.generated {
            let sql = AttributeValue::String(generated.expression.clone());
            attributes.push(Attribute::new(
                Ident::new("generated", span),
                vec![AttributeArg::positional(sql, span)],
                span,
            ));
            let kind = if generated.stored {
                "stored"
            } else {
                "virtual"
            };
            attributes.push(Attribute::simple(Ident::new(kind, span), span));
        }

        // Add @map when the column name isn't usable as the Prax field name
        // (not a valid snake_case identifier), preserving the real name.
        if needs_map {
            attributes.push(Attribute::new(
                Ident::new("map", span),
                vec![AttributeArg::positional(
                    AttributeValue::String(column.name.clone()),
                    span,
                )],
                span,
            ));
        }

        attributes.extend(self.comment(column.comment.as_deref()));

        Ok(Field::new(name, field_type, modifier, attributes, span))
    }

    /// The field type of `column` and whether it is a list: a PostgreSQL
    /// array (`data_type` `ARRAY`, udt `_element`) is a list of its element
    /// type, or `Unsupported("element[]")` when prax cannot map the element.
    fn column_field_type(&self, column: &ColumnInfo) -> (FieldType, bool) {
        if column.data_type.eq_ignore_ascii_case("ARRAY")
            && let Some(element) = column.udt_name.strip_prefix('_')
        {
            return match self.known_field_type(element, "", column) {
                Some(field_type) => (field_type, true),
                None => (FieldType::Unsupported(format!("{element}[]").into()), false),
            };
        }
        let field_type = self
            .known_field_type(&column.udt_name, &column.data_type, column)
            .unwrap_or_else(|| FieldType::Unsupported(column.udt_name.clone().into()));
        (field_type, false)
    }

    /// Convert SQL type to Prax type: `Unsupported(udt_name)` for a type
    /// prax has no mapping for.
    #[cfg(test)]
    fn sql_type_to_prax(&self, udt_name: &str, data_type: &str) -> MigrateResult<FieldType> {
        let column = ColumnInfo {
            name: String::new(),
            data_type: data_type.to_string(),
            udt_name: udt_name.to_string(),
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
        Ok(self.column_field_type(&column).0)
    }

    /// The field type of a column of type `udt_name` (`data_type` as a
    /// fallback), or `None` when prax has no mapping for it. Vector types
    /// read their dimensions from the column's `character_maximum_length`.
    fn known_field_type(
        &self,
        udt_name: &str,
        data_type: &str,
        column: &ColumnInfo,
    ) -> Option<FieldType> {
        // Check if this is a known enum
        if self.enums.iter().any(|e| e.name == udt_name) {
            return Some(FieldType::Enum(to_pascal_case(udt_name).into()));
        }
        let dims = column
            .character_maximum_length
            .and_then(|n| u32::try_from(n).ok());

        let scalar = match udt_name {
            "int2" | "int4" | "integer" | "smallint" => ScalarType::Int,
            "int8" | "bigint" => ScalarType::BigInt,
            "float4" | "float8" | "real" | "double precision" => ScalarType::Float,
            "numeric" | "decimal" | "money" => ScalarType::Decimal,
            "text" | "varchar" | "char" | "character varying" | "character" | "bpchar" | "inet"
            | "cidr" | "macaddr" | "macaddr8" | "xml" | "tsvector" | "citext" => ScalarType::String,
            "bool" | "boolean" => ScalarType::Boolean,
            "timestamp"
            | "timestamptz"
            | "timestamp with time zone"
            | "timestamp without time zone" => ScalarType::DateTime,
            "date" => ScalarType::Date,
            "time" | "timetz" | "time with time zone" | "time without time zone" => {
                ScalarType::Time
            }
            "json" | "jsonb" => ScalarType::Json,
            "bytea" => ScalarType::Bytes,
            "uuid" => ScalarType::Uuid,
            "vector" => ScalarType::Vector(dims),
            "halfvec" => ScalarType::HalfVector(dims),
            "sparsevec" => ScalarType::SparseVector(dims),
            "bit" => ScalarType::Bit(dims),
            _ => {
                // Try to match by data_type as fallback
                match data_type {
                    "integer" | "smallint" => ScalarType::Int,
                    "bigint" => ScalarType::BigInt,
                    "real" | "double precision" => ScalarType::Float,
                    "numeric" => ScalarType::Decimal,
                    "character varying" | "character" | "text" => ScalarType::String,
                    "boolean" => ScalarType::Boolean,
                    "timestamp with time zone" | "timestamp without time zone" => {
                        ScalarType::DateTime
                    }
                    "date" => ScalarType::Date,
                    "time with time zone" | "time without time zone" => ScalarType::Time,
                    "json" | "jsonb" => ScalarType::Json,
                    "bytea" => ScalarType::Bytes,
                    "uuid" => ScalarType::Uuid,
                    _ => return None,
                }
            }
        };

        Some(FieldType::Scalar(scalar))
    }
}

/// The PostgreSQL default precision of `time`, `timestamp` and
/// `timestamptz` columns.
const POSTGRES_DEFAULT_DATETIME_PRECISION: i32 = 6;

/// The `@db.*` native type (name and arguments) for a PostgreSQL column
/// whose type its scalar does not imply; see
/// [`SchemaBuilder::with_postgres_native_types`].
///
/// An array's native type is its element's (`_varchar` is `@db.VarChar`).
fn postgres_native_type(column: &ColumnInfo) -> Option<(&'static str, Vec<i32>)> {
    let precision = column
        .datetime_precision
        .filter(|p| *p != POSTGRES_DEFAULT_DATETIME_PRECISION);
    let udt = match column.udt_name.strip_prefix('_') {
        Some(element) if column.data_type.eq_ignore_ascii_case("ARRAY") => element,
        _ => column.udt_name.as_str(),
    };
    match udt {
        "int2" => Some(("SmallInt", Vec::new())),
        "float4" => Some(("Real", Vec::new())),
        "varchar" => Some((
            "VarChar",
            column.character_maximum_length.into_iter().collect(),
        )),
        "bpchar" => Some((
            "Char",
            column.character_maximum_length.into_iter().collect(),
        )),
        "numeric" => column
            .numeric_precision
            .map(|p| ("Decimal", vec![p, column.numeric_scale.unwrap_or(0)])),
        "timestamp" => Some(("Timestamp", precision.into_iter().collect())),
        "timestamptz" => precision.map(|p| ("Timestamptz", vec![p])),
        "time" => precision.map(|p| ("Time", vec![p])),
        "timetz" => Some(("Timetz", precision.into_iter().collect())),
        "json" => Some(("Json", Vec::new())),
        "inet" => Some(("Inet", Vec::new())),
        "cidr" => Some(("Cidr", Vec::new())),
        "macaddr" => Some(("MacAddr", Vec::new())),
        "macaddr8" => Some(("MacAddr8", Vec::new())),
        "xml" => Some(("Xml", Vec::new())),
        "money" => Some(("Money", Vec::new())),
        "tsvector" => Some(("TsVector", Vec::new())),
        "citext" => Some(("Citext", Vec::new())),
        _ => None,
    }
}

/// The value of a single-quoted SQL literal at the start of `s` (`''` is
/// one quote) and the text after its closing quote, or `None` when `s` does
/// not start with a complete one.
fn split_quoted_literal(s: &str) -> Option<(String, &str)> {
    let rest = s.strip_prefix('\'')?;
    let mut value = String::new();
    let mut chars = rest.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\'' {
            if let Some((_, '\'')) = chars.peek() {
                value.push('\'');
                chars.next();
                continue;
            }
            return Some((value, &rest[i + 1..]));
        }
        value.push(c);
    }
    None
}

/// Whether `cast` (the text after `::`, e.g. `integer` or `numeric(10,2)`)
/// names a numeric type.
fn is_numeric_cast(cast: &str) -> bool {
    let base = cast
        .split('(')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "smallint"
            | "integer"
            | "bigint"
            | "int2"
            | "int4"
            | "int8"
            | "numeric"
            | "decimal"
            | "real"
            | "double precision"
            | "float4"
            | "float8"
    )
}

/// What an index has that no schema can declare, when it is its key.
const EXPRESSION_KEY: &str = "a key that is an expression";

/// The key list of the `@@index`/`@@unique` of `model` (in `schema`) that
/// declares the database's `index`. `None` when no schema can declare it.
#[must_use]
pub fn index_keys_value(
    index: &IndexInfo,
    model: &Model,
    schema: &Schema,
) -> Option<AttributeValue> {
    let key = |(i, column): (usize, &String)| {
        if let Some(sql) = index.expressions.get(i).and_then(Option::as_ref) {
            // One that sorts otherwise has no words.
            let order = index.orders.get(i).copied().unwrap_or_default();
            // Nor has an index on a column prax cannot manage.
            let unsupported = |e: &prax_schema::expr::SchemaExpr| match e {
                prax_schema::expr::SchemaExpr::Name(name) => model
                    .fields
                    .get(name)
                    .is_some_and(|f| matches!(f.field_type, FieldType::Unsupported(_))),
                _ => false,
            };
            return crate::checks::declared_key(sql, model, schema)
                .filter(|key| order.is_default() && !key.any(&unsupported))
                .map(IndexKey::Expr);
        }
        let field = model
            .fields
            .values()
            .find(|f| !f.is_relation() && crate::diff::field_column_name(f) == column)?;
        let order = index.orders.get(i).copied().unwrap_or_default();
        let known = !matches!(field.field_type, FieldType::Unsupported(_));
        known.then(|| IndexKey::Field(IndexField::with_order(field.name(), order.normalized())))
    };
    let keys: Option<Vec<_>> = index.columns.iter().enumerate().map(key).collect();
    keys.map(AttributeValue::from_index_keys)
}

/// What stands for an index no schema can declare, so that the differ leaves
/// it alone.
#[must_use]
pub fn unmanaged_index_attribute(name: &str) -> Attribute {
    let span = Span::new(0, 0);
    let named = |name: &str, value| AttributeArg::named(Ident::new(name, span), value, span);
    Attribute::new(
        Ident::new("index", span),
        vec![
            AttributeArg::positional(AttributeValue::FieldRefList(Vec::new()), span),
            named("map", AttributeValue::String(name.to_string())),
            named("unmanaged", AttributeValue::Boolean(true)),
        ],
        span,
    )
}

/// The `@@index` / `@@unique` options describing `index` (whose method,
/// lowercased, is `method`): `type:` unless B-tree, `ops:` (a non-default
/// operator class) or `defaultOps:` (the default one, which an explicit
/// `ops:` naming it matches), `where:`, `nulls: NotDistinct`, `constraint:
/// true` (a UNIQUE constraint's), and the storage parameters `m:`,
/// `ef_construction:` and `lists:`.
fn index_option_args(index: &IndexInfo, method: &str, span: Span) -> Vec<AttributeArg> {
    let named = |name: &str, value: AttributeValue| {
        AttributeArg::named(Ident::new(name, span), value, span)
    };
    let mut args = Vec::new();
    if method != "btree" {
        args.push(named("type", AttributeValue::Ident(method.into())));
    }
    // One operator class for every column is a name, one per column a
    // list.
    let names = |opclasses: &[String]| match opclasses {
        [one] => AttributeValue::String(one.clone()),
        per_column => AttributeValue::Array(
            per_column
                .iter()
                .map(|o| AttributeValue::String(o.clone()))
                .collect(),
        ),
    };
    if !index.opclasses.is_empty() {
        args.push(named("ops", names(&index.opclasses)));
    } else if !index.default_opclasses.is_empty() {
        args.push(named("defaultOps", names(&index.default_opclasses)));
    }
    if let Some(predicate) = &index.predicate {
        args.push(named("where", AttributeValue::String(predicate.clone())));
    }
    if index.nulls_not_distinct {
        args.push(named("nulls", AttributeValue::Ident("NotDistinct".into())));
    }
    if index.is_constraint && index.is_unique {
        args.push(named("constraint", AttributeValue::Boolean(true)));
    }
    for option in &index.options {
        if let Some((name, value)) = option.split_once('=')
            && matches!(name.trim(), "m" | "ef_construction" | "lists")
            && let Ok(value) = value.trim().parse::<i64>()
        {
            args.push(named(name.trim(), AttributeValue::Int(value)));
        }
    }
    args
}

/// Parse a default value expression into an AttributeValue.
///
/// PostgreSQL reports a string default as a quoted literal with its quotes
/// doubled and a cast (`'it''s'::text`), and a negative number as a quoted
/// literal cast to its type (`'-1'::integer`); both are read back to the
/// value a schema writes (`"it's"`, `-1`).
fn parse_default_value(default: &str) -> Option<AttributeValue> {
    let trimmed = default.trim();

    // A quoted literal, optionally cast (`'x'::text`, `'-1'::integer`).
    if let Some((value, rest)) = split_quoted_literal(trimmed) {
        let rest = rest.trim();
        if rest.is_empty() {
            return Some(AttributeValue::String(value));
        }
        if let Some(cast) = rest.strip_prefix("::")
            && is_type_name(cast)
        {
            if is_numeric_cast(cast) {
                if let Ok(int) = value.trim().parse::<i64>() {
                    return Some(AttributeValue::Int(int));
                }
                if let Ok(float) = value.trim().parse::<f64>() {
                    return Some(AttributeValue::Float(float));
                }
            }
            return Some(AttributeValue::String(value));
        }
        // An expression starting with a literal: keep it whole.
        return Some(AttributeValue::String(trimmed.to_string()));
    }

    // Handle booleans
    if trimmed == "true" || trimmed == "TRUE" {
        return Some(AttributeValue::Boolean(true));
    }
    if trimmed == "false" || trimmed == "FALSE" {
        return Some(AttributeValue::Boolean(false));
    }

    // Handle NULL
    if trimmed.to_uppercase() == "NULL" {
        return None;
    }

    // Handle integers
    if let Ok(int) = trimmed.parse::<i64>() {
        return Some(AttributeValue::Int(int));
    }

    // Handle floats
    if let Ok(float) = trimmed.parse::<f64>() {
        return Some(AttributeValue::Float(float));
    }

    // Handle strings (enclosed in quotes)
    if (trimmed.starts_with('\'') && trimmed.ends_with('\''))
        || (trimmed.starts_with('"') && trimmed.ends_with('"'))
    {
        let inner = &trimmed[1..trimmed.len() - 1];
        return Some(AttributeValue::String(inner.to_string()));
    }

    // A value cast to a type (`0::smallint`): only when the cast is the
    // whole remainder, so `'a'::text || 'b'` is not cut short.
    if let Some((value, cast)) = trimmed.split_once("::")
        && is_type_name(cast)
    {
        return parse_default_value(value);
    }

    // Handle function calls (e.g., now(), uuid_generate_v4())
    if let Some(name) = bare_call(trimmed) {
        return Some(AttributeValue::Function(name.into(), vec![]));
    }
    // An expression, kept whole, and so a bit literal of MySQL.
    let is_bits = trimmed
        .strip_prefix("b'")
        .and_then(|t| t.strip_suffix('\''))
        .is_some_and(|bits| bits.bytes().all(|b| matches!(b, b'0' | b'1')));
    if trimmed.contains('(') || is_bits {
        return Some(db_generated(trimmed));
    }

    // Bare SQL keyword defaults (no parens) — `CURRENT_TIMESTAMP`, `now`,
    // `CURRENT_DATE`, `CURRENT_TIME`. These render unquoted, and the target
    // schema expresses the same thing as `@default(now())` →
    // `CURRENT_TIMESTAMP`. Normalizing to the matching function form here is
    // what stops an unchanged timestamp default from churning
    // (`'CURRENT_TIMESTAMP'` string vs `CURRENT_TIMESTAMP` keyword).
    match trimmed.to_ascii_uppercase().as_str() {
        "CURRENT_TIMESTAMP" | "NOW" => {
            return Some(AttributeValue::Function("now".into(), vec![]));
        }
        "CURRENT_DATE" => {
            return Some(AttributeValue::Function("current_date".into(), vec![]));
        }
        "CURRENT_TIME" => {
            return Some(AttributeValue::Function("current_time".into(), vec![]));
        }
        _ => {}
    }

    // Unknown default - return as string
    Some(AttributeValue::String(trimmed.to_string()))
}

/// Whether `text` (what follows a `::` cast) is a type name and nothing
/// else: `integer`, `character varying`, `numeric(10,2)`, `text[]`,
/// `timestamp(3) without time zone`, `"Flag"`, `public."Flag"`; not
/// `text || 'b'::text` or `numeric + 1`.
fn is_type_name(text: &str) -> bool {
    let text = text.trim();
    let starts_well = text
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '"');
    if !starts_well {
        return false;
    }
    let mut in_quotes = false;
    let mut in_parens = false;
    for c in text.chars() {
        let ok = match c {
            '"' => {
                in_quotes = !in_quotes;
                true
            }
            _ if in_quotes => true,
            '(' if !in_parens => {
                in_parens = true;
                true
            }
            ')' if in_parens => {
                in_parens = false;
                true
            }
            _ if in_parens => c.is_ascii_digit() || c == ',' || c == ' ',
            '[' | ']' | '.' | ' ' | '_' => true,
            _ => c.is_ascii_alphanumeric(),
        };
        if !ok {
            return false;
        }
    }
    !in_quotes && !in_parens
}

/// The name of a call with no arguments (`now()`, `gen_random_uuid()`,
/// `public.uuid_generate_v4()`), optionally parenthesized, or `None`.
fn bare_call(text: &str) -> Option<&str> {
    let mut text = text.trim();
    while let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        text = inner.trim();
    }
    let name = text.strip_suffix("()")?;
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    valid.then_some(name)
}

/// `dbgenerated("<expr>")`: a default expression kept verbatim.
fn db_generated(expr: &str) -> AttributeValue {
    AttributeValue::Function(
        "dbgenerated".into(),
        vec![AttributeValue::String(expr.to_string())],
    )
}

/// Parse a PostgreSQL column default (`information_schema.columns
/// .column_default`) into the `@default` a schema writes for it.
///
/// A quoted literal, cast or not (`'it''s'::text`, `'-1'::integer`), is its
/// value; a call with no arguments (`now()`, `(gen_random_uuid())::text`)
/// that function; `true`, `false` and numbers themselves; `CURRENT_TIMESTAMP`
/// and friends their function. Anything else (`'a'::text || 'b'::text`,
/// `nextval('s'::regclass)`, `lower('X'::text)`, `CURRENT_USER`) is kept
/// whole as `dbgenerated("<expr>")`, which renders back verbatim.
pub(crate) fn parse_postgres_default(default: &str) -> Option<AttributeValue> {
    let trimmed = default.trim();

    if let Some((value, rest)) = split_quoted_literal(trimmed) {
        let rest = rest.trim();
        if rest.is_empty() {
            return Some(AttributeValue::String(value));
        }
        if let Some(cast) = rest.strip_prefix("::")
            && is_type_name(cast)
        {
            if is_numeric_cast(cast) {
                if let Ok(int) = value.trim().parse::<i64>() {
                    return Some(AttributeValue::Int(int));
                }
                if let Ok(float) = value.trim().parse::<f64>() {
                    return Some(AttributeValue::Float(float));
                }
            }
            return Some(AttributeValue::String(value));
        }
        return Some(db_generated(trimmed));
    }

    // A cast call or number: `(gen_random_uuid())::text`, `0::smallint`.
    let uncast = match trimmed.rsplit_once("::") {
        Some((value, cast)) if is_type_name(cast) => value.trim(),
        _ => trimmed,
    };
    if let Some(name) = bare_call(uncast) {
        return Some(AttributeValue::Function(name.into(), vec![]));
    }
    let number = uncast.trim_start_matches('(').trim_end_matches(')');
    if let Ok(int) = number.parse::<i64>() {
        return Some(AttributeValue::Int(int));
    }
    if let Ok(float) = number.parse::<f64>() {
        return Some(AttributeValue::Float(float));
    }

    match trimmed.to_ascii_uppercase().as_str() {
        "TRUE" => Some(AttributeValue::Boolean(true)),
        "FALSE" => Some(AttributeValue::Boolean(false)),
        "NULL" => None,
        "CURRENT_TIMESTAMP" | "NOW" => Some(AttributeValue::Function("now".into(), vec![])),
        // `CURRENT_DATE` too, which is no function.
        _ => Some(db_generated(trimmed)),
    }
}

/// Sanitize a raw introspected value into a legal `.prax` identifier
/// (`ASCII_ALPHA (ASCII_ALPHANUMERIC | '_')*`). Mirrors
/// `prax_query::introspection::sanitize_identifier` so a re-introspected
/// source enum's variants match what `db pull` wrote to disk — a MySQL
/// enum value can be arbitrary text (`"in-progress"`, `"1"`, `""`), none of
/// which the schema grammar's `identifier` rule accepts verbatim.
///
/// ⚠️ Duplicated verbatim in that crate rather than shared — this crate
/// depends only on `prax-schema`, not on `prax-query`. Change the transform
/// in both places, or the two sides drift and churn every diff.
pub fn sanitize_identifier(raw: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    match mapped.chars().next() {
        Some(c) if c.is_ascii_alphabetic() => mapped,
        Some(_) => format!("V{}", mapped),
        None => "V".to_string(),
    }
}

/// Sanitize each of an enum's raw values, disambiguating any that collide
/// after sanitization (e.g. `"in-progress"` and `"in_progress"` both map to
/// `in_progress`) with a numeric suffix so no enum ends up with two
/// identically-named variants.
///
/// Mirrors `prax_query::introspection`'s identically-named helper — both
/// must apply the same transform, in the same order, to the same
/// `EnumInfo::values`, so this diff-source enum's variant names match what
/// `db pull` wrote to disk.
pub fn sanitize_variants(values: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::with_capacity(values.len());
    let mut result: Vec<String> = Vec::with_capacity(values.len());
    for raw in values {
        let base = sanitize_identifier(raw);
        let mut candidate = base.clone();
        let mut suffix = 2;
        while !seen.insert(candidate.clone()) {
            candidate = format!("{}_{}", base, suffix);
            suffix += 1;
        }
        result.push(candidate);
    }
    result
}

/// Convert snake_case to PascalCase.
pub fn to_pascal_case(s: &str) -> String {
    // Words are split on every character an identifier cannot hold (`_`,
    // a space, `-`, ...), so `Order Line` is `OrderLine`; a name that would
    // start with a digit gets a `V` (as `sanitize_identifier` does). The
    // caller keeps the real name with `@@map`.
    let joined: String = s
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().chain(chars).collect(),
            }
        })
        .collect();
    match joined.chars().next() {
        Some(c) if c.is_ascii_digit() => format!("V{joined}"),
        _ => joined,
    }
}

/// Convert PascalCase to snake_case.
fn to_snake_case(s: &str) -> String {
    let mut result = String::new();
    for (i, ch) in s.chars().enumerate() {
        if ch.is_uppercase() {
            if i > 0 {
                result.push('_');
            }
            result.push(ch.to_lowercase().next().unwrap_or(ch));
        } else {
            result.push(ch);
        }
    }
    result
}

/// Convert PascalCase to camelCase (first character lowercased).
fn to_camel_case(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_lowercase().chain(chars).collect(),
    }
}

/// Whether `name` is a valid snake_case Prax field identifier
/// (`[a-z][a-z0-9_]*`). The grammar requires an ASCII letter start, so a
/// leading digit or underscore is not parseable.
fn is_valid_field_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Derive the Prax field name for a database column.
///
/// Valid snake_case column names are used as-is. Anything else is
/// sanitized — camelCase boundaries split, lowercased, runs of invalid
/// characters collapsed to a single `_`, and a `col_` prefix when the
/// result would start with a digit — and the original column name is
/// preserved on the field via `@map`.
/// The field name of each of a table's columns
/// ([`field_name_for_column`]), keyed by column. Columns whose names are
/// one field name (`"id"` and `"ID"`, or `"Name"` and `"name"`) are never
/// one field: a later column's name takes a numeric suffix (`id_2`), one
/// no other column's name gives, and keeps its column with `@map`.
fn column_field_names(columns: &[ColumnInfo]) -> HashMap<String, String> {
    let bases: Vec<String> = columns
        .iter()
        .map(|c| field_name_for_column(&c.name))
        .collect();
    let mut taken: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut names = HashMap::with_capacity(columns.len());
    for (column, base) in columns.iter().zip(&bases) {
        let mut name = base.clone();
        let mut suffix = 2;
        while taken.contains(&name) || (name != *base && bases.contains(&name)) {
            name = format!("{base}_{suffix}");
            suffix += 1;
        }
        taken.insert(name.clone());
        names.insert(column.name.clone(), name);
    }
    names
}

fn field_name_for_column(column_name: &str) -> String {
    if is_valid_field_identifier(column_name) {
        return column_name.to_string();
    }

    // Split camelCase boundaries, then lowercase.
    let mut snake = String::with_capacity(column_name.len() + 4);
    let mut prev_lower_or_digit = false;
    for ch in column_name.chars() {
        if ch.is_ascii_uppercase() && prev_lower_or_digit {
            snake.push('_');
        }
        snake.push(ch.to_ascii_lowercase());
        prev_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
    }

    // Collapse any remaining invalid characters to single underscores.
    let mut out = String::with_capacity(snake.len());
    for ch in snake.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if !out.is_empty() && !out.ends_with('_') {
            out.push('_');
        }
    }
    while out.ends_with('_') {
        out.pop();
    }

    if out.is_empty() {
        return "column".to_string();
    }
    if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return format!("col_{out}");
    }
    out
}

/// SQL queries for PostgreSQL introspection.
pub mod postgres_queries {
    /// Query to get all tables and views.
    pub const TABLES: &str = r#"
        SELECT
            table_name,
            table_schema,
            table_type
        FROM information_schema.tables
        WHERE table_schema = $1
        ORDER BY table_name
    "#;

    /// Query to get columns for a table.
    pub const COLUMNS: &str = r#"
        SELECT
            column_name,
            data_type,
            udt_name,
            character_maximum_length,
            numeric_precision,
            numeric_scale,
            datetime_precision,
            is_nullable = 'YES' as is_nullable,
            column_default,
            ordinal_position
        FROM information_schema.columns
        WHERE table_schema = $1 AND table_name = $2
        ORDER BY ordinal_position
    "#;

    /// Query to get constraints.
    pub const CONSTRAINTS: &str = r#"
        SELECT
            tc.constraint_name,
            tc.constraint_type,
            tc.table_name,
            kcu.column_name,
            ccu.table_name AS referenced_table,
            ccu.column_name AS referenced_column,
            rc.delete_rule,
            rc.update_rule
        FROM information_schema.table_constraints tc
        LEFT JOIN information_schema.key_column_usage kcu
            ON tc.constraint_name = kcu.constraint_name
            AND tc.table_schema = kcu.table_schema
        LEFT JOIN information_schema.constraint_column_usage ccu
            ON tc.constraint_name = ccu.constraint_name
            AND tc.table_schema = ccu.table_schema
            AND tc.constraint_type = 'FOREIGN KEY'
        LEFT JOIN information_schema.referential_constraints rc
            ON tc.constraint_name = rc.constraint_name
            AND tc.table_schema = rc.constraint_schema
        WHERE tc.table_schema = $1 AND tc.table_name = $2
        ORDER BY tc.constraint_name, kcu.ordinal_position
    "#;

    /// Query to get indexes.
    pub const INDEXES: &str = r#"
        SELECT
            i.relname AS index_name,
            t.relname AS table_name,
            array_agg(a.attname ORDER BY array_position(ix.indkey, a.attnum)) AS columns,
            ix.indisunique AS is_unique,
            ix.indisprimary AS is_primary,
            am.amname AS index_method
        FROM pg_index ix
        JOIN pg_class i ON ix.indexrelid = i.oid
        JOIN pg_class t ON ix.indrelid = t.oid
        JOIN pg_namespace n ON t.relnamespace = n.oid
        JOIN pg_am am ON i.relam = am.oid
        JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = ANY(ix.indkey)
        WHERE n.nspname = $1 AND t.relname = $2
        GROUP BY i.relname, t.relname, ix.indisunique, ix.indisprimary, am.amname
    "#;

    /// Query to get enums.
    pub const ENUMS: &str = r#"
        SELECT
            t.typname AS enum_name,
            n.nspname AS schema_name,
            array_agg(e.enumlabel ORDER BY e.enumsortorder) AS enum_values
        FROM pg_type t
        JOIN pg_namespace n ON t.typnamespace = n.oid
        JOIN pg_enum e ON t.oid = e.enumtypid
        WHERE n.nspname = $1
        GROUP BY t.typname, n.nspname
    "#;
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_schema::ast::{NullsOrder, SortOrder};

    #[test]
    fn test_to_pascal_case() {
        assert_eq!(to_pascal_case("user"), "User");
        assert_eq!(to_pascal_case("user_profile"), "UserProfile");
        assert_eq!(
            to_pascal_case("user_profile_settings"),
            "UserProfileSettings"
        );
        assert_eq!(to_pascal_case("_user_"), "User");
    }

    #[test]
    fn test_to_snake_case() {
        assert_eq!(to_snake_case("User"), "user");
        assert_eq!(to_snake_case("UserProfile"), "user_profile");
        assert_eq!(to_snake_case("HTTPResponse"), "h_t_t_p_response");
    }

    #[test]
    fn test_parse_default_value_boolean() {
        assert!(matches!(
            parse_default_value("true"),
            Some(AttributeValue::Boolean(true))
        ));
        assert!(matches!(
            parse_default_value("false"),
            Some(AttributeValue::Boolean(false))
        ));
    }

    #[test]
    fn test_parse_default_value_int() {
        assert!(matches!(
            parse_default_value("42"),
            Some(AttributeValue::Int(42))
        ));
        assert!(matches!(
            parse_default_value("-5"),
            Some(AttributeValue::Int(-5))
        ));
    }

    #[test]
    #[allow(clippy::approx_constant)]
    fn test_parse_default_value_float() {
        if let Some(AttributeValue::Float(f)) = parse_default_value("3.14") {
            assert!((f - 3.14).abs() < 0.001);
        } else {
            panic!("Expected Float");
        }
    }

    #[test]
    fn test_parse_default_value_string() {
        if let Some(AttributeValue::String(s)) = parse_default_value("'hello'") {
            assert_eq!(s.as_str(), "hello");
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_parse_default_value_function() {
        if let Some(AttributeValue::Function(name, args)) = parse_default_value("now()") {
            assert_eq!(name.as_str(), "now");
            assert!(args.is_empty());
        } else {
            panic!("Expected Function");
        }
    }

    /// PostgreSQL's renderings of string and negative-number defaults are
    /// read back to the schema's values.
    #[test]
    fn test_parse_default_value_reads_postgres_literals() {
        let string = |s: &str| Some(AttributeValue::String(s.to_string()));
        assert_eq!(parse_default_value("'it''s'::text"), string("it's"));
        assert_eq!(parse_default_value("'a::b'::text"), string("a::b"));
        assert_eq!(
            parse_default_value("'o''k'::character varying"),
            string("o'k")
        );
        assert_eq!(parse_default_value("''''"), string("'"));
        assert_eq!(parse_default_value("''::text"), string(""));
        assert_eq!(
            parse_default_value("'-1'::integer"),
            Some(AttributeValue::Int(-1))
        );
        assert_eq!(
            parse_default_value("'-1.5'::double precision"),
            Some(AttributeValue::Float(-1.5))
        );
        assert_eq!(
            parse_default_value("'-3.25'::numeric(10,2)"),
            Some(AttributeValue::Float(-3.25))
        );
        // A string that looks like a number stays a string.
        assert_eq!(parse_default_value("'42'::text"), string("42"));
    }

    /// A `::` is a cast only when a type name is all that follows it.
    #[test]
    fn test_parse_default_value_keeps_the_tail_after_a_cast() {
        assert_eq!(
            parse_default_value("'a'::text || 'b'"),
            Some(AttributeValue::String("'a'::text || 'b'".to_string()))
        );
        assert_eq!(
            parse_default_value("0::numeric + 1"),
            Some(AttributeValue::String("0::numeric + 1".to_string()))
        );
        assert_eq!(
            parse_default_value("7::smallint"),
            Some(AttributeValue::Int(7))
        );
    }

    #[test]
    fn test_parse_default_value_with_cast() {
        if let Some(AttributeValue::String(s)) = parse_default_value("'active'::status_type") {
            assert_eq!(s.as_str(), "active");
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_config_should_include_table() {
        let config = IntrospectionConfig::default();
        assert!(config.should_include_table("users"));
        assert!(!config.should_include_table("_prax_migrations"));
        // The table adoption renames a legacy tracking table to.
        assert!(!config.should_include_table("_prax_migrations_legacy"));
        // The table the V1 upgrade renames a V1 table to.
        assert!(!config.should_include_table("_prax_migrations_v1_backup"));
        let config = IntrospectionConfig::default().exclude_table("old_tracking");
        assert!(!config.should_include_table("old_tracking"));
        assert!(!config.should_include_table("_prax_migrations"));
    }

    #[test]
    fn test_config_include_specific_tables() {
        let config = IntrospectionConfig::new().include_tables(vec!["users".to_string()]);
        assert!(config.should_include_table("users"));
        assert!(!config.should_include_table("posts"));
    }

    #[test]
    fn test_sql_type_mapping() {
        let builder = SchemaBuilder::new(IntrospectionConfig::default());

        let ft = builder.sql_type_to_prax("int4", "integer").unwrap();
        assert!(matches!(ft, FieldType::Scalar(ScalarType::Int)));

        let ft = builder.sql_type_to_prax("text", "text").unwrap();
        assert!(matches!(ft, FieldType::Scalar(ScalarType::String)));

        let ft = builder.sql_type_to_prax("bool", "boolean").unwrap();
        assert!(matches!(ft, FieldType::Scalar(ScalarType::Boolean)));

        let ft = builder
            .sql_type_to_prax("timestamptz", "timestamp with time zone")
            .unwrap();
        assert!(matches!(ft, FieldType::Scalar(ScalarType::DateTime)));

        let ft = builder.sql_type_to_prax("uuid", "uuid").unwrap();
        assert!(matches!(ft, FieldType::Scalar(ScalarType::Uuid)));
    }

    fn table(name: &str, table_type: &str) -> TableInfo {
        TableInfo {
            name: name.to_string(),
            schema: "public".to_string(),
            table_type: table_type.to_string(),
            comment: None,
        }
    }

    fn column(name: &str, udt_name: &str, data_type: &str, is_nullable: bool) -> ColumnInfo {
        ColumnInfo {
            name: name.to_string(),
            data_type: data_type.to_string(),
            udt_name: udt_name.to_string(),
            character_maximum_length: None,
            numeric_precision: None,
            numeric_scale: None,
            datetime_precision: None,
            is_nullable,
            column_default: None,
            generated: None,
            ordinal_position: 0,
            comment: None,
        }
    }

    fn primary_key(table_name: &str, columns: &[&str]) -> ConstraintInfo {
        ConstraintInfo {
            name: format!("{table_name}_pkey"),
            constraint_type: "PRIMARY KEY".to_string(),
            table_name: table_name.to_string(),
            columns: columns.iter().map(|c| c.to_string()).collect(),
            referenced_table: None,
            referenced_columns: None,
            on_delete: None,
            on_update: None,
            deferrability: Default::default(),
        }
    }

    #[test]
    fn test_field_name_for_column_keeps_valid_names() {
        assert_eq!(field_name_for_column("id"), "id");
        assert_eq!(field_name_for_column("user_name"), "user_name");
        assert_eq!(field_name_for_column("created_at2"), "created_at2");
    }

    #[test]
    fn test_field_name_for_column_sanitizes_invalid_names() {
        assert_eq!(field_name_for_column("userName"), "user_name");
        assert_eq!(field_name_for_column("UserName"), "user_name");
        assert_eq!(field_name_for_column("user-name"), "user_name");
        assert_eq!(field_name_for_column("user name"), "user_name");
        assert_eq!(field_name_for_column("2fa_code"), "col_2fa_code");
        assert_eq!(field_name_for_column("ID"), "id");
        assert_eq!(field_name_for_column("_leading"), "leading");
    }

    /// Tables whose names make one model name each get a model: the one
    /// named so exactly keeps it, the other is suffixed past any name
    /// another table already makes (`OrderLine2` here), with a warning.
    #[test]
    fn colliding_model_names_are_suffixed_not_dropped() {
        let result = SchemaBuilder::new(IntrospectionConfig::default())
            .with_tables(vec![
                table("order_line", "BASE TABLE"),
                table("OrderLine", "BASE TABLE"),
                table("OrderLine2", "BASE TABLE"),
            ])
            .build()
            .unwrap();
        let mapped = |model: &str| {
            result
                .schema
                .get_model(model)
                .map(|m| m.table_name().to_string())
        };
        assert_eq!(result.schema.models.len(), 3);
        assert_eq!(mapped("OrderLine").as_deref(), Some("OrderLine"));
        assert_eq!(mapped("OrderLine2").as_deref(), Some("OrderLine2"));
        assert_eq!(mapped("OrderLine3").as_deref(), Some("order_line"));
        assert!(
            result.warnings.iter().any(|w| w.contains(
                "tables \"OrderLine\" and \"order_line\" both make model name OrderLine: table \
                 \"order_line\" is model OrderLine3"
            )),
            "{:?}",
            result.warnings
        );
    }

    #[test]
    fn test_build_model_emits_index_and_relation_attributes() {
        let builder = SchemaBuilder::new(IntrospectionConfig::default())
            .with_tables(vec![
                table("users", "BASE TABLE"),
                table("posts", "BASE TABLE"),
            ])
            .with_columns("users", vec![column("id", "int8", "bigint", false)])
            .with_columns(
                "posts",
                vec![
                    column("id", "int8", "bigint", false),
                    column("author_id", "int8", "bigint", false),
                    column("title", "text", "text", false),
                ],
            )
            .with_constraints("users", vec![primary_key("users", &["id"])])
            .with_constraints(
                "posts",
                vec![
                    primary_key("posts", &["id"]),
                    ConstraintInfo {
                        name: "posts_author_id_fkey".to_string(),
                        constraint_type: "FOREIGN KEY".to_string(),
                        table_name: "posts".to_string(),
                        columns: vec!["author_id".to_string()],
                        referenced_table: Some("users".to_string()),
                        referenced_columns: Some(vec!["id".to_string()]),
                        on_delete: None,
                        on_update: None,
                        deferrability: Default::default(),
                    },
                ],
            )
            .with_indexes(
                "posts",
                vec![
                    IndexInfo {
                        name: "posts_pkey".to_string(),
                        table_name: "posts".to_string(),
                        columns: vec!["id".to_string()],
                        is_unique: true,
                        is_primary: true,
                        index_method: "btree".to_string(),
                        ..Default::default()
                    },
                    IndexInfo {
                        name: "idx_posts_title".to_string(),
                        table_name: "posts".to_string(),
                        columns: vec!["title".to_string()],
                        is_unique: false,
                        is_primary: false,
                        index_method: "btree".to_string(),
                        ..Default::default()
                    },
                    IndexInfo {
                        name: "uq_posts_author_title".to_string(),
                        table_name: "posts".to_string(),
                        columns: vec!["author_id".to_string(), "title".to_string()],
                        is_unique: true,
                        is_primary: false,
                        index_method: "btree".to_string(),
                        ..Default::default()
                    },
                ],
            );

        let result = builder.build().unwrap();
        let post = result.schema.get_model("Posts").expect("Posts model built");

        // @@index([title], map: "idx_posts_title") is emitted; the primary
        // key index is not re-emitted.
        let index_attr = post.get_attribute("index").expect("@@index emitted");
        match index_attr.first_arg() {
            Some(AttributeValue::FieldRefList(cols)) => {
                assert_eq!(cols.as_slice(), ["title"]);
            }
            other => panic!("expected FieldRefList, got {other:?}"),
        }
        assert_eq!(
            index_attr.get_arg("map").and_then(|v| v.as_string()),
            Some("idx_posts_title")
        );

        // The multi-column unique index becomes @@unique([author_id, title]).
        let unique_attr = post.get_attribute("unique").expect("@@unique emitted");
        match unique_attr.first_arg() {
            Some(AttributeValue::FieldRefList(cols)) => {
                assert_eq!(cols.as_slice(), ["author_id", "title"]);
            }
            other => panic!("expected FieldRefList, got {other:?}"),
        }

        // The FK becomes a relation field — verified through the same
        // attribute extraction diff.rs uses when reading @relation back.
        let author = post.get_field("author").expect("relation field emitted");
        assert!(matches!(&author.field_type, FieldType::Model(m) if m.as_str() == "Users"));
        assert_eq!(author.modifier, TypeModifier::Required);
        let rel = author
            .extract_attributes()
            .relation
            .expect("@relation attribute present");
        assert_eq!(rel.fields, ["author_id"]);
        assert_eq!(rel.references, ["id"]);
    }

    /// On PostgreSQL a UNIQUE constraint on one column is a field-level
    /// `@unique` (named with `map:` unless PostgreSQL's inline name), a
    /// unique index that is no constraint's an `@@unique`, and a
    /// multi-column constraint an `@@unique` with `constraint: true`.
    #[test]
    fn test_build_model_marks_unique_constraints() {
        let unique = |name: &str, columns: &[&str], is_constraint: bool| IndexInfo {
            name: name.to_string(),
            table_name: "docs".to_string(),
            columns: columns.iter().map(|c| c.to_string()).collect(),
            is_unique: true,
            is_constraint,
            index_method: "btree".to_string(),
            ..Default::default()
        };
        let builder = SchemaBuilder::new(IntrospectionConfig::default())
            .with_postgres_native_types()
            .with_tables(vec![table("docs", "BASE TABLE")])
            .with_columns(
                "docs",
                vec![
                    column("id", "int8", "bigint", false),
                    column("code", "text", "text", false),
                    column("email", "text", "text", false),
                    column("slug", "text", "text", false),
                ],
            )
            .with_constraints("docs", vec![primary_key("docs", &["id"])])
            .with_indexes(
                "docs",
                vec![
                    unique("docs_code_key", &["code"], true),
                    unique("uq_docs_email", &["email"], true),
                    unique("docs_slug_idx", &["slug"], false),
                    unique("docs_pair", &["email", "slug"], true),
                ],
            );
        let result = builder.build().unwrap();
        let docs = result.schema.get_model("Docs").expect("Docs model built");
        let field_unique = |field: &str| {
            docs.get_field(field)
                .and_then(|f| f.get_attribute("unique"))
                .map(|a| {
                    a.get_arg("map")
                        .and_then(|v| v.as_string())
                        .map(str::to_string)
                })
        };
        assert_eq!(field_unique("code"), Some(None));
        assert_eq!(
            field_unique("email"),
            Some(Some("uq_docs_email".to_string()))
        );
        assert_eq!(field_unique("slug"), None);
        let model_unique = |map: &str| {
            docs.attributes
                .iter()
                .find(|a| {
                    a.name() == "unique"
                        && a.get_arg("map").and_then(|v| v.as_string()) == Some(map)
                })
                .unwrap_or_else(|| panic!("@@unique {map}: {:?}", docs.attributes))
                .clone()
        };
        assert!(
            model_unique("docs_slug_idx")
                .get_arg("constraint")
                .is_none()
        );
        assert!(matches!(
            model_unique("docs_pair").get_arg("constraint"),
            Some(AttributeValue::Boolean(true))
        ));
    }

    /// A deferrable foreign key's relation carries `deferrable:`, as a
    /// schema declares it.
    #[test]
    fn a_deferrable_foreign_key_is_carried_on_its_relation() {
        let mut fk = ConstraintInfo {
            name: "m_org".to_string(),
            constraint_type: "FOREIGN KEY".to_string(),
            table_name: "member".to_string(),
            columns: vec!["org_id".to_string()],
            referenced_table: Some("org".to_string()),
            referenced_columns: Some(vec!["id".to_string()]),
            on_delete: None,
            on_update: None,
            deferrability: crate::diff::Deferrability::Deferred,
        };
        let build = |fk: ConstraintInfo| {
            SchemaBuilder::new(IntrospectionConfig::default())
                .with_tables(vec![
                    table("org", "BASE TABLE"),
                    table("member", "BASE TABLE"),
                ])
                .with_columns("org", vec![column("id", "int4", "integer", false)])
                .with_columns(
                    "member",
                    vec![
                        column("id", "int4", "integer", false),
                        column("org_id", "int4", "integer", false),
                    ],
                )
                .with_constraints("org", vec![primary_key("org", &["id"])])
                .with_constraints("member", vec![primary_key("member", &["id"]), fk])
                .build()
                .unwrap()
                .schema
        };
        let schema = build(fk.clone());
        let relation = schema
            .get_model("Member")
            .and_then(|m| m.get_field("org"))
            .and_then(|f| f.get_attribute("relation"))
            .unwrap()
            .clone();
        assert!(matches!(
            relation.get_arg("deferrable"),
            Some(AttributeValue::Ident(v)) if v.as_str() == "Deferred"
        ));
        fk.deferrability = crate::diff::Deferrability::NotDeferrable;
        let schema = build(fk);
        let relation = schema
            .get_model("Member")
            .and_then(|m| m.get_field("org"))
            .and_then(|f| f.get_attribute("relation"))
            .unwrap()
            .clone();
        assert!(relation.get_arg("deferrable").is_none());
    }

    /// A composite primary key is the model's `@@id` (its fields are not
    /// `@id`, with or without PostgreSQL's native types), and a unique on
    /// one of its columns is that field's `@unique`; a single-column key
    /// stays its field's `@id`, and a unique on it the field's `@unique`.
    #[test]
    fn composite_primary_keys_are_model_ids_and_uniques_their_own() {
        for native in [false, true] {
            let mut builder = SchemaBuilder::new(IntrospectionConfig::default())
                .with_tables(vec![table("t", "BASE TABLE"), table("u", "BASE TABLE")])
                .with_columns(
                    "t",
                    vec![
                        column("a", "int4", "integer", false),
                        column("b", "int4", "integer", false),
                    ],
                )
                .with_columns("u", vec![column("id", "int4", "integer", false)])
                .with_constraints("t", vec![primary_key("t", &["a", "b"])])
                .with_constraints("u", vec![primary_key("u", &["id"])])
                .with_indexes(
                    "t",
                    vec![IndexInfo {
                        name: "t_a_key".to_string(),
                        table_name: "t".to_string(),
                        columns: vec!["a".to_string()],
                        is_unique: true,
                        is_constraint: true,
                        index_method: "btree".to_string(),
                        ..Default::default()
                    }],
                )
                .with_indexes(
                    "u",
                    vec![IndexInfo {
                        name: "uq_u_id".to_string(),
                        table_name: "u".to_string(),
                        columns: vec!["id".to_string()],
                        is_unique: true,
                        is_constraint: true,
                        index_method: "btree".to_string(),
                        ..Default::default()
                    }],
                );
            if native {
                builder = builder.with_postgres_native_types();
            }
            let schema = builder.build().unwrap().schema;
            let t = schema.get_model("T").unwrap();
            assert!(!t.get_field("a").unwrap().has_attribute("id"), "{native}");
            assert!(!t.get_field("b").unwrap().has_attribute("id"), "{native}");
            assert!(
                t.get_field("a").unwrap().has_attribute("unique"),
                "{native}"
            );
            assert!(
                !t.get_field("b").unwrap().has_attribute("unique"),
                "{native}"
            );
            assert_eq!(
                crate::diff::primary_key_columns(t),
                vec!["a".to_string(), "b".to_string()],
                "{native}"
            );
            let u = schema.get_model("U").unwrap();
            let id = u.get_field("id").unwrap();
            assert!(id.has_attribute("id"), "{native}");
            assert_eq!(
                id.get_attribute("unique")
                    .and_then(|a| a.get_arg("map"))
                    .and_then(|v| v.as_string()),
                Some("uq_u_id"),
                "{native}"
            );
            assert_eq!(u.get_attribute("id").is_some(), native);
        }
    }

    /// The warnings about indexes a schema cannot declare come out sorted
    /// by table, then index name, whatever order the tables and indexes
    /// were read in.
    #[test]
    fn unmanaged_index_warnings_are_sorted_by_table_and_name() {
        let index = |name: &str, table: &str| IndexInfo {
            name: name.to_string(),
            table_name: table.to_string(),
            columns: vec!["code".to_string()],
            index_method: "btree".to_string(),
            unsupported: Some("a key that is an expression".into()),
            ..Default::default()
        };
        let mut builder = SchemaBuilder::new(IntrospectionConfig::default())
            .with_tables(vec![table("b", "BASE TABLE"), table("a", "BASE TABLE")]);
        for t in ["b", "a"] {
            builder = builder
                .with_columns(
                    t,
                    vec![
                        column("id", "int8", "bigint", false),
                        column("code", "text", "text", false),
                    ],
                )
                .with_constraints(t, vec![primary_key(t, &["id"])])
                .with_indexes(t, vec![index("z_idx", t), index("m_idx", t)]);
        }
        let warnings = builder.build().unwrap().warnings;
        let order: Vec<(String, String)> = warnings
            .iter()
            .map(|w| {
                let parts: Vec<&str> = w.split('"').collect();
                (parts[3].to_string(), parts[1].to_string())
            })
            .collect();
        let expected: Vec<(String, String)> = [("a", "m_idx"), ("a", "z_idx"), ("b", "m_idx")]
            .into_iter()
            .chain([("b", "z_idx")])
            .map(|(t, i)| (t.to_string(), i.to_string()))
            .collect();
        assert_eq!(order, expected, "{warnings:?}");
    }

    /// An index's method, operator class, predicate, `NULLS NOT DISTINCT`
    /// and storage parameters are emitted as `@@index` / `@@unique`
    /// options; an index of an unknown method is left out with a warning.
    #[test]
    fn test_build_model_emits_index_options() {
        let index = |name: &str, column: &str, method: &str| IndexInfo {
            name: name.to_string(),
            table_name: "docs".to_string(),
            columns: vec![column.to_string()],
            index_method: method.to_string(),
            ..Default::default()
        };
        let builder = SchemaBuilder::new(IntrospectionConfig::default())
            .with_tables(vec![table("docs", "BASE TABLE")])
            .with_columns(
                "docs",
                vec![
                    column("id", "int8", "bigint", false),
                    column("meta", "jsonb", "jsonb", false),
                    column("email", "text", "text", false),
                    column("code", "text", "text", false),
                ],
            )
            .with_constraints("docs", vec![primary_key("docs", &["id"])])
            .with_indexes(
                "docs",
                vec![
                    IndexInfo {
                        default_opclasses: vec!["jsonb_ops".into()],
                        ..index("docs_meta", "meta", "gin")
                    },
                    IndexInfo {
                        opclasses: vec!["vector_cosine_ops".into()],
                        options: vec!["m=16".into(), "fillfactor=90".into()],
                        ..index("docs_emb", "code", "hnsw")
                    },
                    IndexInfo {
                        predicate: Some("(code IS NOT NULL)".into()),
                        is_unique: true,
                        nulls_not_distinct: true,
                        ..index("docs_email", "email", "btree")
                    },
                    index("docs_bloom", "code", "bloom"),
                    IndexInfo {
                        is_unique: true,
                        default_opclasses: vec!["text_ops".into()],
                        ..index("docs_code_key", "code", "btree")
                    },
                    // A column's order, on a single-column unique too; the
                    // default NULLs position of a sort order is left out.
                    IndexInfo {
                        columns: vec!["email".into(), "code".into(), "id".into()],
                        orders: vec![
                            IndexOrder {
                                sort: SortOrder::Desc,
                                nulls: Some(NullsOrder::First),
                            },
                            IndexOrder {
                                sort: SortOrder::Desc,
                                nulls: Some(NullsOrder::Last),
                            },
                            IndexOrder::default(),
                        ],
                        ..index("docs_order", "email", "btree")
                    },
                    IndexInfo {
                        is_unique: true,
                        orders: vec![IndexOrder {
                            sort: SortOrder::Asc,
                            nulls: Some(NullsOrder::First),
                        }],
                        ..index("docs_nulls", "email", "btree")
                    },
                    // `(code, lower(email))`, read as its plain column.
                    IndexInfo {
                        unsupported: Some("a key that is an expression".into()),
                        ..index("docs_code_lower_email", "code", "btree")
                    },
                ],
            );
        let result = builder.build().unwrap();
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("\"docs_bloom\"") && w.contains("`bloom`")),
            "{:?}",
            result.warnings
        );
        let docs = result.schema.get_model("Docs").expect("Docs model built");
        let named = |attr: &prax_schema::ast::Attribute, map: &str| {
            attr.get_arg("map").and_then(|v| v.as_string()) == Some(map)
        };
        let attr = |kind: &str, map: &str| {
            docs.attributes
                .iter()
                .find(|a| a.name() == kind && named(a, map))
                .unwrap_or_else(|| panic!("@@{kind} {map}: {:?}", docs.attributes))
                .clone()
        };
        let meta = attr("index", "docs_meta");
        assert!(
            matches!(meta.get_arg("type"), Some(AttributeValue::Ident(m)) if m.as_str() == "gin")
        );
        assert_eq!(
            meta.get_arg("defaultOps").and_then(|v| v.as_string()),
            Some("jsonb_ops")
        );
        assert!(meta.get_arg("ops").is_none());
        let emb = attr("index", "docs_emb");
        assert_eq!(
            emb.get_arg("ops").and_then(|v| v.as_string()),
            Some("vector_cosine_ops")
        );
        assert!(matches!(emb.get_arg("m"), Some(AttributeValue::Int(16))));
        assert!(emb.get_arg("fillfactor").is_none());
        // A single-column unique with options stays @@unique.
        let email = attr("unique", "docs_email");
        assert_eq!(
            email.get_arg("where").and_then(|v| v.as_string()),
            Some("(code IS NOT NULL)")
        );
        assert!(
            matches!(email.get_arg("nulls"), Some(AttributeValue::Ident(n)) if n.as_str() == "NotDistinct")
        );
        for (kind, name, columns) in [
            (
                "index",
                "docs_order",
                "email(sort: Desc), code(sort: Desc, nulls: Last), id",
            ),
            ("unique", "docs_nulls", "email(nulls: First)"),
        ] {
            let fields = attr(kind, name).first_arg().unwrap().index_fields();
            let shown: Vec<String> = fields.unwrap().iter().map(ToString::to_string).collect();
            assert_eq!(shown.join(", "), columns);
        }
        // One a schema cannot declare is kept, unmanaged and without
        // columns (never as an index on `code`), with a warning naming it.
        for (name, reason) in [
            ("docs_bloom", "`bloom`"),
            ("docs_code_lower_email", "a key that is an expression"),
        ] {
            let kept = attr("index", name);
            assert!(
                matches!(
                    kept.get_arg("unmanaged"),
                    Some(AttributeValue::Boolean(true))
                ),
                "{kept:?}"
            );
            assert!(
                matches!(kept.first_arg(), Some(AttributeValue::FieldRefList(c)) if c.is_empty()),
                "{kept:?}"
            );
            assert!(
                result
                    .warnings
                    .iter()
                    .any(|w| w.contains(&format!("\"{name}\"")) && w.contains(reason)),
                "{:?}",
                result.warnings
            );
        }
        // A plain single-column unique (its operator class the default)
        // stays a field-level @unique.
        assert!(docs.attributes.iter().all(|a| !named(a, "docs_code_key")));
        assert!(
            docs.get_field("code")
                .is_some_and(|f| f.has_attribute("unique")),
            "{:?}",
            docs.get_field("code")
        );
    }

    #[test]
    fn test_build_model_marks_nullable_fk_relation_optional() {
        let builder = SchemaBuilder::new(IntrospectionConfig::default())
            .with_tables(vec![
                table("users", "BASE TABLE"),
                table("posts", "BASE TABLE"),
            ])
            .with_columns("users", vec![column("id", "int8", "bigint", false)])
            .with_columns(
                "posts",
                vec![
                    column("id", "int8", "bigint", false),
                    column("author_id", "int8", "bigint", true),
                ],
            )
            .with_constraints("users", vec![primary_key("users", &["id"])])
            .with_constraints(
                "posts",
                vec![
                    primary_key("posts", &["id"]),
                    ConstraintInfo {
                        name: "posts_author_id_fkey".to_string(),
                        constraint_type: "FOREIGN KEY".to_string(),
                        table_name: "posts".to_string(),
                        columns: vec!["author_id".to_string()],
                        referenced_table: Some("users".to_string()),
                        referenced_columns: Some(vec!["id".to_string()]),
                        on_delete: None,
                        on_update: None,
                        deferrability: Default::default(),
                    },
                ],
            );

        let result = builder.build().unwrap();
        let post = result.schema.get_model("Posts").expect("Posts model built");
        let author = post.get_field("author").expect("relation field emitted");
        assert_eq!(author.modifier, TypeModifier::Optional);
    }

    #[test]
    fn test_build_model_emits_map_for_invalid_column_names() {
        let builder = SchemaBuilder::new(IntrospectionConfig::default())
            .with_tables(vec![table("users", "BASE TABLE")])
            .with_columns(
                "users",
                vec![
                    column("id", "int8", "bigint", false),
                    column("userName", "text", "text", false),
                ],
            )
            .with_constraints("users", vec![primary_key("users", &["id"])]);

        let result = builder.build().unwrap();
        let user = result.schema.get_model("Users").expect("Users model built");

        let field = user.get_field("user_name").expect("sanitized field name");
        assert_eq!(
            field
                .get_attribute("map")
                .and_then(|a| a.first_string_arg()),
            Some("userName"),
            "@map preserves the original column name"
        );

        // Valid column names get no @map.
        let id = user.get_field("id").expect("id field");
        assert!(id.get_attribute("map").is_none());
    }

    #[test]
    fn test_build_emits_views_as_view_ast() {
        let builder = SchemaBuilder::new(IntrospectionConfig::default())
            .with_tables(vec![
                table("users", "BASE TABLE"),
                table("user_stats", "VIEW"),
            ])
            .with_columns("users", vec![column("id", "int8", "bigint", false)])
            .with_columns(
                "user_stats",
                vec![
                    column("user_id", "int8", "bigint", false),
                    column("post_count", "int8", "bigint", false),
                ],
            );

        let result = builder.build().unwrap();

        // Views land in schema.views, not schema.models — see build_view.
        assert!(result.schema.get_model("UserStats").is_none());
        let view = result
            .schema
            .views
            .get("UserStats")
            .expect("view emitted as View AST");
        assert_eq!(view.fields.len(), 2);
    }

    /// PostgreSQL columns of every type the generator emits read back as the
    /// fields that declare them, lists included, and a type prax cannot map
    /// stays in the diff source as `Unsupported`: a schema declaring all of
    /// them diffs empty.
    #[test]
    fn postgres_types_read_back_as_their_declarations() {
        let mut emb = column("emb", "vector", "USER-DEFINED", false);
        emb.character_maximum_length = Some(3);
        let mut vc = column("vcs", "_varchar", "ARRAY", false);
        vc.character_maximum_length = Some(10);
        let builder = SchemaBuilder::new(IntrospectionConfig::default())
            .with_postgres_native_types()
            .with_enums(vec![EnumInfo {
                name: "flag".to_string(),
                values: vec!["a".to_string(), "b".to_string()],
                schema: "public".to_string(),
            }])
            .with_tables(vec![table("docs", "BASE TABLE")])
            .with_columns(
                "docs",
                vec![
                    column("id", "int4", "integer", false),
                    column("span", "interval", "interval", false),
                    column("geo", "geometry", "USER-DEFINED", true),
                    column("spans", "_interval", "ARRAY", true),
                    column("tags", "_text", "ARRAY", false),
                    column("nums", "_int4", "ARRAY", true),
                    vc,
                    column("flags", "_flag", "ARRAY", false),
                    column("ip", "inet", "inet", false),
                    column("net", "cidr", "cidr", false),
                    column("mac", "macaddr", "macaddr", false),
                    column("mac8", "macaddr8", "macaddr8", false),
                    column("doc", "xml", "xml", false),
                    column("amt", "money", "money", false),
                    column("tsv", "tsvector", "tsvector", false),
                    column("ci", "citext", "USER-DEFINED", false),
                    column("js", "json", "json", false),
                    column("jb", "jsonb", "jsonb", false),
                    column("tz", "timetz", "time with time zone", false),
                    column("t", "time", "time without time zone", false),
                    emb,
                ],
            )
            .with_constraints("docs", vec![primary_key("docs", &["id"])]);
        let source = builder.build().unwrap();
        assert!(
            source.skipped_tables.is_empty(),
            "{:?}",
            source.skipped_tables
        );
        let docs = source.schema.get_model("Docs").unwrap();
        assert!(matches!(
            &docs.get_field("span").unwrap().field_type,
            FieldType::Unsupported(t) if t == "interval"
        ));
        assert!(matches!(
            &docs.get_field("spans").unwrap().field_type,
            FieldType::Unsupported(t) if t == "interval[]"
        ));
        let tags = docs.get_field("tags").unwrap();
        assert!(tags.is_list() && !tags.is_optional());
        assert!(matches!(
            tags.field_type,
            FieldType::Scalar(ScalarType::String)
        ));
        assert_eq!(
            docs.get_field("nums").unwrap().modifier,
            TypeModifier::OptionalList
        );
        assert!(matches!(
            &docs.get_field("flags").unwrap().field_type,
            FieldType::Enum(e) if e == "Flag"
        ));

        let target = prax_schema::validate_schema(
            r#"
            datasource db {
                provider = "postgresql"
                extensions = [citext, vector]
            }
            enum Flag {
                a
                b
                @@map("flag")
            }
            model Docs {
                id    Int      @id
                span  String   @db.Interval
                geo   String?  @db.Geometry
                tags  String[]
                nums  Int[]?
                vcs   String[] @db.VarChar(10)
                flags Flag[]
                ip    String   @db.Inet
                net   String   @db.Cidr
                mac   String   @db.MacAddr
                mac8  String   @db.MacAddr8
                doc   String   @db.Xml
                amt   Decimal  @db.Money
                tsv   String   @db.TsVector
                ci    String   @db.Citext
                js    Json     @db.Json
                jb    Json
                tz    DateTime @db.Timetz
                t     DateTime @db.Time
                emb   Vector   @dim(3)
                @@map("docs")
            }
            "#,
        )
        .unwrap();
        let diff = crate::SchemaDiffer::new(target)
            .with_source(source.schema)
            .with_installed_extensions(vec!["citext".into(), "vector".into()])
            .diff()
            .unwrap();
        assert!(diff.is_empty(), "{}", diff.summary());
        assert!(diff.warnings.is_empty(), "{:?}", diff.warnings);
    }

    /// PostgreSQL defaults that are expressions, not literals or a bare
    /// function, are kept whole as `dbgenerated`.
    #[test]
    fn postgres_expression_defaults_are_kept_whole() {
        let db = |expr: &str| {
            Some(AttributeValue::Function(
                "dbgenerated".into(),
                vec![AttributeValue::String(expr.to_string())],
            ))
        };
        for (default, expected) in [
            ("'a'::text || 'b'::text", db("'a'::text || 'b'::text")),
            ("('a'::text || 'b'::text)", db("('a'::text || 'b'::text)")),
            (
                "nextval('my_seq'::regclass)",
                db("nextval('my_seq'::regclass)"),
            ),
            ("lower('X'::text)", db("lower('X'::text)")),
            ("CURRENT_USER", db("CURRENT_USER")),
            ("(0)::numeric + 1", db("(0)::numeric + 1")),
            (
                "'x'::character varying",
                Some(AttributeValue::String("x".to_string())),
            ),
            (
                "'{a,b}'::text[]",
                Some(AttributeValue::String("{a,b}".to_string())),
            ),
            (
                "'a'::\"Flag\"",
                Some(AttributeValue::String("a".to_string())),
            ),
            (
                "(gen_random_uuid())::text",
                Some(AttributeValue::Function("gen_random_uuid".into(), vec![])),
            ),
            (
                "gen_random_uuid()",
                Some(AttributeValue::Function("gen_random_uuid".into(), vec![])),
            ),
            (
                "now()",
                Some(AttributeValue::Function("now".into(), vec![])),
            ),
        ] {
            assert_eq!(parse_postgres_default(default), expected, "{default}");
        }
    }
}
