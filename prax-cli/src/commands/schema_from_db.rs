//! Map a `prax-query` introspection result to a `prax_schema::Schema`.
//!
//! `prax migrate dev`/`diff` need the *current* database structure expressed
//! as a `prax_schema::Schema` so it can be fed to `prax_migrate::SchemaDiffer`
//! as the diff **source**. The database driver (see [`crate::commands::introspect`])
//! produces a [`prax_query::introspection::DatabaseSchema`]; the migration
//! engine's [`prax_migrate::SchemaBuilder`] already knows how to turn its own
//! raw introspection structs (`TableInfo`/`ColumnInfo`/`ConstraintInfo`/
//! `IndexInfo`/`EnumInfo`) into a `Schema`, complete with foreign-key relation
//! synthesis, `@map`, `@@index`/`@@unique`, and primary-key detection — and
//! that output is proven to round-trip cleanly with the differ.
//!
//! This module bridges the two: it translates the query-layer `DatabaseSchema`
//! into the migration engine's introspection structs and runs them through
//! `SchemaBuilder`. Keeping the translation here (rather than in `prax-migrate`)
//! preserves the crate layering — `prax-migrate` depends only on `prax-schema`,
//! while the CLI already depends on both `prax-migrate` and `prax-query`.
//!
//! ## Round-trip fidelity
//!
//! The differ compares fields by name (SQL type, nullability, default),
//! foreign keys by their whole definition (columns, referenced table and
//! columns, actions), and indexes by definition. For a database that
//! already matches its `.prax` schema to diff to *empty* (the "no spurious
//! churn" property), the mapped source must reproduce the same constructs the
//! target schema produces. Two mismatches are inherent to reverse-engineering
//! and documented as limitations rather than papered over:
//!
//! - **Field vs column names.** A `.prax` field `authorId` mapped to column
//!   `author_id` reverse-engineers to a field named `author_id`. Schemas whose
//!   field names differ from their column names will show spurious add/drop
//!   churn; schemas whose field names match their columns (snake_case
//!   throughout) round-trip cleanly.
//! - **Foreign-key constraint names.** The target auto-derives `fk_<table>_<cols>`
//!   unless the relation carries `@relation(map: "...")`. Introspection reports
//!   the *real* database constraint name (and its `ON DELETE`/`ON UPDATE`
//!   actions). A foreign key with the same definition under another name is
//!   renamed to the schema's name; pin the database's name with
//!   `@relation(map: ...)` to keep it.

use prax_migrate::checks::{CheckInfo, check_attribute, unmanaged_check_attribute};
use prax_migrate::introspect::{index_keys_value, unmanaged_index_attribute};
use prax_migrate::{
    ColumnInfo as MigrateColumn, ConstraintInfo, EnumInfo as MigrateEnum,
    IndexInfo as MigrateIndex, IntrospectionConfig, IntrospectionResult, SchemaBuilder,
    TableInfo as MigrateTable, record_column_dependent, record_column_type,
    record_foreign_key_index, record_implicit_default, record_server_version,
    record_unordered_indexes,
};
use prax_query::introspection::{
    ColumnInfo, DatabaseSchema, ForeignKeyInfo, IndexColumn, IndexInfo, NormalizedType,
    ReferentialAction, TableInfo,
};

use prax_schema::ast::IndexOrder;

use crate::error::CliResult;
use std::collections::HashSet;

/// Translate a query-layer [`DatabaseSchema`] into a `prax_schema::Schema`
/// suitable as a diff source, using the migration engine's `SchemaBuilder`.
///
/// `config` controls which tables are included/excluded (e.g. a foreign
/// runner's migration bookkeeping table); pass
/// [`IntrospectionConfig::default`] for the standard exclusions.
pub fn schema_from_database(
    db: &DatabaseSchema,
    config: IntrospectionConfig,
) -> CliResult<IntrospectionResult> {
    let mut result = build_schema(
        db,
        SchemaBuilder::new(config),
        |c| udt_name_for(&c.normalized_type),
        &HashSet::new(),
    )?;
    if let Some(version) = &db.server_version {
        record_server_version(&mut result.schema, version);
    }
    // The types in full, for the fields a schema gives a `@db.*` type.
    for table in &db.tables {
        for column in &table.columns {
            if let Some(sql_type) = &column.column_type {
                record_column_type(
                    &mut result.schema,
                    &table.name,
                    &column.name,
                    sql_type,
                    column.column_options.as_deref(),
                );
            }
            for dependent in &column.dependents {
                record_column_dependent(
                    &mut result.schema,
                    &table.name,
                    &column.name,
                    &dependent.kind,
                    &dependent.name,
                );
            }
            if column.implicit_default {
                record_implicit_default(&mut result.schema, &table.name, &column.name);
            }
        }
        for name in &table.foreign_key_indexes {
            record_foreign_key_index(&mut result.schema, &table.name, name);
        }
        if table.ignores_index_order {
            record_unordered_indexes(&mut result.schema, &table.name);
        }
    }
    Ok(result)
}

/// [`schema_from_database`] for a database introspected from PostgreSQL:
/// column types the field's scalar does not imply (`varchar(n)`,
/// `char(n)`, `numeric(p, s)`, `real`, `smallint`, `timestamp`, a time
/// precision other than 6, ...) become the `@db.*` native types the
/// PostgreSQL generator emits for them, so a schema declaring them diffs
/// empty against the database it created.
pub fn postgres_schema_from_database(
    db: &DatabaseSchema,
    config: IntrospectionConfig,
) -> CliResult<IntrospectionResult> {
    postgres_schema_declaring(db, config, &HashSet::new())
}

/// [`postgres_schema_from_database`] for `migrate dev`, whose schema
/// declares a model for each of the `declared` tables: a table among them
/// without a primary key is kept (a model without `@id`), so the
/// migration adds the key the model declares (and its other changes)
/// instead of creating the table, and keeps the foreign keys into it.
pub fn postgres_schema_declaring(
    db: &DatabaseSchema,
    config: IntrospectionConfig,
    declared: &HashSet<String>,
) -> CliResult<IntrospectionResult> {
    build_schema(
        db,
        SchemaBuilder::new(config).with_postgres_native_types(),
        |c| {
            c.udt_name
                .clone()
                .unwrap_or_else(|| postgres_udt_name_for(&c.normalized_type))
        },
        declared,
    )
}

/// The models and enums `prax db pull` writes for a PostgreSQL database
/// (`--format prax`): the schema `migrate dev` diffs against
/// ([`postgres_schema_from_database`]), written out so that it parses,
/// validates, and diffs empty against the database it came from. Views and
/// `extras` (TimescaleDB's attributes and blocks) are rendered as
/// `prax_query` renders them. Returns the text and the warnings about what
/// could not be read.
///
/// What is written as the differ reads it, so `migrate dev` finds no
/// changes: native types (`@db.VarChar(n)`, `@db.Decimal(p, s)`,
/// `@db.TsVector`, ...), defaults, enum columns (an `enum` block with
/// `@@map` and a `@map` on each value whose name had to change), index and
/// unique names (`map:`), partial indexes (`where:`), index methods and
/// options, foreign key names and actions, and primary key names. Fields
/// are named after their columns (`@map` when a column's name is no valid
/// field name). A few things are written in the schema's own form:
///
/// - `uuid` is `String @db.Uuid`;
/// - pgvector's `vector(n)` is `Vector @dim(n)` (`halfvec`, `sparsevec`
///   likewise);
/// - a type prax cannot map is `Unsupported("type")`, a column migrations
///   leave alone;
/// - a relation to a model that another relation (or the model itself)
///   also targets is named after its foreign key (`@relation("fk_name",
///   ...)`);
/// - an index a schema cannot declare (an expression key, `INCLUDE`
///   columns, ...) is a comment, or, when a foreign key references it, an
///   `@@unique` by its columns under its name (migrations leave it alone).
pub fn render_postgres_pull(
    db: &DatabaseSchema,
    extras: &prax_query::introspection::RenderExtras,
) -> CliResult<(String, Vec<String>)> {
    use prax_schema::ast::{Attribute, AttributeArg, AttributeValue, FieldType, Ident, Span};

    // Objects whose names prax cannot use are written commented out, and
    // everything below works on the database without them.
    let (supported, unsupported) = split_unsupported_names(db);
    let db = &supported;
    let result = postgres_schema_from_database(db, IntrospectionConfig::default())?;
    let mut schema = result.schema;
    let span = Span::new(0, 0);
    camel_case_fields(&mut schema);
    type_index_conditions(&mut schema);
    type_search_columns(&mut schema);
    name_index_keys(&mut schema, db);
    let undeclared = name_check_conditions(&mut schema, db);
    let enums: Vec<prax_schema::ast::Enum> = schema.enums.values().cloned().collect();
    let known = schema.clone();

    let mut comments: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for object in &unsupported {
        if let UnsupportedKind::Column { table } = &object.kind
            && let Some(model) = schema.models.values().find(|m| m.table_name() == table)
        {
            comments
                .entry(model.name().to_string())
                .or_default()
                .extend(object.commented.iter().map(|l| format!("    {l}")));
        }
    }
    let table_names: Vec<(String, String)> = schema
        .models
        .values()
        .map(|m| (m.name().to_string(), m.table_name().to_string()))
        .collect();
    for (model_name, table_name) in &table_names {
        let Some(model) = schema.models.get_mut(model_name.as_str()) else {
            continue;
        };
        let table = db.tables.iter().find(|t| t.name == *table_name);
        let field_of_column = |model: &prax_schema::ast::Model, column: &str| {
            model
                .fields
                .values()
                .find(|f| {
                    !f.is_relation()
                        && f.get_attribute("map")
                            .and_then(|a| a.first_arg())
                            .and_then(|v| v.as_string())
                            .unwrap_or(f.name())
                            == column
                })
                .map(|f| f.name().to_string())
        };

        // The primary key: a single column's is its field's `@id`
        // (`@id(map: ...)` when not `<table>_pkey`); a composite one is
        // `@@id([...])`, with `map:` when not `<table>_pkey`.
        let default_key = format!("{table_name}_pkey");
        if let Some(position) = model.attributes.iter().position(|a| a.is("id")) {
            let mut key = model.attributes.remove(position);
            let mapped = key
                .get_arg("map")
                .and_then(|v| v.as_string())
                .filter(|name| *name != default_key)
                .map(str::to_string);
            let single = model
                .fields
                .values()
                .filter(|f| f.has_attribute("id"))
                .count()
                == 1;
            if single {
                if let Some(name) = mapped {
                    for field in model.fields.values_mut() {
                        if let Some(id) = field.attributes.iter_mut().find(|a| a.is("id")) {
                            id.args.push(AttributeArg::named(
                                Ident::new("map", span),
                                AttributeValue::String(name.clone()),
                                span,
                            ));
                        }
                    }
                }
            } else {
                if mapped.is_none() {
                    key.args
                        .retain(|a| a.name.as_ref().is_none_or(|n| n.as_str() != "map"));
                }
                model.attributes.insert(position, key);
            }
        }

        // An enum column's default is the value's name (`@default(owner)`,
        // `@default([owner, admin])`), not the string the database stores.
        for field in model.fields.values_mut() {
            let FieldType::Enum(enum_name) = &field.field_type else {
                continue;
            };
            let Some(enum_def) = enums.iter().find(|e| e.name() == enum_name.as_str()) else {
                continue;
            };
            let variant = |value: &str| {
                enum_def
                    .variants
                    .iter()
                    .find(|v| v.db_value() == value)
                    .map(|v| AttributeValue::Ident(v.name().into()))
            };
            let list = field.is_list();
            let Some(default) = field.attributes.iter_mut().find(|a| a.is("default")) else {
                continue;
            };
            let Some(AttributeValue::String(stored)) = default.first_arg().cloned() else {
                continue;
            };
            let value = if list {
                postgres_array_elements(&stored)
                    .filter(|_| !has_null_element(&stored))
                    .and_then(|items| items.iter().map(|i| variant(i)).collect::<Option<Vec<_>>>())
                    .map(AttributeValue::Array)
            } else {
                variant(&stored)
            };
            if let Some(value) = value {
                default.args = vec![AttributeArg::positional(value, span)];
            }
        }

        // A serial column is `@auto`: its sequence default is what `@auto`
        // makes, not a default of its own.
        for field in model.fields.values_mut() {
            if field.has_attribute("auto") {
                field.attributes.retain(|a| {
                    !(a.is("default")
                        && matches!(
                            a.first_arg(),
                            Some(AttributeValue::Function(name, args))
                                if name.as_str() == "dbgenerated"
                                    && args.first().and_then(|v| v.as_string())
                                        .is_some_and(|e| e.starts_with("nextval("))
                        ))
                });
            }
        }

        // A list's default is a list, and one that a schema cannot write as
        // a value of the field's type is the database's expression.
        for field in model.fields.values_mut() {
            let column = field
                .get_attribute("map")
                .and_then(|a| a.first_arg())
                .and_then(|v| v.as_string())
                .unwrap_or_else(|| field.name());
            let stored = table
                .and_then(|t| t.columns.iter().find(|c| c.name == column))
                .and_then(|c| c.default.clone());
            let (Some(stored), Some(value)) = (
                stored,
                field
                    .get_attribute("default")
                    .and_then(|a| a.first_arg())
                    .cloned(),
            ) else {
                continue;
            };
            let value = match (&value, &field.field_type) {
                (AttributeValue::String(text), FieldType::Scalar(scalar)) if field.is_list() => {
                    list_default(text, scalar).unwrap_or(value)
                }
                _ => value,
            };
            let has_scale = table
                .and_then(|t| t.columns.iter().find(|c| c.name == column))
                .is_some_and(|c| c.scale.is_some() || !c.db_type.eq_ignore_ascii_case("numeric"));
            let value = if keeps_default(&value, &stored, has_scale)
                && prax_schema::Validator::accepts_default(&value, field, &known)
            {
                value
            } else {
                AttributeValue::Function("dbgenerated".into(), vec![AttributeValue::String(stored)])
            };
            if let Some(default) = field.attributes.iter_mut().find(|a| a.is("default")) {
                default.args = vec![AttributeArg::positional(value, span)];
            }
        }

        // Types written in the schema's own form.
        for field in model.fields.values_mut() {
            let FieldType::Scalar(scalar) = &field.field_type else {
                continue;
            };
            if matches!(scalar, prax_schema::ast::ScalarType::Uuid) {
                field.field_type = FieldType::Scalar(prax_schema::ast::ScalarType::String);
                field
                    .attributes
                    .push(Attribute::simple(Ident::new("db.Uuid", span), span));
            } else if let Some(dim) = scalar.dimension() {
                let plain = prax_schema::ast::ScalarType::from_str(scalar.as_str())
                    .unwrap_or_else(|| scalar.clone());
                field.field_type = FieldType::Scalar(plain);
                field.attributes.push(Attribute::new(
                    Ident::new("dim", span),
                    vec![AttributeArg::positional(
                        AttributeValue::Int(i64::from(dim)),
                        span,
                    )],
                    span,
                ));
            }
        }

        // Indexes a schema cannot declare: a comment, or an `@@unique` by
        // its columns when a foreign key references it.
        let mut notes = Vec::new();
        let mut declared = Vec::new();
        let attributes = std::mem::take(&mut model.attributes);
        for attr in attributes {
            if attr.is("check") && attr.condition().is_none() {
                let name = attr.get_arg("map").and_then(|v| v.as_string());
                notes.push(format!(
                    "    // check constraint \"{}\" has a condition a schema cannot declare: \
                     left out (migrations leave it as it is)",
                    name.unwrap_or_default().replace(['\n', '\r'], " ")
                ));
                continue;
            }
            if !is_unmanaged_index(&attr) {
                model.attributes.push(attr);
                continue;
            }
            let name = attr
                .get_arg("map")
                .and_then(|v| v.as_string())
                .unwrap_or_default()
                .to_string();
            let index = table.and_then(|t| t.indexes.iter().find(|i| i.name == name));
            let reason = undeclarable_reason(index, model.fields.values());
            let referenced = index.is_some_and(|index| {
                let mut key: Vec<&str> = index.columns.iter().map(|c| c.name.as_str()).collect();
                key.sort_unstable();
                index.is_unique
                    && !index.has_expressions
                    && index.filter.is_none()
                    && !key.is_empty()
                    && db.tables.iter().any(|t| {
                        t.foreign_keys.iter().any(|fk| {
                            let mut referenced: Vec<&str> =
                                fk.referenced_columns.iter().map(String::as_str).collect();
                            referenced.sort_unstable();
                            fk.referenced_table == *table_name && referenced == key
                        })
                    })
            });
            let one_line = name.replace(['\n', '\r'], " ");
            let fields: Option<Vec<String>> = index.and_then(|index| {
                index
                    .columns
                    .iter()
                    .map(|c| field_of_column(model, &c.name))
                    .collect()
            });
            match fields.filter(|_| referenced) {
                Some(fields) => {
                    notes.push(format!(
                        "    // index \"{one_line}\" has {reason}, which a schema cannot \
                         declare: declared by its columns, as a foreign key references it; \
                         migrations leave it as it is"
                    ));
                    declared.push(Attribute::new(
                        Ident::new("unique", span),
                        vec![
                            AttributeArg::positional(
                                AttributeValue::FieldRefList(
                                    fields.iter().map(|f| f.as_str().into()).collect(),
                                ),
                                span,
                            ),
                            AttributeArg::named(
                                Ident::new("map", span),
                                AttributeValue::String(name.clone()),
                                span,
                            ),
                        ],
                        span,
                    ));
                }
                None => notes.push(format!(
                    "    // index \"{one_line}\" has {reason}, which a schema cannot declare: \
                     left out (migrations leave it as it is)"
                )),
            }
        }
        model.attributes.extend(declared);
        without_default_opclasses(&mut model.attributes);
        comments
            .entry(model_name.clone())
            .or_default()
            .extend(notes);
    }

    // Relations to a model another relation of the model also targets (or
    // to the model itself) are named after their foreign keys.
    for model in schema.models.values_mut() {
        let own = model.name().to_string();
        let targets: Vec<String> = model
            .fields
            .values()
            .filter(|f| f.is_relation())
            .map(|f| f.field_type.type_name().to_string())
            .collect();
        for field in model.fields.values_mut().filter(|f| f.is_relation()) {
            let target = field.field_type.type_name().to_string();
            if target != own && targets.iter().filter(|t| **t == target).count() < 2 {
                continue;
            }
            let Some(relation) = field.attributes.iter_mut().find(|a| a.is("relation")) else {
                continue;
            };
            let Some(name) = relation
                .get_arg("map")
                .and_then(|v| v.as_string())
                .map(str::to_string)
            else {
                continue;
            };
            relation.args.insert(
                0,
                AttributeArg::positional(AttributeValue::String(name), span),
            );
        }
    }

    // The views, as the schema declares them: each a `view` block named
    // after it (unless that name is taken), its columns typed fields, and
    // a materialized view's indexes; those the extras render are left to
    // them.
    let mut taken: HashSet<String> = schema
        .models
        .keys()
        .chain(schema.enums.keys())
        .map(|n| n.to_string())
        .collect();
    let mut views = String::new();
    for info in &db.views {
        if extras.skip_views.contains(&info.name) {
            continue;
        }
        let base = prax_query::introspection::pascal_case(&info.name);
        let name = std::iter::once(base.clone())
            .chain((1..).map(|n| match n {
                1 => format!("{base}View"),
                n => format!("{base}View{n}"),
            }))
            .find(|candidate| !taken.contains(candidate))
            .unwrap_or(base);
        taken.insert(name.clone());
        let mut view = view_from_database(db, info, &name, true)?;
        without_default_opclasses(&mut view.attributes);
        // Indexes a schema cannot declare: a comment, as a table's.
        let (unmanaged, attributes) = std::mem::take(&mut view.attributes)
            .into_iter()
            .partition(is_unmanaged_index);
        view.attributes = attributes;
        let mut text = String::new();
        crate::commands::format::format_view(&mut text, &view);
        let end = text.rfind('}').unwrap_or(text.len());
        views.push_str(&text[..end]);
        let unmanaged: Vec<prax_schema::ast::Attribute> = unmanaged;
        for attr in &unmanaged {
            let name = attr.get_arg("map").and_then(|v| v.as_string());
            let name = name.unwrap_or_default();
            let index = info.indexes.iter().find(|i| i.name == name);
            views.push_str(&format!(
                "    // index \"{}\" has {}, which a schema cannot declare: left out \
                 (migrations leave it as it is unless they change the view)\n",
                name.replace(['\n', '\r'], " "),
                undeclarable_reason(index, view.fields.values())
            ));
        }
        views.push_str(&text[end..]);
        views.push('\n');
    }

    let mut output = String::new();
    // The header, then the blocks, as `prax_query` writes them.
    let rest = prax_query::introspection::generate_prax_schema_with(
        &DatabaseSchema {
            name: db.name.clone(),
            ..Default::default()
        },
        &prax_query::introspection::RenderExtras {
            model_attributes: std::collections::HashMap::new(),
            extra_blocks: extras.extra_blocks.clone(),
            skip_views: extras.skip_views.clone(),
        },
    );
    let (header, rest) = rest.split_once("\n\n").unwrap_or((rest.as_str(), ""));
    output.push_str(header);
    output.push_str("\n\n");
    for enum_def in schema.enums.values() {
        crate::commands::format::format_enum(&mut output, enum_def);
        output.push('\n');
    }
    for object in &unsupported {
        if !matches!(object.kind, UnsupportedKind::Column { .. }) {
            for line in &object.commented {
                output.push_str(line);
                output.push('\n');
            }
            output.push('\n');
        }
    }
    // Named as an enum is, with `@@map` when that is not its name.
    let mut taken = HashSet::new();
    for sequence in schema.sequences.values() {
        if sequence.attributes.iter().any(|a| a.is("unmanaged")) {
            continue;
        }
        let mut sequence = sequence.clone();
        sequence.attributes.retain(|a| !a.is("kept"));
        let stored = sequence.database_name().to_string();
        let base = prax_query::introspection::pascal_case(&stored);
        let base = if base.is_empty() {
            "V".to_string()
        } else {
            base
        };
        let name = std::iter::once(base.clone())
            .chain((2..).map(|n| format!("{base}{n}")))
            .find(|name| taken.insert(name.clone()))
            .unwrap_or(base);
        if name != stored {
            let map = AttributeArg::positional(AttributeValue::String(stored), span);
            let map = Attribute::new(Ident::new("map", span), vec![map], span);
            sequence.attributes.push(map);
        }
        sequence.name = Ident::new(name, span);
        crate::commands::format::format_sequence(&mut output, &sequence);
        output.push('\n');
    }
    for model in schema.models.values() {
        let mut text = String::new();
        crate::commands::format::format_model(&mut text, model);
        let mut lines: Vec<String> = comments.remove(model.name()).unwrap_or_default();
        if let Some(extra) = extras.model_attributes.get(model.table_name()) {
            lines.extend(extra.iter().cloned());
        }
        if !lines.is_empty()
            && let Some(body) = text.strip_suffix("}\n")
        {
            let mut body = body.to_string();
            if !body.ends_with("\n\n") && !model.attributes.iter().any(|_| true) {
                body.push('\n');
            }
            for line in lines {
                body.push_str(&line);
                body.push('\n');
            }
            body.push_str("}\n");
            text = body;
        }
        output.push_str(&text);
        output.push('\n');
    }
    output.push_str(&views);
    output.push_str(rest);
    let mut warnings = unsupported
        .iter()
        .map(|u| u.warning.clone())
        .collect::<Vec<_>>();
    warnings.extend(result.warnings);
    warnings.extend(undeclared);
    Ok((output, warnings))
}

/// Whether `attr` stands for an index a schema cannot declare.
fn is_unmanaged_index(attr: &prax_schema::ast::Attribute) -> bool {
    attr.is("index")
        && matches!(
            attr.get_arg("unmanaged"),
            Some(prax_schema::ast::AttributeValue::Boolean(true))
        )
}

/// What a schema cannot declare of `index`, whose columns are among
/// `fields`.
fn undeclarable_reason<'a>(
    index: Option<&IndexInfo>,
    fields: impl Iterator<Item = &'a prax_schema::ast::Field>,
) -> String {
    let own = index.and_then(|i| i.unsupported_reason());
    let of_column = || {
        let index = index?;
        fields.filter(|f| !f.is_relation()).find_map(|f| {
            let column = f
                .get_attribute("map")
                .and_then(|a| a.first_arg())
                .and_then(|v| v.as_string())
                .unwrap_or_else(|| f.name());
            match &f.field_type {
                prax_schema::ast::FieldType::Unsupported(name)
                    if index.columns.iter().any(|c| c.name == column) =>
                {
                    Some(format!("a column of type `{name}`"))
                }
                _ => None,
            }
        })
    };
    own.map(str::to_string)
        .or_else(of_column)
        .or_else(|| {
            index
                .filter(|i| i.has_expressions)
                .map(|_| "a key that is an expression".to_string())
        })
        .unwrap_or_else(|| "a definition".to_string())
}

/// `attributes` without the default operator classes of their `@@index`
/// and `@@unique` (`defaultOps:`): an index without `ops:` has them, so a
/// pulled schema need not name them.
fn without_default_opclasses(attributes: &mut [prax_schema::ast::Attribute]) {
    for attr in attributes
        .iter_mut()
        .filter(|a| a.is("index") || a.is("unique"))
    {
        attr.args
            .retain(|a| a.name.as_ref().is_none_or(|n| n.as_str() != "defaultOps"));
    }
}

/// View `info` of database `db` as a schema's `view` named `name`: `@@map`
/// to its database name when that differs, its columns as fields (as a
/// table's become a model's fields; camelCase, with `@map`, when `camel`),
/// `@@materialized`, a materialized view's indexes as `@@index`/`@@unique`
/// (with `map:`), and its definition as `@@sql`.
pub(crate) fn view_from_database(
    db: &DatabaseSchema,
    info: &prax_query::introspection::ViewInfo,
    name: &str,
    camel: bool,
) -> CliResult<prax_schema::ast::View> {
    use prax_schema::ast::{Attribute, AttributeArg, AttributeValue, Ident, Span, View};

    let span = Span::new(0, 0);
    // Its columns and indexes are a table's, read as one (kept without a
    // primary key, as a declared table is).
    let table = TableInfo {
        name: info.name.clone(),
        schema: info.schema.clone(),
        columns: info.columns.clone(),
        indexes: info.indexes.clone(),
        ..Default::default()
    };
    let as_table = DatabaseSchema {
        tables: vec![table],
        enums: db.enums.clone(),
        ..Default::default()
    };
    let declared: HashSet<String> = std::iter::once(info.name.clone()).collect();
    let mut built =
        postgres_schema_declaring(&as_table, IntrospectionConfig::default(), &declared)?.schema;
    if camel {
        camel_case_fields(&mut built);
        type_index_conditions(&mut built);
        name_index_keys(&mut built, &as_table);
    }
    let mut view = View::new(Ident::new(name, span), span);
    let mut indexes = Vec::new();
    if let Some(model) = built.models.values().next() {
        view.fields = model.fields.clone();
        indexes.extend(
            model
                .attributes
                .iter()
                .filter(|a| a.is("index") || a.is("unique"))
                .cloned(),
        );
    }
    if name != info.name {
        view.attributes.push(Attribute::new(
            Ident::new("map", span),
            vec![AttributeArg::positional(
                AttributeValue::String(info.name.clone()),
                span,
            )],
            span,
        ));
    }
    if info.is_materialized {
        view.attributes
            .push(Attribute::simple(Ident::new("materialized", span), span));
        view.attributes.extend(indexes);
    }
    if let Some(sql) = &info.definition {
        view.attributes.push(Attribute::new(
            Ident::new("sql", span),
            vec![AttributeArg::positional(
                AttributeValue::String(sql.clone()),
                span,
            )],
            span,
        ));
    }
    Ok(view)
}

/// Name each field of `schema` in camelCase (`created_at` is `createdAt
/// @map("created_at")`), as `prax db pull` always has and as its
/// TimescaleDB attributes refer to them, and every reference to it with
/// it: `@@id`, `@@index`, `@@unique`, and relations' `fields:` and
/// `references:`. A field keeps its name when the camelCase one is no
/// valid field name or is taken. The columns (and so the diff) do not
/// change.
fn camel_case_fields(schema: &mut prax_schema::ast::Schema) {
    use prax_schema::ast::{Attribute, AttributeArg, AttributeValue, Ident, Span};
    use std::collections::{HashMap, HashSet};

    let span = Span::new(0, 0);
    let valid = |name: &str| {
        let mut chars = name.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    let mut renames: HashMap<String, HashMap<String, String>> = HashMap::new();
    for model in schema.models.values_mut() {
        let mut taken: HashSet<String> = model.fields.keys().map(|k| k.to_string()).collect();
        let mut renamed = HashMap::new();
        let fields = std::mem::take(&mut model.fields);
        for (_, mut field) in fields {
            let mapped = field
                .get_attribute("map")
                .and_then(|a| a.first_arg())
                .and_then(|v| v.as_string())
                .map(str::to_string);
            let source = if field.is_relation() {
                field.name().to_string()
            } else {
                mapped.clone().unwrap_or_else(|| field.name().to_string())
            };
            let camel = prax_query::introspection::camel_case(&source);
            if camel != field.name() && valid(&camel) && !taken.contains(&camel) {
                taken.remove(field.name());
                taken.insert(camel.clone());
                renamed.insert(field.name().to_string(), camel.clone());
                if !field.is_relation() && mapped.is_none() {
                    field.attributes.push(Attribute::new(
                        Ident::new("map", span),
                        vec![AttributeArg::positional(
                            AttributeValue::String(field.name().to_string()),
                            span,
                        )],
                        span,
                    ));
                }
                field.name = Ident::new(camel, span);
            }
            model.fields.insert(field.name.name.clone(), field);
        }
        renames.insert(model.name().to_string(), renamed);
    }

    let rename_list = |value: &mut AttributeValue, names: Option<&HashMap<String, String>>| {
        let Some(names) = names else {
            return;
        };
        match value {
            AttributeValue::FieldRefList(refs) => {
                for r in refs.iter_mut() {
                    if let Some(new) = names.get(r.as_str()) {
                        *r = new.as_str().into();
                    }
                }
            }
            AttributeValue::IndexFieldList(fields) => {
                for field in fields.iter_mut() {
                    if let Some(new) = names.get(field.name.as_str()) {
                        field.name = new.as_str().into();
                    }
                }
            }
            AttributeValue::FieldRef(r) => {
                if let Some(new) = names.get(r.as_str()) {
                    *r = new.as_str().into();
                }
            }
            // A condition; `@@check(isActive)` is only a name.
            AttributeValue::Expr(expr) => {
                expr.rename(&|name| names.get(name).cloned());
            }
            AttributeValue::Ident(r) => {
                if let Some(new) = names.get(r.as_str()) {
                    *r = new.as_str().into();
                }
            }
            _ => {}
        }
    };
    for model in schema.models.values_mut() {
        let own = renames.get(model.name());
        for attr in &mut model.attributes {
            if let Some(first) = attr.args.first_mut().filter(|a| a.name.is_none()) {
                rename_list(&mut first.value, own);
            }
        }
        for field in model.fields.values_mut().filter(|f| f.is_relation()) {
            let target = renames.get(field.field_type.type_name());
            for attr in field.attributes.iter_mut().filter(|a| a.is("relation")) {
                for arg in &mut attr.args {
                    match arg.name.as_ref().map(|n| n.as_str()) {
                        Some("fields") => rename_list(&mut arg.value, own),
                        Some("references") => rename_list(&mut arg.value, target),
                        _ => {}
                    }
                }
            }
        }
    }
}

/// Write each `@@check` with the names the fields have now: one may be an
/// enum value's, which was none before. Returns a warning for each that a
/// schema can then no longer declare.
fn name_check_conditions(schema: &mut prax_schema::Schema, db: &DatabaseSchema) -> Vec<String> {
    let mut warnings = Vec::new();
    let whole = schema.clone();
    for (key, model) in &mut schema.models {
        let Some(table) = db.tables.iter().find(|t| t.name == model.table_name()) else {
            continue;
        };
        let checks = map_checks(&table.check_constraints);
        let table = model.table_name().to_string();
        for attr in model.attributes.iter_mut().filter(|a| a.is("check")) {
            let name = attr.get_arg("map").and_then(|v| v.as_string());
            if let Some(check) = checks.iter().find(|c| Some(c.name.as_str()) == name) {
                let declared = check_attribute(check, &whole.models[key], &whole);
                if declared.is_none() && attr.condition().is_some() {
                    warnings.push(format!(
                        "check constraint \"{}\" on \"{table}\" has a condition a prax schema \
                         cannot declare: migrations leave it as it is",
                        check.name
                    ));
                }
                *attr = declared.unwrap_or_else(|| unmanaged_check_attribute(check));
            }
        }
    }
    warnings
}

/// Write the keys of each index with an expression with the names the fields
/// have now. One a schema can then no longer declare is unmanaged.
fn name_index_keys(schema: &mut prax_schema::Schema, db: &DatabaseSchema) {
    let whole = schema.clone();
    for (key, model) in &mut schema.models {
        let Some(table) = db.tables.iter().find(|t| t.name == model.table_name()) else {
            continue;
        };
        let indexes = map_indexes(&table.indexes, &table.name);
        for attr in &mut model.attributes {
            if !matches!(
                attr.first_arg(),
                Some(prax_schema::ast::AttributeValue::IndexKeyList(_))
            ) {
                continue;
            }
            let name = attr.get_arg("map").and_then(|v| v.as_string());
            let Some(index) = indexes.iter().find(|i| Some(i.name.as_str()) == name) else {
                continue;
            };
            match index_keys_value(index, &whole.models[key], &whole) {
                Some(keys) => attr.args[0].value = keys,
                None => *attr = unmanaged_index_attribute(&index.name),
            }
        }
    }
}

/// Write each search column of `schema` with its fields and weights.
fn type_search_columns(schema: &mut prax_schema::Schema) {
    use prax_schema::ast::{AttributeValue, FieldType, ScalarType, SearchVector};

    for model in schema.models.values_mut() {
        let whole = model.clone();
        // A text column's field.
        let field_of = |column: &str| {
            let is_it = |f: &&prax_schema::ast::Field| {
                let map = f.get_attribute("map").and_then(|a| a.first_arg());
                map.and_then(|v| v.as_string()).unwrap_or_else(|| f.name()) == column
                    && matches!(f.field_type, FieldType::Scalar(ScalarType::String))
                    && !f.is_list()
                    && !f.is_generated()
            };
            whole
                .fields
                .values()
                .find(is_it)
                .map(|f| f.name.name.clone())
        };
        for field in model.fields.values_mut() {
            let is_search = field.has_attribute("db.TsVector");
            for attr in field.attributes.iter_mut().filter(|a| a.is("generated")) {
                let Some(arg) = attr.args.first_mut().filter(|_| is_search) else {
                    continue;
                };
                let sql = arg.value.as_string().unwrap_or_default();
                if let Some(vector) = SearchVector::from_sql(sql, field_of) {
                    arg.value = AttributeValue::SearchVector(vector);
                }
            }
        }
    }
}

/// Write each index's `where:` as an expression, where one says it; the
/// others stay SQL.
fn type_index_conditions(schema: &mut prax_schema::Schema) {
    let whole = schema.clone();
    for (key, model) in &mut schema.models {
        let indexes = model.attributes.iter_mut();
        for attr in indexes.filter(|a| a.is("index") || a.is("unique")) {
            for arg in &mut attr.args {
                if arg.name.as_ref().is_some_and(|n| n.as_str() == "where")
                    && let Some(sql) = arg.value.as_string()
                    && let Some(typed) =
                        prax_migrate::checks::declared_condition(sql, &whole.models[key], &whole)
                {
                    arg.value = typed;
                }
            }
        }
    }
}

/// Array literal `text`, the default of a list of `scalar`s, as a list of
/// values. `None` unless they are the ones stored, digit for digit.
fn list_default(
    text: &str,
    scalar: &prax_schema::ast::ScalarType,
) -> Option<prax_schema::ast::AttributeValue> {
    use prax_schema::ast::{AttributeValue, ScalarType};

    // An element that is NULL, not the text.
    if has_null_element(text) {
        return None;
    }
    let same =
        |value: AttributeValue, printed: String, item: &str| (printed == item).then_some(value);
    let items = postgres_array_elements(text)?;
    let items = items.iter().map(|item| match scalar {
        ScalarType::Int | ScalarType::BigInt => {
            let value: i64 = item.parse().ok()?;
            same(AttributeValue::Int(value), value.to_string(), item)
        }
        ScalarType::Float | ScalarType::Decimal => {
            let value: f64 = item.parse().ok()?;
            same(AttributeValue::Float(value), value.to_string(), item)
        }
        ScalarType::Boolean => match item.as_str() {
            "t" => Some(AttributeValue::Boolean(true)),
            "f" => Some(AttributeValue::Boolean(false)),
            _ => None,
        },
        _ => Some(AttributeValue::String(item.clone())),
    });
    Some(AttributeValue::Array(items.collect::<Option<_>>()?))
}

/// Whether array literal `text` has an element that is NULL, not the text
/// (`"NULL"`).
fn has_null_element(text: &str) -> bool {
    let inner = text.strip_prefix('{').and_then(|t| t.strip_suffix('}'));
    let is_null = |item: &str| item.eq_ignore_ascii_case("null");
    inner.is_some_and(|inner| inner.split(',').any(is_null))
}

/// Whether `value`, read from the default `stored` as PostgreSQL prints it,
/// is all of it: no cast that cuts or rounds it (`'abc'::varchar(2)`), and
/// a number with each of its digits. Zeros at its end count only for a
/// column without a scale.
fn keeps_default(value: &prax_schema::ast::AttributeValue, stored: &str, has_scale: bool) -> bool {
    use prax_schema::ast::AttributeValue;

    if matches!(value, AttributeValue::Function(name, _) if name == "dbgenerated") {
        return true;
    }
    // After the literal, which can have `::` in it.
    let after = stored.rfind('\'').map_or(0, |end| end + 1);
    let cast = stored[after..].split_once("::").map(|(_, cast)| cast);
    if cast.is_some_and(|cast| cast.contains('(')) {
        return false;
    }
    let read = match value {
        AttributeValue::Int(value) => value.to_string(),
        AttributeValue::Float(value) => value.to_string(),
        _ => return true,
    };
    let number = stored.split("::").next().unwrap_or_default();
    let number = number.trim_matches(|c| matches!(c, '(' | ')' | '\''));
    let shortest = |number: &str| match number.split_once('.') {
        Some(_) if has_scale => {
            let number = number.trim_end_matches('0');
            number.trim_end_matches('.').to_string()
        }
        _ => number.to_string(),
    };
    shortest(number) == shortest(&read)
}

/// The elements of a PostgreSQL array literal (`{a,"b c"}`), unquoted;
/// `None` when `text` is not one, or nests.
fn postgres_array_elements(text: &str) -> Option<Vec<String>> {
    let inner = text.strip_prefix('{')?.strip_suffix('}')?;
    let mut items = Vec::new();
    if inner.is_empty() {
        return Some(items);
    }
    let mut chars = inner.chars().peekable();
    loop {
        let mut item = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            loop {
                match chars.next()? {
                    '\\' => item.push(chars.next()?),
                    '"' => break,
                    c => item.push(c),
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == ',' {
                    break;
                }
                if c == '{' || c == '"' {
                    return None;
                }
                item.push(c);
                chars.next();
            }
        }
        items.push(item);
        match chars.next() {
            None => return Some(items),
            Some(',') => {}
            Some(_) => return None,
        }
    }
}

/// Whether `name` can name a table, column or enum in a `.prax` schema:
/// `prax validate` refuses a mapped name with characters other than ASCII
/// letters, digits, `_` and `.` (the query layer splices names into SQL).
fn is_supported_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

/// What kind of object [`split_unsupported_names`] left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnsupportedKind {
    /// A table.
    Table,
    /// A column of a supported table.
    Column {
        /// Its table.
        table: String,
    },
    /// An enum type.
    Enum,
}

/// A table, column or enum prax leaves alone because its name (or the name
/// of what it depends on) is no supported name, or (a table) because it has
/// no primary key.
#[derive(Debug, Clone)]
pub(crate) struct UnsupportedObject {
    pub kind: UnsupportedKind,
    /// The warning `db pull` and `migrate dev` print.
    pub warning: String,
    /// `db pull`'s commented-out lines for it (`// ...`).
    pub commented: Vec<String>,
}

/// `db` without the tables, columns and enums whose database names prax
/// cannot use ([`is_supported_name`]), and without the tables that have no
/// primary key (a model needs an `@id`), with what was left out. A table
/// whose primary key has such a column, a column of such an enum, and the
/// foreign keys, indexes, unique and check constraints that use a left-out
/// column or table are left out with it. Neither `db pull` (which writes
/// them commented out) nor `migrate dev` (which never creates, alters or
/// drops them) manages them; each gets a warning.
pub(crate) fn split_unsupported_names(
    db: &DatabaseSchema,
) -> (DatabaseSchema, Vec<UnsupportedObject>) {
    split_unsupported_names_declaring(db, &HashSet::new())
}

/// [`split_unsupported_names`], keeping a table without a primary key
/// when it is one of the `declared` tables (`migrate dev`'s schema
/// declares a model for it, whose `@id` the migration adds).
fn split_unsupported_names_declaring(
    db: &DatabaseSchema,
    declared: &HashSet<String>,
) -> (DatabaseSchema, Vec<UnsupportedObject>) {
    use prax_migrate::timescale::comment_safe;
    use std::collections::HashMap;

    const WHY: &str = "its name holds characters other than letters, digits, `_` and `.`, which \
                       prax does not support";
    const LEFT_ALONE: &str = "it is not in the pulled schema, and migrations never create, \
                              alter or drop it";
    let mut unsupported = Vec::new();
    let mut out = db.clone();

    let removed_enums: HashSet<String> = db
        .enums
        .iter()
        .filter(|e| !is_supported_name(&e.name))
        .map(|e| e.name.clone())
        .collect();
    for e in db.enums.iter().filter(|e| removed_enums.contains(&e.name)) {
        let mut commented = vec![comment_safe(&format!(
            "// prax: unsupported enum \"{}\" ({WHY}); {LEFT_ALONE}.",
            e.name
        ))];
        commented.push(format!("// enum \"{}\" {{", comment_safe(&e.name)));
        for value in &e.values {
            commented.push(format!("//     \"{}\"", comment_safe(value)));
        }
        commented.push("// }".to_string());
        unsupported.push(UnsupportedObject {
            kind: UnsupportedKind::Enum,
            warning: comment_safe(&format!(
                "enum \"{}\" is unsupported: {WHY}; {LEFT_ALONE}",
                e.name
            )),
            commented,
        });
    }
    out.enums.retain(|e| !removed_enums.contains(&e.name));

    let uses_removed_enum = |t: &NormalizedType| {
        let mut t = t;
        while let NormalizedType::Array(inner) = t {
            t = inner;
        }
        matches!(t, NormalizedType::Enum(name) if removed_enums.contains(name))
    };

    // Columns left out per kept table; tables left out.
    let mut removed_columns: HashMap<String, HashSet<String>> = HashMap::new();
    let mut removed_tables: HashSet<String> = HashSet::new();
    for table in &db.tables {
        let columns: HashSet<String> = table
            .columns
            .iter()
            .filter(|c| !is_supported_name(&c.name) || uses_removed_enum(&c.normalized_type))
            .map(|c| c.name.clone())
            .collect();
        let key_column = table.primary_key.iter().find(|c| columns.contains(*c));
        let keyless = table.primary_key.is_empty() && !declared.contains(&table.name);
        if !is_supported_name(&table.name) || key_column.is_some() || keyless {
            let why = match key_column {
                _ if !is_supported_name(&table.name) => WHY.to_string(),
                Some(column) => format!(
                    "its primary key column \"{column}\" is unsupported (its name, or its enum's, \
                     holds characters other than letters, digits, `_` and `.`)"
                ),
                None => "it has no primary key, which every prax model needs".to_string(),
            };
            let mut commented = vec![comment_safe(&format!(
                "// prax: unsupported table \"{}\" ({why}); {LEFT_ALONE}.",
                table.name
            ))];
            commented.push(format!("// model \"{}\" {{", comment_safe(&table.name)));
            for column in &table.columns {
                commented.push(format!(
                    "//     \"{}\" {}",
                    comment_safe(&column.name),
                    comment_safe(&column.db_type)
                ));
            }
            commented.push("// }".to_string());
            unsupported.push(UnsupportedObject {
                kind: UnsupportedKind::Table,
                warning: comment_safe(&format!(
                    "table \"{}\" is unsupported: {why}; {LEFT_ALONE}",
                    table.name
                )),
                commented,
            });
            removed_tables.insert(table.name.clone());
            continue;
        }
        for column in table.columns.iter().filter(|c| columns.contains(&c.name)) {
            let why = if is_supported_name(&column.name) {
                "its enum type is unsupported".to_string()
            } else {
                WHY.to_string()
            };
            unsupported.push(UnsupportedObject {
                kind: UnsupportedKind::Column {
                    table: table.name.clone(),
                },
                warning: comment_safe(&format!(
                    "column \"{}\" of table \"{}\" is unsupported: {why}; {LEFT_ALONE}",
                    column.name, table.name
                )),
                commented: vec![comment_safe(&format!(
                    "// prax: unsupported column \"{}\" {} ({why}); {LEFT_ALONE}.",
                    column.name, column.db_type
                ))],
            });
        }
        if !columns.is_empty() {
            removed_columns.insert(table.name.clone(), columns);
        }
    }
    out.tables.retain(|t| !removed_tables.contains(&t.name));

    let empty = HashSet::new();
    let mut dependents = Vec::new();
    for table in &mut out.tables {
        let gone = removed_columns.get(&table.name).unwrap_or(&empty);
        table.columns.retain(|c| !gone.contains(&c.name));
        let name = table.name.clone();
        table.foreign_keys.retain(|fk| {
            let referenced_gone = removed_columns.get(&fk.referenced_table).unwrap_or(&empty);
            let keep = !removed_tables.contains(&fk.referenced_table)
                && !fk.columns.iter().any(|c| gone.contains(c))
                && !fk
                    .referenced_columns
                    .iter()
                    .any(|c| referenced_gone.contains(c));
            if !keep {
                dependents.push(format!("foreign key \"{}\" of table \"{name}\"", fk.name));
            }
            keep
        });
        table.indexes.retain(|index| {
            let keep = !index.columns.iter().any(|c| gone.contains(&c.name))
                && !index
                    .filter
                    .as_deref()
                    .is_some_and(|f| gone.iter().any(|c| f.contains(&format!("\"{c}\""))));
            if !keep {
                dependents.push(format!("index \"{}\" of table \"{name}\"", index.name));
            }
            keep
        });
        table.unique_constraints.retain(|u| {
            let keep = !u.columns.iter().any(|c| gone.contains(c));
            if !keep {
                dependents.push(format!(
                    "unique constraint \"{}\" of table \"{name}\"",
                    u.name
                ));
            }
            keep
        });
        table.check_constraints.retain(|check| {
            let keep = !gone
                .iter()
                .any(|c| check.expression.contains(&format!("\"{c}\"")));
            if !keep {
                dependents.push(format!(
                    "check constraint \"{}\" of table \"{name}\"",
                    check.name
                ));
            }
            keep
        });
    }
    for dependent in dependents {
        unsupported.push(UnsupportedObject {
            kind: UnsupportedKind::Column {
                table: String::new(),
            },
            warning: comment_safe(&format!(
                "{dependent} uses an unsupported table or column; {LEFT_ALONE}"
            )),
            commented: Vec::new(),
        });
    }
    (out, unsupported)
}

fn build_schema(
    db: &DatabaseSchema,
    builder: SchemaBuilder,
    udt_name: fn(&ColumnInfo) -> String,
    declared: &HashSet<String>,
) -> CliResult<IntrospectionResult> {
    // Tables, columns and enums prax cannot name are not part of the
    // schema: never created, altered or dropped, each with a warning.
    let (supported, unsupported) = split_unsupported_names_declaring(db, declared);
    let db = &supported;
    let mut builder = builder.with_tables(map_tables(db));

    for table in &db.tables {
        builder = builder
            .with_columns(&table.name, map_columns(&table.columns, udt_name))
            .with_constraints(&table.name, map_constraints(table))
            .with_indexes(&table.name, map_indexes(&table.indexes, &table.name))
            .with_checks(&table.name, map_checks(&table.check_constraints));
    }

    builder = builder.with_enums(map_enums(db));

    let mut result = builder.build().map_err(|e| {
        crate::error::CliError::Migration(format!(
            "Failed to build schema from database introspection: {e}"
        ))
    })?;
    let mut warnings: Vec<String> = unsupported.into_iter().map(|u| u.warning).collect();
    warnings.append(&mut result.warnings);
    result.warnings = warnings;
    mark_serial_columns(&mut result.schema, db);
    for info in &db.sequences {
        let sequence = sequence_from_database(info, &result.schema);
        result.schema.add_sequence(sequence);
    }
    Ok(result)
}

/// The field of column `column`, `(table, column)`, in `schema`.
fn field_of_column<'a>(
    schema: &'a prax_schema::ast::Schema,
    (table, column): &(String, String),
) -> Option<&'a prax_schema::ast::Field> {
    let model = schema.models.values().find(|m| m.table_name() == table)?;
    model.fields.values().find(|f| {
        let map = f.get_attribute("map").and_then(|a| a.first_arg());
        map.and_then(|v| v.as_string()).unwrap_or_else(|| f.name()) == column
    })
}

/// Make `@auto` each column that is what `serial` makes, and no other whose
/// default uses a sequence: a new database would have a different one.
fn mark_serial_columns(schema: &mut prax_schema::ast::Schema, db: &DatabaseSchema) {
    use prax_schema::ast::{Attribute, Ident, SequenceType, Span};

    // The default is the next value, of a column that `serial` can make.
    let takes_next = |c: &ColumnInfo| {
        let default = c.default.as_deref().unwrap_or_default().trim();
        let name = default.strip_prefix("nextval('");
        let name = name.and_then(|d| d.strip_suffix("'::regclass)"));
        let udt = c.udt_name.as_deref().unwrap_or_default();
        name.is_some_and(|n| !n.contains('\'')) && ["int2", "int4", "int8"].contains(&udt)
    };
    let computed: HashSet<(String, String)> = (db.tables.iter())
        .flat_map(|t| t.columns.iter().map(move |c| (t, c)))
        .filter(|(_, c)| c.default.as_deref().is_some_and(|d| d.contains("nextval(")))
        .filter(|(_, c)| !takes_next(c))
        .map(|(t, c)| (t.name.clone(), c.name.clone()))
        .collect();
    let is_serial = |info: &prax_query::introspection::SequenceInfo| {
        // Its owner, or by its name the one `serial` made it for.
        let of_column = matches!(info.used_by.as_slice(), [column] if {
            let is_own = !computed.contains(column) && match &info.owned_by {
                Some(owner) => owner == column,
                None => info.name == format!("{}_{}_seq", column.0, column.1),
            };
            is_own && field_of_column(schema, column).is_some_and(|f| !f.is_optional())
        });
        let data_type = info.data_type.as_deref().and_then(SequenceType::from_name);
        let highest = data_type.unwrap_or_default().range().1;
        of_column
            && (info.start, info.increment, info.cycle) == (1, 1, false)
            && info.min_value.is_none_or(|min| min == 1)
            && info.max_value.is_none_or(|max| max == highest)
            && info.cache.is_none_or(|cache| cache == 1)
    };
    let (serial, other): (Vec<_>, Vec<_>) = db.sequences.iter().partition(|s| is_serial(s));
    let columns = |sequences: Vec<&prax_query::introspection::SequenceInfo>| {
        let used = sequences.into_iter().flat_map(|s| s.used_by.clone());
        used.collect::<HashSet<(String, String)>>()
    };
    let (serial, other) = (columns(serial), columns(other));
    let span = Span::new(0, 0);
    for model in schema.models.values_mut() {
        let table = model.table_name().to_string();
        for field in model.fields.values_mut() {
            let map = field.get_attribute("map").and_then(|a| a.first_arg());
            let column = map.and_then(|v| v.as_string()).unwrap_or(field.name());
            let key = (table.clone(), column.to_string());
            if other.contains(&key) || computed.contains(&key) {
                field.attributes.retain(|a| !a.is("auto"));
            } else if serial.contains(&key) && !field.has_attribute("auto") {
                let auto = Attribute::simple(Ident::new("auto", span), span);
                field.attributes.insert(0, auto);
            }
        }
    }
}

/// Sequence `info` as the schema declares one. One no default needs is
/// marked `unmanaged`, never pulled or dropped, when it is an `@auto`
/// column's, another column's or one's that the schema does not have. One a
/// default needs is only `kept`, not dropped, in the same cases.
fn sequence_from_database(
    info: &prax_query::introspection::SequenceInfo,
    schema: &prax_schema::ast::Schema,
) -> prax_schema::ast::Sequence {
    use prax_schema::ast::{
        Attribute, AttributeArg, AttributeValue, Ident, Sequence, SequenceOptions, SequenceType,
        Span,
    };

    let span = Span::new(0, 0);
    let mut sequence = Sequence::new(Ident::new(info.name.as_str(), span), span);
    let data_type = info.data_type.as_deref().and_then(SequenceType::from_name);
    let data_type = data_type.unwrap_or_default();
    let (lowest, highest) = data_type.range();
    let options = SequenceOptions {
        data_type,
        start: info.start,
        increment: info.increment,
        min: info.min_value.unwrap_or(lowest),
        max: info.max_value.unwrap_or(highest),
        cache: info.cache.unwrap_or(1),
        cycle: info.cycle,
    };
    sequence.properties = options
        .properties()
        .into_iter()
        .map(|(name, value)| (Ident::new(name, span), value))
        .collect();
    let is_declared = |column: &&(String, String)| {
        field_of_column(schema, column).is_some_and(|f| !f.has_attribute("auto"))
    };
    let declared = info.used_by.iter().filter(is_declared).count();
    if info.owned_by.is_some() || declared < info.used_by.len() {
        let name = if declared == 0 { "unmanaged" } else { "kept" };
        let marker = AttributeArg::positional(AttributeValue::Boolean(true), span);
        let marker = Attribute::new(Ident::new(name, span), vec![marker], span);
        sequence.attributes.push(marker);
    }
    sequence
}

/// Map every discovered table (base tables only; the query layer's `db pull`
/// separates views into `DatabaseSchema::views`, so anything in `tables` is a
/// base table) to the engine's `TableInfo`.
fn map_tables(db: &DatabaseSchema) -> Vec<MigrateTable> {
    db.tables
        .iter()
        .map(|t| MigrateTable {
            name: t.name.clone(),
            schema: t
                .schema
                .clone()
                .or_else(|| db.schema.clone())
                .unwrap_or_else(|| "public".to_string()),
            table_type: "BASE TABLE".to_string(),
            comment: t.comment.clone(),
        })
        .collect()
}

/// Map columns, deriving a canonical `udt_name` from the normalized type so
/// the engine's `sql_type_to_prax` lands on the same `ScalarType` the target
/// schema produces.
fn map_columns(columns: &[ColumnInfo], udt_name: fn(&ColumnInfo) -> String) -> Vec<MigrateColumn> {
    columns
        .iter()
        .enumerate()
        .map(|(i, c)| MigrateColumn {
            name: c.name.clone(),
            data_type: c.db_type.clone(),
            udt_name: udt_name(c),
            character_maximum_length: c.max_length,
            numeric_precision: c.precision,
            numeric_scale: c.scale,
            datetime_precision: c.datetime_precision,
            is_nullable: c.nullable,
            column_default: c.default.clone(),
            generated: c
                .generated
                .as_ref()
                .map(|g| prax_schema::ast::GeneratedAttribute {
                    expression: g.expression.clone(),
                    stored: g.stored,
                }),
            ordinal_position: i as i32,
            comment: c.comment.clone(),
        })
        .collect()
}

/// Derive a PostgreSQL `udt_name`-equivalent for a normalized type.
///
/// The engine's `SchemaBuilder::sql_type_to_prax` matches on `udt_name`
/// first (falling back to `data_type`). Mapping the normalized type to the
/// canonical short udt string it recognizes keeps type resolution robust
/// even when `db_type` carries a display form (e.g. "character varying").
fn udt_name_for(normalized: &NormalizedType) -> String {
    match normalized {
        NormalizedType::Int | NormalizedType::SmallInt => "int4".to_string(),
        NormalizedType::BigInt => "int8".to_string(),
        NormalizedType::Float => "float4".to_string(),
        NormalizedType::Double => "float8".to_string(),
        NormalizedType::Decimal { .. } => "numeric".to_string(),
        NormalizedType::String
        | NormalizedType::Text
        | NormalizedType::VarChar { .. }
        | NormalizedType::Char { .. } => "text".to_string(),
        NormalizedType::Bytes => "bytea".to_string(),
        NormalizedType::Boolean => "bool".to_string(),
        NormalizedType::DateTime | NormalizedType::Timestamp => "timestamptz".to_string(),
        NormalizedType::Date => "date".to_string(),
        NormalizedType::Time => "time".to_string(),
        NormalizedType::Json => "jsonb".to_string(),
        NormalizedType::Uuid => "uuid".to_string(),
        // Enum reference: the engine matches the udt_name against known enum
        // names, so the enum type name must be passed through verbatim.
        NormalizedType::Enum(name) => name.clone(),
        // Arrays have no first-class Prax scalar; the engine treats the
        // "ARRAY" data_type as Json. Fall through to db_type so its fallback
        // path applies.
        NormalizedType::Array(_) => "ARRAY".to_string(),
        // An unrecognized type carries the *udt name* the introspector read
        // (e.g. a Postgres enum type `global_role`, which reports
        // `data_type = "USER-DEFINED"` but a real `udt_name`). Pass the udt
        // name — NOT `db_type` — so the engine can resolve it against the
        // introspected enum types. Using `db_type` here would hand the engine
        // the literal `"USER-DEFINED"`, which resolves to nothing and made it
        // skip every enum-bearing table (appearing as spurious new tables in
        // the diff).
        NormalizedType::Unknown(udt) => udt.clone(),
    }
}

/// The PostgreSQL udt name of a normalized PostgreSQL type, for a column
/// read without its real udt name ([`ColumnInfo::udt_name`] is preferred);
/// `SchemaBuilder::with_postgres_native_types` reads native types from it.
fn postgres_udt_name_for(normalized: &NormalizedType) -> String {
    match normalized {
        NormalizedType::SmallInt => "int2".to_string(),
        NormalizedType::Float => "float4".to_string(),
        NormalizedType::Double => "float8".to_string(),
        NormalizedType::VarChar { .. } => "varchar".to_string(),
        NormalizedType::Char { .. } => "bpchar".to_string(),
        NormalizedType::Timestamp => "timestamp".to_string(),
        other => udt_name_for(other),
    }
}

/// Map a table's primary key, foreign keys, and unique constraints to the
/// engine's flat `ConstraintInfo` list. Single-column primary keys become
/// `@id`; multi-column primary keys are carried as one PRIMARY KEY constraint
/// (the engine reads all its columns). Unique constraints and foreign keys are
/// mapped through so they are not re-proposed by the differ.
fn map_constraints(table: &TableInfo) -> Vec<ConstraintInfo> {
    let mut constraints = Vec::new();

    if !table.primary_key.is_empty() {
        constraints.push(ConstraintInfo {
            // The primary key's index carries the constraint's name.
            name: table
                .indexes
                .iter()
                .find(|i| i.is_primary)
                .map_or_else(|| format!("{}_pkey", table.name), |i| i.name.clone()),
            constraint_type: "PRIMARY KEY".to_string(),
            table_name: table.name.clone(),
            columns: table.primary_key.clone(),
            referenced_table: None,
            referenced_columns: None,
            on_delete: None,
            on_update: None,
            deferrability: Default::default(),
        });
    }

    for uc in &table.unique_constraints {
        constraints.push(ConstraintInfo {
            name: uc.name.clone(),
            constraint_type: "UNIQUE".to_string(),
            table_name: table.name.clone(),
            columns: uc.columns.clone(),
            referenced_table: None,
            referenced_columns: None,
            on_delete: None,
            on_update: None,
            deferrability: Default::default(),
        });
    }

    for fk in &table.foreign_keys {
        constraints.push(map_foreign_key(fk, &table.name));
    }

    constraints
}

/// Map CHECK constraints.
fn map_checks(checks: &[prax_query::introspection::CheckConstraint]) -> Vec<CheckInfo> {
    checks
        .iter()
        .map(|check| CheckInfo {
            name: check.name.clone(),
            expression: check.expression.clone(),
        })
        .collect()
}

/// Map a foreign key, translating referential actions to the SQL keyword
/// form the engine expects (`NoAction` collapses to `None` — the SQL default
/// — so it is not rendered redundantly).
fn map_foreign_key(fk: &ForeignKeyInfo, table_name: &str) -> ConstraintInfo {
    ConstraintInfo {
        name: fk.name.clone(),
        constraint_type: "FOREIGN KEY".to_string(),
        table_name: table_name.to_string(),
        columns: fk.columns.clone(),
        referenced_table: Some(fk.referenced_table.clone()),
        referenced_columns: Some(fk.referenced_columns.clone()),
        on_delete: referential_action_sql(fk.on_delete),
        on_update: referential_action_sql(fk.on_update),
        deferrability: prax_migrate::Deferrability::from_flags(
            fk.deferrable,
            fk.initially_deferred,
        ),
    }
}

/// Render a referential action as the SQL keyword the engine stores, or
/// `None` for the default `NO ACTION` (which needs no clause).
fn referential_action_sql(action: ReferentialAction) -> Option<String> {
    match action {
        ReferentialAction::NoAction => None,
        ReferentialAction::Restrict => Some("RESTRICT".to_string()),
        ReferentialAction::Cascade => Some("CASCADE".to_string()),
        ReferentialAction::SetNull => Some("SET NULL".to_string()),
        ReferentialAction::SetDefault => Some("SET DEFAULT".to_string()),
    }
}

/// Map indexes, splitting the query layer's `IndexColumn` into the engine's
/// column names, orders and operator classes.
///
/// Every index reaching this function is carried through verbatim. MySQL's
/// implicit FK-backing indexes (which would otherwise churn the diff against
/// a `.prax` that only declares the relation) are filtered earlier, in the
/// MySQL introspector itself (`commands::introspect::mysql`), since Postgres
/// and MSSQL don't auto-index FK columns and shouldn't have their real
/// `@@index`es dropped.
fn map_indexes(indexes: &[IndexInfo], table_name: &str) -> Vec<MigrateIndex> {
    // Every non-primary index is carried into the diff source verbatim.
    //
    // A previous version dropped non-unique indexes whose columns matched a
    // foreign key, on the theory that an FK implies an index. PostgreSQL does
    // NOT auto-create an index for a foreign key (only the *referenced* side's
    // PK/unique is indexed), so those `<table>_<col>_idx` indexes are real,
    // intentional objects. Dropping them left the source without them, so a
    // schema `@@index` on an FK column looked new and churned an index that
    // already existed. Keep them.
    indexes
        .iter()
        .map(|idx| {
            let (opclasses, default_opclasses) = index_opclasses(&idx.columns);
            MigrateIndex {
                name: idx.name.clone(),
                table_name: table_name.to_string(),
                columns: idx.columns.iter().map(|c| c.name.clone()).collect(),
                expressions: idx.columns.iter().map(|c| c.expression.clone()).collect(),
                orders: index_orders(&idx.columns),
                is_unique: idx.is_unique,
                is_primary: idx.is_primary,
                index_method: idx
                    .index_type
                    .clone()
                    .unwrap_or_else(|| "btree".to_string()),
                opclasses,
                default_opclasses,
                predicate: idx.filter.clone(),
                nulls_not_distinct: idx.nulls_not_distinct,
                options: idx.options.clone(),
                is_constraint: idx.is_constraint,
                unsupported: idx.unsupported_reason().map(str::to_string),
            }
        })
        .collect()
}

/// How each of an index's columns sorts, with its NULLs position only when
/// that is not the default for its sort order; empty when every one is
/// ascending with NULLs last.
fn index_orders(columns: &[IndexColumn]) -> Vec<IndexOrder> {
    use prax_query::introspection::{NullsOrder, SortOrder};

    let orders: Vec<IndexOrder> = columns
        .iter()
        .map(|c| {
            IndexOrder {
                sort: match c.order {
                    SortOrder::Asc => prax_schema::ast::SortOrder::Asc,
                    SortOrder::Desc => prax_schema::ast::SortOrder::Desc,
                },
                nulls: Some(match c.nulls {
                    NullsOrder::First => prax_schema::ast::NullsOrder::First,
                    NullsOrder::Last => prax_schema::ast::NullsOrder::Last,
                }),
            }
            .normalized()
        })
        .collect();
    if orders.iter().all(IndexOrder::is_default) {
        Vec::new()
    } else {
        orders
    }
}

/// An index's operator classes as `(opclasses, default_opclasses)`: when
/// any column's is not its type's default, every column's (one, when they
/// are all the same) as `opclasses`; else the defaults, the same way, as
/// `default_opclasses`. Columns without a known operator class (other
/// backends) yield neither.
fn index_opclasses(columns: &[IndexColumn]) -> (Vec<String>, Vec<String>) {
    let named: Vec<(&str, bool)> = columns
        .iter()
        .filter_map(|c| c.opclass.as_deref().map(|o| (o, c.opclass_is_default)))
        .collect();
    if named.len() != columns.len() || named.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let names: Vec<String> = if named.iter().all(|(n, _)| *n == named[0].0) {
        vec![named[0].0.to_string()]
    } else {
        named.iter().map(|(n, _)| (*n).to_string()).collect()
    };
    if named.iter().any(|(_, default)| !default) {
        (names, Vec::new())
    } else {
        (Vec::new(), names)
    }
}

/// Map enum types, carrying the schema-qualified name through.
fn map_enums(db: &DatabaseSchema) -> Vec<MigrateEnum> {
    db.enums
        .iter()
        .map(|e| MigrateEnum {
            name: e.name.clone(),
            values: e.values.clone(),
            // "public" is only a meaningful default for PostgreSQL, whose
            // introspector always populates `db.schema` before this runs.
            // MySQL has no schema-namespace concept and never sets one, so
            // falling all the way through to a hardcoded "public" here would
            // mislabel it; leave it empty rather than claim a schema that
            // doesn't exist.
            schema: e
                .schema
                .clone()
                .or_else(|| db.schema.clone())
                .unwrap_or_default(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_query::introspection::{EnumInfo, IndexColumn, UniqueConstraint};
    use prax_schema::ast::{FieldType, ScalarType, TypeModifier};

    #[test]
    fn postgres_array_literals_split_into_elements() {
        assert_eq!(postgres_array_elements("{}"), Some(vec![]));
        assert_eq!(
            postgres_array_elements(r#"{owner,"read only","a\"b"}"#),
            Some(vec![
                "owner".to_string(),
                "read only".to_string(),
                "a\"b".to_string()
            ])
        );
        assert_eq!(postgres_array_elements("{{a},{b}}"), None);
        assert_eq!(postgres_array_elements("owner"), None);
    }

    /// A string attribute value with a quote or a backslash, and a whole
    /// float, are written so the schema reads them back as they were.
    #[test]
    fn written_attribute_values_read_back() {
        let schema = prax_schema::parse_schema(
            "model T {\n  id Int @id\n  s String @default(\"a\\\"b\\\\c\")\n  \
             f Float @default(1.0)\n}\n",
        )
        .unwrap();
        let mut text = String::new();
        crate::commands::format::format_model(&mut text, &schema.models["T"]);
        let again = prax_schema::parse_schema(&text).unwrap();
        let default = |field: &str| {
            again.models["T"].fields[field]
                .get_attribute("default")
                .and_then(|a| a.first_arg())
                .cloned()
        };
        assert_eq!(
            default("s"),
            Some(prax_schema::ast::AttributeValue::String("a\"b\\c".into())),
            "{text}"
        );
        assert_eq!(
            default("f"),
            Some(prax_schema::ast::AttributeValue::Float(1.0)),
            "{text}"
        );
    }

    fn column(name: &str, normalized: NormalizedType, nullable: bool) -> ColumnInfo {
        ColumnInfo {
            name: name.to_string(),
            db_type: "".to_string(),
            normalized_type: normalized,
            nullable,
            ..Default::default()
        }
    }

    /// `prax_query::introspection::sanitize_identifier`/`sanitize_variants`
    /// are duplicated in `prax_migrate::introspect` (that crate depends only
    /// on `prax-schema`, not on `prax-query`) so `db pull`'s written schema
    /// and `migrate dev`'s diff source apply the identical transform to a
    /// MySQL enum's raw values. This crate depends on both, so it's the one
    /// place that can assert the two copies haven't drifted apart.
    #[test]
    fn sanitize_identifier_matches_between_prax_query_and_prax_migrate() {
        for raw in ["active", "in-progress", "1", "", "it's ok", "日本語"] {
            assert_eq!(
                prax_query::introspection::sanitize_identifier(raw),
                prax_migrate::introspect::sanitize_identifier(raw),
                "sanitize_identifier({raw:?}) diverged between prax-query and prax-migrate"
            );
        }
    }

    #[test]
    fn sanitize_variants_matches_between_prax_query_and_prax_migrate() {
        let raw = vec![
            "in-progress".to_string(),
            "in_progress".to_string(),
            "done".to_string(),
        ];
        assert_eq!(
            prax_query::introspection::sanitize_variants(&raw),
            prax_migrate::introspect::sanitize_variants(&raw),
        );
    }

    /// `prax_query::introspection::pascal_case` and
    /// `prax_migrate::introspect::to_pascal_case` are two more copies of the
    /// same transform, duplicated for the same crate-layering reason as
    /// `sanitize_identifier`/`sanitize_variants` above — they must derive
    /// the same name for the same raw input, or `db pull`'s written schema
    /// and `migrate dev`'s diff source disagree on an enum/model's name and
    /// churn every run.
    #[test]
    fn pascal_case_matches_between_prax_query_and_prax_migrate() {
        for raw in [
            "users_status",
            "role",
            "FooBar",
            "a__b",
            "1099-forms",
            "",
            "Order Line",
            "order-state",
            "_x",
        ] {
            assert_eq!(
                prax_query::introspection::pascal_case(raw),
                prax_migrate::introspect::to_pascal_case(raw),
                "pascal_case({raw:?}) diverged between prax-query and prax-migrate"
            );
        }
    }

    #[test]
    fn udt_name_maps_normalized_types_to_recognized_short_names() {
        assert_eq!(udt_name_for(&NormalizedType::Int), "int4");
        assert_eq!(udt_name_for(&NormalizedType::BigInt), "int8");
        assert_eq!(udt_name_for(&NormalizedType::Boolean), "bool");
        assert_eq!(udt_name_for(&NormalizedType::DateTime), "timestamptz");
        assert_eq!(udt_name_for(&NormalizedType::Uuid), "uuid");
        assert_eq!(udt_name_for(&NormalizedType::Json), "jsonb");
        assert_eq!(
            udt_name_for(&NormalizedType::VarChar { length: Some(255) }),
            "text"
        );
        assert_eq!(
            udt_name_for(&NormalizedType::Enum("Role".to_string())),
            "Role"
        );
        // Unknown falls back to the raw db_type so the engine's data_type path applies.
        assert_eq!(
            udt_name_for(&NormalizedType::Unknown("geography".to_string())),
            "geography"
        );
    }

    #[test]
    fn referential_actions_map_to_sql_keywords() {
        assert_eq!(referential_action_sql(ReferentialAction::NoAction), None);
        assert_eq!(
            referential_action_sql(ReferentialAction::Cascade),
            Some("CASCADE".to_string())
        );
        assert_eq!(
            referential_action_sql(ReferentialAction::SetNull),
            Some("SET NULL".to_string())
        );
    }

    #[test]
    fn maps_a_simple_table_to_a_model_with_columns_and_pk() {
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![TableInfo {
                name: "users".to_string(),
                schema: Some("public".to_string()),
                columns: vec![
                    column("id", NormalizedType::BigInt, false),
                    column("email", NormalizedType::Text, false),
                    column("name", NormalizedType::Text, true),
                ],
                primary_key: vec!["id".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        };

        let result = schema_from_database(&db, IntrospectionConfig::default()).unwrap();
        let model = result.schema.get_model("Users").expect("Users model");

        let id = model.get_field("id").expect("id field");
        assert!(id.has_attribute("id"));
        assert!(matches!(
            &id.field_type,
            FieldType::Scalar(ScalarType::BigInt)
        ));

        let email = model.get_field("email").expect("email field");
        assert_eq!(email.modifier, TypeModifier::Required);
        assert!(matches!(
            &email.field_type,
            FieldType::Scalar(ScalarType::String)
        ));

        let name = model.get_field("name").expect("name field");
        assert_eq!(name.modifier, TypeModifier::Optional);
    }

    #[test]
    fn maps_foreign_keys_to_relation_fields() {
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![
                TableInfo {
                    name: "users".to_string(),
                    columns: vec![column("id", NormalizedType::BigInt, false)],
                    primary_key: vec!["id".to_string()],
                    ..Default::default()
                },
                TableInfo {
                    name: "posts".to_string(),
                    columns: vec![
                        column("id", NormalizedType::BigInt, false),
                        column("author_id", NormalizedType::BigInt, false),
                    ],
                    primary_key: vec!["id".to_string()],
                    foreign_keys: vec![ForeignKeyInfo {
                        name: "posts_author_id_fkey".to_string(),
                        columns: vec!["author_id".to_string()],
                        referenced_table: "users".to_string(),
                        referenced_schema: None,
                        referenced_columns: vec!["id".to_string()],
                        on_delete: ReferentialAction::Cascade,
                        on_update: ReferentialAction::NoAction,
                        deferrable: false,
                        initially_deferred: false,
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let result = schema_from_database(&db, IntrospectionConfig::default()).unwrap();
        let posts = result.schema.get_model("Posts").expect("Posts model");
        let author = posts.get_field("author").expect("relation field");
        let rel = author
            .extract_attributes()
            .relation
            .expect("@relation present");
        assert_eq!(rel.fields, ["author_id"]);
        assert_eq!(rel.references, ["id"]);
    }

    #[test]
    fn maps_enums_and_enum_typed_columns() {
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![TableInfo {
                name: "users".to_string(),
                columns: vec![
                    column("id", NormalizedType::BigInt, false),
                    column("role", NormalizedType::Enum("role".to_string()), false),
                ],
                primary_key: vec!["id".to_string()],
                ..Default::default()
            }],
            enums: vec![EnumInfo {
                name: "role".to_string(),
                schema: Some("public".to_string()),
                values: vec!["ADMIN".to_string(), "USER".to_string()],
            }],
            ..Default::default()
        };

        let result = schema_from_database(&db, IntrospectionConfig::default()).unwrap();
        let role_enum = result.schema.get_enum("Role").expect("Role enum");
        // `@@map` must pin the real Postgres type name, or generated SQL
        // (CREATE/ALTER/DROP TYPE) targets the nonexistent "Role" instead of
        // the real "role" type.
        assert_eq!(role_enum.database_name(), "role");
        let users = result.schema.get_model("Users").expect("Users model");
        let role = users.get_field("role").expect("role field");
        assert!(matches!(&role.field_type, FieldType::Enum(_)));
    }

    /// A mixed-case Postgres enum (`CREATE TYPE "Role"`, as `prax init`'s
    /// example schema creates) resolves its columns: the udt name the
    /// introspector reads goes through `normalize_type` with its case kept,
    /// and matches the introspected enum `Role`.
    #[test]
    fn mixed_case_postgres_enum_columns_resolve() {
        let normalized = prax_query::introspection::normalize_type(
            prax_query::sql::DatabaseType::PostgreSQL,
            "Role",
            None,
            None,
            None,
        );
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![TableInfo {
                name: "users".to_string(),
                columns: vec![
                    column("id", NormalizedType::BigInt, false),
                    column("role", normalized, false),
                ],
                primary_key: vec!["id".to_string()],
                ..Default::default()
            }],
            enums: vec![EnumInfo {
                name: "Role".to_string(),
                schema: Some("public".to_string()),
                values: vec!["ADMIN".to_string(), "USER".to_string()],
            }],
            ..Default::default()
        };

        let result = schema_from_database(&db, IntrospectionConfig::default()).unwrap();
        let role_enum = result.schema.get_enum("Role").expect("Role enum");
        assert_eq!(role_enum.database_name(), "Role");
        let users = result.schema.get_model("Users").expect("Users model");
        let role = users.get_field("role").expect("role column kept");
        assert!(
            matches!(&role.field_type, FieldType::Enum(name) if name.as_str() == "Role"),
            "{:?}",
            role.field_type
        );
    }

    #[test]
    fn enum_variant_needing_sanitization_pins_its_real_value_with_map() {
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: None,
            tables: vec![TableInfo {
                name: "tasks".to_string(),
                columns: vec![column(
                    "status",
                    NormalizedType::Enum("tasks_status".to_string()),
                    false,
                )],
                ..Default::default()
            }],
            enums: vec![EnumInfo {
                name: "tasks_status".to_string(),
                schema: None,
                // MySQL enum values are unrestricted text; "in-progress"
                // isn't a legal `.prax` identifier and gets sanitized to
                // `in_progress` — `db_value()` must still resolve to the
                // real value, or generated SQL never matches what's
                // actually stored in the database.
                values: vec!["in-progress".to_string(), "done".to_string()],
            }],
            ..Default::default()
        };

        let result = schema_from_database(&db, IntrospectionConfig::default()).unwrap();
        let status_enum = result.schema.get_enum("TasksStatus").expect("enum");
        let in_progress = status_enum
            .get_variant("in_progress")
            .expect("sanitized variant");
        assert_eq!(in_progress.db_value(), "in-progress");
        let done = status_enum
            .get_variant("done")
            .expect("unsanitized variant");
        assert_eq!(done.db_value(), "done");
    }

    #[test]
    fn generated_schema_with_quotes_in_enum_values_parses_back_losslessly() {
        // `generate_prax_schema` (`db pull`'s text writer) and `build_enum`
        // (the diff source's AST builder) must agree: values containing
        // `"`/`\` are backslash-escaped on write and unescaped on parse, so
        // a `db pull` → re-read round-trip preserves the real value instead
        // of silently mangling it.
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: None,
            tables: vec![TableInfo {
                name: "tasks".to_string(),
                columns: vec![column(
                    "status",
                    NormalizedType::Enum("task_status".to_string()),
                    false,
                )],
                ..Default::default()
            }],
            enums: vec![prax_query::introspection::EnumInfo {
                name: "task_status".to_string(),
                schema: None,
                values: vec!["say \"hi\"".to_string(), "a\\b".to_string()],
            }],
            ..Default::default()
        };

        let text = prax_query::introspection::generate_prax_schema(&db);
        let parsed = prax_schema::parse_schema(&text).expect("generated schema must parse");
        let status = parsed.get_enum("TaskStatus").expect("enum");
        let values: Vec<&str> = status.variants.iter().map(|v| v.db_value()).collect();
        assert!(
            values.contains(&"say \"hi\""),
            "quote value lost, got: {values:?} from:\n{text}"
        );
        assert!(
            values.contains(&"a\\b"),
            "backslash value lost, got: {values:?} from:\n{text}"
        );
    }

    #[test]
    fn maps_multi_column_unique_index() {
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![TableInfo {
                name: "memberships".to_string(),
                columns: vec![
                    column("team_id", NormalizedType::BigInt, false),
                    column("user_id", NormalizedType::BigInt, false),
                ],
                primary_key: vec!["team_id".to_string(), "user_id".to_string()],
                indexes: vec![IndexInfo {
                    name: "uq_membership".to_string(),
                    columns: vec![
                        IndexColumn {
                            name: "team_id".to_string(),
                            ..Default::default()
                        },
                        IndexColumn {
                            name: "user_id".to_string(),
                            ..Default::default()
                        },
                    ],
                    is_unique: true,
                    is_primary: false,
                    index_type: Some("btree".to_string()),
                    filter: None,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };

        let result = schema_from_database(&db, IntrospectionConfig::default()).unwrap();
        let model = result
            .schema
            .get_model("Memberships")
            .expect("Memberships model");
        // Composite PK -> the model's @@id; neither field is @id.
        assert!(!model.get_field("team_id").unwrap().has_attribute("id"));
        assert!(!model.get_field("user_id").unwrap().has_attribute("id"));
        assert!(model.get_attribute("id").is_some());
        // Multi-column unique index -> @@unique.
        assert!(model.get_attribute("unique").is_some());
    }

    #[test]
    fn excluded_tables_are_skipped() {
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![TableInfo {
                name: "_prax_migrations".to_string(),
                columns: vec![column("id", NormalizedType::BigInt, false)],
                primary_key: vec!["id".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        };

        let result = schema_from_database(&db, IntrospectionConfig::default()).unwrap();
        assert!(result.schema.get_model("PraxMigrations").is_none());
        assert!(result.schema.models.is_empty());
    }

    // -- Introspection round-trip (the single most important property) -------
    //
    // A database already at the target schema must diff to *empty* — no
    // spurious churn. This is exercised purely in-memory (no live DB) by
    // constructing a DatabaseSchema that mirrors a `.prax`, mapping it to the
    // diff source, and diffing the parsed `.prax` (target) against it. It
    // doubles as the foreign-history case: the mapped source is derived from
    // real structure, never from prax migration history.

    /// A `.prax` whose field names and constraint names line up with what a
    /// snake_case Postgres database reports, so the round-trip is clean. FK
    /// constraint name is pinned with `@relation(map:)` to match the DB.
    const ROUNDTRIP_PRAX: &str = r#"
        model User {
            id    BigInt @id
            email String @unique

            @@map("users")
        }

        model Post {
            id        BigInt @id
            title     String
            author_id BigInt
            author    User   @relation(fields: [author_id], references: [id], map: "posts_author_id_fkey")

            @@map("posts")
        }
    "#;

    /// The `DatabaseSchema` a Postgres introspection of `ROUNDTRIP_PRAX` would
    /// produce (snake_case columns, real pkey/fkey constraint names).
    fn roundtrip_database() -> DatabaseSchema {
        DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![
                TableInfo {
                    name: "users".to_string(),
                    schema: Some("public".to_string()),
                    columns: vec![
                        column("id", NormalizedType::BigInt, false),
                        column("email", NormalizedType::Text, false),
                    ],
                    primary_key: vec!["id".to_string()],
                    unique_constraints: vec![UniqueConstraint {
                        name: "users_email_key".to_string(),
                        columns: vec!["email".to_string()],
                    }],
                    indexes: vec![IndexInfo {
                        name: "users_email_key".to_string(),
                        columns: vec![IndexColumn {
                            name: "email".to_string(),
                            ..Default::default()
                        }],
                        is_unique: true,
                        is_primary: false,
                        index_type: Some("btree".to_string()),
                        filter: None,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                TableInfo {
                    name: "posts".to_string(),
                    schema: Some("public".to_string()),
                    columns: vec![
                        column("id", NormalizedType::BigInt, false),
                        column("title", NormalizedType::Text, false),
                        column("author_id", NormalizedType::BigInt, false),
                    ],
                    primary_key: vec!["id".to_string()],
                    foreign_keys: vec![ForeignKeyInfo {
                        name: "posts_author_id_fkey".to_string(),
                        columns: vec!["author_id".to_string()],
                        referenced_table: "users".to_string(),
                        referenced_schema: None,
                        referenced_columns: vec!["id".to_string()],
                        on_delete: ReferentialAction::NoAction,
                        on_update: ReferentialAction::NoAction,
                        deferrable: false,
                        initially_deferred: false,
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn introspected_source_matching_target_yields_empty_diff() {
        use prax_migrate::SchemaDiffer;

        let target = prax_schema::parse_schema(ROUNDTRIP_PRAX).unwrap();
        let source = schema_from_database(&roundtrip_database(), IntrospectionConfig::default())
            .unwrap()
            .schema;

        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        assert!(
            diff.is_empty(),
            "expected no spurious churn, got: {}",
            diff.summary()
        );
    }

    #[test]
    fn introspected_source_with_defaults_round_trips_empty() {
        // Columns carrying @default must round-trip to an empty diff: the
        // introspected default expression, parsed by SchemaBuilder, must
        // render to the same ANSI default the target .prax produces.
        use prax_migrate::SchemaDiffer;

        let mut active = column("active", NormalizedType::Boolean, false);
        active.default = Some("true".to_string());
        let mut score = column("score", NormalizedType::Int, false);
        score.default = Some("0".to_string());
        let mut label = column("label", NormalizedType::Text, false);
        label.default = Some("'draft'".to_string());

        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![TableInfo {
                name: "widgets".to_string(),
                schema: Some("public".to_string()),
                columns: vec![
                    column("id", NormalizedType::BigInt, false),
                    active,
                    score,
                    label,
                ],
                primary_key: vec!["id".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        };

        let target = prax_schema::parse_schema(
            r#"
            model Widget {
                id     BigInt  @id
                active Boolean @default(true)
                score  Int     @default(0)
                label  String  @default("draft")
                @@map("widgets")
            }
            "#,
        )
        .unwrap();

        let source = schema_from_database(&db, IntrospectionConfig::default())
            .unwrap()
            .schema;
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        assert!(
            diff.is_empty(),
            "defaulted columns should round-trip clean, got: {}",
            diff.summary()
        );
    }

    /// A column as the PostgreSQL introspector reports it: the udt name and
    /// information_schema's length, precision and scale, normalized the way
    /// `introspect` normalizes them.
    struct PgColumn {
        udt: &'static str,
        max_length: Option<i32>,
        precision: Option<i32>,
        scale: Option<i32>,
        datetime_precision: Option<i32>,
        default: Option<&'static str>,
    }

    fn pg(udt: &'static str) -> PgColumn {
        PgColumn {
            udt,
            max_length: None,
            precision: None,
            scale: None,
            datetime_precision: None,
            default: None,
        }
    }

    impl PgColumn {
        fn len(mut self, n: i32) -> Self {
            self.max_length = Some(n);
            self
        }
        fn num(mut self, precision: i32, scale: i32) -> Self {
            self.precision = Some(precision);
            self.scale = Some(scale);
            self
        }
        fn dt(mut self, p: i32) -> Self {
            self.datetime_precision = Some(p);
            self
        }
        fn default(mut self, d: &'static str) -> Self {
            self.default = Some(d);
            self
        }
        fn info(&self, name: &str) -> ColumnInfo {
            let db_type = if self.udt.starts_with('_') {
                "ARRAY"
            } else {
                self.udt
            };
            ColumnInfo {
                name: name.to_string(),
                db_type: db_type.to_string(),
                udt_name: Some(self.udt.to_string()),
                normalized_type: prax_query::introspection::normalize_type(
                    prax_query::sql::DatabaseType::PostgreSQL,
                    &prax_query::introspection::postgres_column_type(db_type, self.udt),
                    self.max_length,
                    self.precision,
                    self.scale,
                ),
                nullable: false,
                default: self.default.map(str::to_string),
                max_length: self.max_length,
                precision: self.precision,
                scale: self.scale,
                datetime_precision: self.datetime_precision,
                ..Default::default()
            }
        }
    }

    /// Every `@db.*` native type the PostgreSQL generator emits (and the
    /// column PostgreSQL then reports for it), plus defaults PostgreSQL
    /// rewrites (quoted, cast, negative numbers): a target declaring them
    /// against the database it created diffs empty.
    #[test]
    fn postgres_native_types_and_defaults_converge() {
        use prax_migrate::SchemaDiffer;
        let cases: Vec<(&str, PgColumn)> = vec![
            ("String @db.VarChar(40)", pg("varchar").len(40)),
            ("String @db.VarChar", pg("varchar")),
            ("String @db.Char(3)", pg("bpchar").len(3)),
            ("String @db.Char", pg("bpchar").len(1)),
            ("String @db.Text", pg("text")),
            ("String @db.Uuid", pg("uuid")),
            ("String @db.Inet", pg("inet")),
            ("String @db.Cidr", pg("cidr")),
            ("String @db.MacAddr", pg("macaddr")),
            ("String @db.MacAddr8", pg("macaddr8")),
            ("String @db.Xml", pg("xml")),
            ("Decimal @db.Money", pg("money")),
            ("String @db.TsVector", pg("tsvector")),
            ("String @db.Citext", pg("citext")),
            ("DateTime @db.Timetz", pg("timetz").dt(6)),
            ("DateTime @db.Timetz(3)", pg("timetz").dt(3)),
            ("String[]", pg("_text")),
            ("Int[]", pg("_int4")),
            ("BigInt[]", pg("_int8")),
            ("Float[]", pg("_float8")),
            ("Boolean[]", pg("_bool")),
            ("Decimal[]", pg("_numeric")),
            ("DateTime[]", pg("_timestamptz")),
            ("Json[]", pg("_jsonb")),
            ("Json[] @db.Json", pg("_json")),
            ("Uuid[]", pg("_uuid")),
            ("String[] @db.Uuid", pg("_uuid")),
            ("String[] @db.VarChar(10)", pg("_varchar").len(10)),
            ("String[] @db.Inet", pg("_inet")),
            ("Bytes[]", pg("_bytea")),
            ("String[] @default([])", pg("_text").default("'{}'::text[]")),
            (
                "String[] @default([\"a\", \"b c\"])",
                pg("_text").default("'{a,\"b c\"}'::text[]"),
            ),
            (
                "Int[] @default([1, 2])",
                pg("_int4").default("'{1,2}'::integer[]"),
            ),
            // A type prax cannot create, declared with its native type.
            ("String @db.Interval", pg("interval")),
            // Generated defaults, as PostgreSQL reports them.
            (
                "String @default(uuid())",
                pg("text").default("gen_random_uuid()"),
            ),
            (
                "String @db.Uuid @default(uuid())",
                pg("uuid").default("gen_random_uuid()"),
            ),
            ("String @default(cuid())", pg("text")),
            ("String @default(cuid2())", pg("text")),
            ("String @default(ulid())", pg("text")),
            ("String @default(nanoid())", pg("text")),
            (
                "Int @default(autoincrement())",
                pg("int4").default("nextval('items_c_seq'::regclass)"),
            ),
            (
                "Int @default(dbgenerated(\"nextval('my_seq')\"))",
                pg("int4").default("nextval('my_seq'::regclass)"),
            ),
            (
                "String @default(dbgenerated(\"lower('X')\"))",
                pg("text").default("lower('X'::text)"),
            ),
            (
                "String @default(dbgenerated(\"('a' || 'b')\"))",
                pg("text").default("('a'::text || 'b'::text)"),
            ),
            (
                "DateTime @default(now())",
                pg("timestamptz").dt(6).default("now()"),
            ),
            (
                "DateTime @default(now())",
                pg("timestamptz").dt(6).default("CURRENT_TIMESTAMP"),
            ),
            ("Decimal @db.Decimal(10, 2)", pg("numeric").num(10, 2)),
            ("Decimal @db.Decimal(10)", pg("numeric").num(10, 0)),
            ("Decimal @db.Numeric(12, 4)", pg("numeric").num(12, 4)),
            ("Decimal @db.Decimal", pg("numeric")),
            ("Decimal @db.Numeric", pg("numeric")),
            ("Float @db.Real", pg("float4")),
            ("Float @db.DoublePrecision", pg("float8")),
            ("Int @db.SmallInt", pg("int2")),
            ("Int @db.Integer", pg("int4")),
            ("Int @db.Int", pg("int4")),
            ("BigInt @db.BigInt", pg("int8")),
            ("Boolean @db.Boolean", pg("bool")),
            ("Boolean @db.Bool", pg("bool")),
            ("Json @db.Json", pg("json")),
            ("Json @db.JsonB", pg("jsonb")),
            ("Json", pg("jsonb")),
            ("DateTime @db.Date", pg("date").dt(0)),
            ("DateTime @db.Time", pg("time").dt(6)),
            ("DateTime @db.Time(3)", pg("time").dt(3)),
            ("DateTime @db.Timestamp", pg("timestamp").dt(6)),
            ("DateTime @db.Timestamp(6)", pg("timestamp").dt(6)),
            ("DateTime @db.Timestamp(3)", pg("timestamp").dt(3)),
            ("DateTime @db.Timestamptz", pg("timestamptz").dt(6)),
            ("DateTime @db.Timestamptz(3)", pg("timestamptz").dt(3)),
            ("DateTime", pg("timestamptz").dt(6)),
            ("Bytes @db.Bytea", pg("bytea")),
            (
                "String @default(\"it's\")",
                pg("text").default("'it''s'::text"),
            ),
            (
                "String @default(\"a::b\")",
                pg("text").default("'a::b'::text"),
            ),
            (
                "String @db.VarChar(20) @default(\"o'k\")",
                pg("varchar").len(20).default("'o''k'::character varying"),
            ),
            ("Int @default(-1)", pg("int4").default("'-1'::integer")),
            ("BigInt @default(-7)", pg("int8").default("'-7'::bigint")),
            ("Float @default(1.5)", pg("float8").default("1.5")),
            (
                "Float @default(-1.5)",
                pg("float8").default("'-1.5'::double precision"),
            ),
            ("Float @db.Real @default(2.5)", pg("float4").default("2.5")),
            (
                "Decimal @db.Decimal(10, 2) @default(3.25)",
                pg("numeric").num(10, 2).default("3.25"),
            ),
        ];
        for (decl, column) in cases {
            let target = prax_schema::parse_schema(&format!(
                "model Item {{\n    id Int @id\n    c  {decl}\n    @@map(\"items\")\n}}\n"
            ))
            .unwrap_or_else(|e| panic!("{decl}: {e}"));
            let db = DatabaseSchema {
                name: "db".to_string(),
                schema: Some("public".to_string()),
                tables: vec![TableInfo {
                    name: "items".to_string(),
                    schema: Some("public".to_string()),
                    columns: vec![pg("int4").info("id"), column.info("c")],
                    primary_key: vec!["id".to_string()],
                    ..Default::default()
                }],
                ..Default::default()
            };
            let source = postgres_schema_from_database(&db, IntrospectionConfig::default())
                .unwrap()
                .schema;
            let diff = SchemaDiffer::new(target)
                .with_source(source)
                .diff()
                .unwrap();
            assert!(diff.is_empty(), "{decl}: {}\n{diff:#?}", diff.summary());
        }
    }

    /// A column of a type prax cannot map (the reviewer's `interval`, and
    /// PostGIS, ranges, ...) stays in the diff source: a schema that does not
    /// declare it neither adds nor drops it.
    #[test]
    fn unmappable_columns_are_neither_added_nor_dropped() {
        use prax_migrate::SchemaDiffer;
        let target =
            prax_schema::parse_schema("model Item {\n    id Int @id\n    @@map(\"items\")\n}\n")
                .unwrap();
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![TableInfo {
                name: "items".to_string(),
                schema: Some("public".to_string()),
                columns: vec![
                    pg("int4").info("id"),
                    pg("interval").info("span"),
                    pg("point").info("pos"),
                    pg("tstzrange").info("during"),
                    pg("geometry").info("geo"),
                    pg("_interval").info("spans"),
                ],
                primary_key: vec!["id".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let source = postgres_schema_from_database(&db, IntrospectionConfig::default())
            .unwrap()
            .schema;
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        assert!(diff.is_empty(), "{}\n{diff:#?}", diff.summary());
    }

    /// A real change to a native type's parameters is still a change.
    #[test]
    fn postgres_native_type_parameter_changes_are_diffed() {
        use prax_migrate::SchemaDiffer;
        for (decl, column) in [
            ("String @db.VarChar(80)", pg("varchar").len(40)),
            ("Decimal @db.Decimal(12, 2)", pg("numeric").num(10, 2)),
            ("DateTime @db.Timestamp(3)", pg("timestamp").dt(6)),
            ("String @db.Char(2)", pg("bpchar").len(1)),
            ("Float", pg("float4")),
            ("Int", pg("int2")),
            ("Json @db.Json", pg("jsonb")),
            ("Json", pg("json")),
            ("DateTime @db.Time", pg("timetz").dt(6)),
            ("DateTime @db.Timetz", pg("time").dt(6)),
            ("String", pg("_text")),
            ("String[]", pg("text")),
            ("Int[]", pg("_int8")),
            // A removed default.
            ("Float @db.Real", pg("float4").default("2.5")),
            ("String", pg("text").default("lower('X'::text)")),
            ("Int", pg("int4").default("nextval('my_seq'::regclass)")),
        ] {
            let target = prax_schema::parse_schema(&format!(
                "model Item {{\n    id Int @id\n    c  {decl}\n    @@map(\"items\")\n}}\n"
            ))
            .unwrap();
            let db = DatabaseSchema {
                name: "db".to_string(),
                schema: Some("public".to_string()),
                tables: vec![TableInfo {
                    name: "items".to_string(),
                    schema: Some("public".to_string()),
                    columns: vec![pg("int4").info("id"), column.info("c")],
                    primary_key: vec!["id".to_string()],
                    ..Default::default()
                }],
                ..Default::default()
            };
            let source = postgres_schema_from_database(&db, IntrospectionConfig::default())
                .unwrap()
                .schema;
            let diff = SchemaDiffer::new(target)
                .with_source(source)
                .diff()
                .unwrap();
            assert_eq!(diff.alter_models.len(), 1, "{decl}: {}", diff.summary());
            assert_eq!(diff.alter_models[0].alter_fields.len(), 1, "{decl}");
        }
    }

    #[test]
    fn introspected_source_missing_column_yields_only_that_delta() {
        // Foreign-history case: the DB (mapped source) predates a new column;
        // diffing the newer .prax against it must yield exactly one added
        // field and nothing else.
        use prax_migrate::SchemaDiffer;

        let mut db = roundtrip_database();
        // Target gains a `bio` column on users that the DB does not have.
        let target = prax_schema::parse_schema(
            r#"
            model User {
                id    BigInt  @id
                email String  @unique
                bio   String?

                @@map("users")
            }

            model Post {
                id        BigInt @id
                title     String
                author_id BigInt
                author    User   @relation(fields: [author_id], references: [id], map: "posts_author_id_fkey")

                @@map("posts")
            }
            "#,
        )
        .unwrap();
        // Ensure the DB users table lacks `bio`.
        db.tables[0].columns.retain(|c| c.name != "bio");

        let source = schema_from_database(&db, IntrospectionConfig::default())
            .unwrap()
            .schema;
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();

        assert!(diff.create_models.is_empty(), "no new tables expected");
        assert_eq!(diff.alter_models.len(), 1, "exactly one altered model");
        let alter = &diff.alter_models[0];
        assert_eq!(alter.table_name, "users");
        assert_eq!(alter.add_fields.len(), 1);
        assert_eq!(alter.add_fields[0].column_name, "bio");
        assert!(alter.drop_fields.is_empty());
    }

    /// An index's column orders are pulled as `sort:` and `nulls:`, without
    /// the default NULLs position of a sort order, and the pulled schema
    /// diffs empty against the database it came from.
    #[test]
    fn pulled_index_orders_round_trip() {
        use prax_query::introspection::{NullsOrder, RenderExtras, SortOrder};
        let key = |name: &str, order, nulls| IndexColumn {
            name: name.to_string(),
            order,
            nulls,
            opclass: Some("int4_ops".to_string()),
            opclass_is_default: true,
            ..Default::default()
        };
        let index = |name: &str, columns, is_unique| IndexInfo {
            name: name.to_string(),
            columns,
            is_unique,
            index_type: Some("btree".to_string()),
            ..Default::default()
        };
        let (asc, desc) = (SortOrder::Asc, SortOrder::Desc);
        let (first, last) = (NullsOrder::First, NullsOrder::Last);
        let mut partial = index(
            "t_ab",
            vec![key("a_id", asc, last), key("b", desc, first)],
            false,
        );
        partial.filter = Some("(b > 0)".to_string());
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![TableInfo {
                name: "T".to_string(),
                columns: vec![
                    column("id", NormalizedType::Int, false),
                    column("a_id", NormalizedType::Int, false),
                    column("b", NormalizedType::Int, true),
                ],
                primary_key: vec!["id".to_string()],
                indexes: vec![
                    partial,
                    index("t_b_last", vec![key("b", desc, last)], false),
                    index("t_b_first", vec![key("b", asc, first)], true),
                    index("t_plain", vec![key("a_id", asc, last)], false),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        let (pulled, warnings) = crate::commands::introspect::format_postgres_as_prax_with(
            &db,
            &crate::config::Config::default(),
            &[],
            &RenderExtras::default(),
        )
        .unwrap();
        assert_eq!(warnings, Vec::<String>::new());
        for line in [
            "@@index([aId, b(sort: Desc)], map: \"t_ab\", where: b > 0)",
            "@@index([b(sort: Desc, nulls: Last)], map: \"t_b_last\")",
            "@@unique([b(nulls: First)], map: \"t_b_first\")",
            "@@index([aId], map: \"t_plain\")",
        ] {
            assert!(pulled.contains(line), "{line}\n{pulled}");
        }
        let source = postgres_schema_from_database(&db, IntrospectionConfig::default())
            .unwrap()
            .schema;
        let target = prax_schema::validate_schema(&pulled).unwrap();
        let diff = prax_migrate::SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        assert!(diff.is_empty(), "{pulled}\n{}", diff.summary());
    }

    /// Operator classes map to `opclass` when any is not the column type's
    /// default, else to the shared default one.
    #[test]
    fn index_opclasses_split_default_and_explicit() {
        let col = |opclass: Option<&str>, default: bool| IndexColumn {
            name: "c".into(),
            opclass: opclass.map(str::to_string),
            opclass_is_default: default,
            ..Default::default()
        };
        let v = |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
        assert_eq!(
            index_opclasses(&[col(Some("jsonb_ops"), true)]),
            (v(&[]), v(&["jsonb_ops"]))
        );
        assert_eq!(
            index_opclasses(&[col(Some("jsonb_path_ops"), false)]),
            (v(&["jsonb_path_ops"]), v(&[]))
        );
        // Per column: defaults that differ, and a mix (every column named,
        // never a joined "a, b" string).
        assert_eq!(
            index_opclasses(&[col(Some("text_ops"), true), col(Some("int4_ops"), true)]),
            (v(&[]), v(&["text_ops", "int4_ops"]))
        );
        assert_eq!(
            index_opclasses(&[
                col(Some("int4_ops"), true),
                col(Some("gin_trgm_ops"), false)
            ]),
            (v(&["int4_ops", "gin_trgm_ops"]), v(&[]))
        );
        assert_eq!(
            index_opclasses(&[
                col(Some("gin_trgm_ops"), false),
                col(Some("gin_trgm_ops"), false)
            ]),
            (v(&["gin_trgm_ops"]), v(&[]))
        );
        assert_eq!(index_opclasses(&[col(None, true)]), (v(&[]), v(&[])));
    }

    /// Each reason an index cannot be declared reads as one sentence in
    /// the warning `migrate dev` prints about it.
    #[test]
    fn each_unmanaged_index_warning_reads_once() {
        let key = |name: &str| IndexColumn {
            name: name.to_string(),
            ..Default::default()
        };
        let index = |name: &str| IndexInfo {
            name: name.to_string(),
            columns: vec![key("a")],
            index_type: Some("btree".to_string()),
            ..Default::default()
        };
        let mut expression = index("t_expr");
        expression.has_expressions = true;
        expression.columns.clear();
        let mut include = index("t_include");
        include.include = vec!["b".to_string()];
        let mut collated = index("t_collate");
        collated.columns[0].collation = Some("C".to_string());
        let mut stored = index("t_fill");
        stored.options = vec!["fillfactor=70".to_string()];
        let mut bloom = index("t_bloom");
        bloom.index_type = Some("bloom".to_string());
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![TableInfo {
                name: "t".to_string(),
                columns: vec![
                    column("a", NormalizedType::Int, false),
                    column("b", NormalizedType::Int, false),
                ],
                indexes: vec![bloom, collated, expression, stored, include],
                primary_key: vec!["a".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let warnings = postgres_schema_from_database(&db, IntrospectionConfig::default())
            .unwrap()
            .warnings;
        let tail = "which a prax schema cannot declare: migrations leave it as it is";
        assert_eq!(
            warnings,
            vec![
                format!("index \"t_bloom\" on \"t\" has method `bloom`, {tail}"),
                format!(
                    "index \"t_collate\" on \"t\" has a column with a non-default collation, \
                     {tail}"
                ),
                format!("index \"t_expr\" on \"t\" has a key that is an expression, {tail}"),
                format!(
                    "index \"t_fill\" on \"t\" has storage parameters other than `m`, \
                     `ef_construction` and `lists`, {tail}"
                ),
                format!("index \"t_include\" on \"t\" has INCLUDE columns, {tail}"),
            ]
        );
        for warning in &warnings {
            assert_eq!(warning.matches("cannot declare").count(), 1, "{warning}");
        }
    }

    /// `db pull` names a column whose name starts with an acronym
    /// (`HTTPCode`, `URL`) in camelCase as a person would (`httpCode`,
    /// `url`), keeping the column with `@map`; a serial column of a
    /// composite primary key is `@auto` without `@id` (the key is the
    /// model's `@@id`). The pulled schema validates and diffs empty against
    /// the database it came from.
    #[test]
    fn pulled_acronym_columns_and_a_serial_key_part_round_trip() {
        use prax_migrate::SchemaDiffer;
        use prax_query::introspection::RenderExtras;
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![TableInfo {
                name: "hit".to_string(),
                schema: Some("public".to_string()),
                columns: vec![
                    pg("int8")
                        .default("nextval('hit_id_seq'::regclass)")
                        .info("id"),
                    pg("int4").info("part"),
                    pg("int4").info("HTTPCode"),
                    pg("text").info("URL"),
                ],
                primary_key: vec!["id".to_string(), "part".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let (pulled, _) = render_postgres_pull(&db, &RenderExtras::default()).unwrap();
        let flat = pulled.split_whitespace().collect::<Vec<_>>().join(" ");
        for expected in [
            "id BigInt @auto part Int",
            "httpCode Int @map(\"HTTPCode\")",
            "url String @map(\"URL\")",
            "@@id([id, part])",
        ] {
            assert!(flat.contains(expected), "{expected}:\n{pulled}");
        }
        assert!(!flat.contains("hTTP"), "{pulled}");
        let target = prax_schema::validate_schema(&pulled).unwrap();
        let source = postgres_schema_from_database(&db, IntrospectionConfig::default())
            .unwrap()
            .schema;
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        assert!(diff.is_empty(), "{pulled}\n{}", diff.summary());
    }

    /// `db pull` leaves an index's default operator classes out (on a
    /// table's index and a materialized view's alike): `defaultOps:` is
    /// what an index without `ops:` has. A non-default one is written as
    /// `ops:`. The pulled schema still diffs empty against the database.
    #[test]
    fn pulled_indexes_leave_default_operator_classes_out() {
        use prax_migrate::SchemaDiffer;
        use prax_query::introspection::{IndexColumn, IndexInfo, RenderExtras, ViewInfo};
        let column = |name: &str, opclass: &str, default: bool| IndexColumn {
            name: name.to_string(),
            opclass: Some(opclass.to_string()),
            opclass_is_default: default,
            ..Default::default()
        };
        let index = |name: &str, columns: Vec<IndexColumn>, unique: bool| IndexInfo {
            name: name.to_string(),
            columns,
            is_unique: unique,
            index_type: Some("btree".to_string()),
            ..Default::default()
        };
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![TableInfo {
                name: "item".to_string(),
                schema: Some("public".to_string()),
                columns: vec![pg("int4").info("id"), pg("text").info("code")],
                primary_key: vec!["id".to_string()],
                indexes: vec![
                    index(
                        "item_code_idx",
                        vec![column("code", "text_ops", true)],
                        false,
                    ),
                    index(
                        "item_code_pattern_idx",
                        vec![column("code", "text_pattern_ops", false)],
                        false,
                    ),
                ],
                ..Default::default()
            }],
            views: vec![ViewInfo {
                name: "codes".to_string(),
                schema: Some("public".to_string()),
                definition: Some("SELECT id, code FROM item".to_string()),
                is_materialized: true,
                columns: vec![pg("int4").info("id"), pg("text").info("code")],
                indexes: vec![index(
                    "codes_id_key",
                    vec![column("id", "int4_ops", true)],
                    true,
                )],
                ..Default::default()
            }],
            ..Default::default()
        };
        let (pulled, _) = render_postgres_pull(&db, &RenderExtras::default()).unwrap();
        assert!(!pulled.contains("defaultOps"), "{pulled}");
        assert!(pulled.contains("ops: \"text_pattern_ops\""), "{pulled}");
        assert!(pulled.contains("map: \"item_code_idx\""), "{pulled}");
        assert!(pulled.contains("map: \"codes_id_key\""), "{pulled}");
        let target = prax_schema::validate_schema(&pulled).unwrap();
        let mut source = postgres_schema_from_database(&db, IntrospectionConfig::default())
            .unwrap()
            .schema;
        source.add_view(view_from_database(&db, &db.views[0], "codes", false).unwrap());
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        assert!(diff.is_empty(), "{pulled}\n{}", diff.summary());
    }

    /// Tables whose names make one model name (`order_line` and
    /// `"OrderLine"` are both `OrderLine`) each get a model of their own,
    /// the later one suffixed, each with its `@@map`, with a warning; a
    /// relation to the suffixed one names it. The pulled schema validates
    /// and diffs empty against the database.
    #[test]
    fn tables_whose_model_names_collide_each_get_a_model() {
        use prax_query::introspection::{ForeignKeyInfo, RenderExtras};
        let table = |name: &str| TableInfo {
            name: name.to_string(),
            schema: Some("public".to_string()),
            columns: vec![pg("int4").info("id")],
            primary_key: vec!["id".to_string()],
            ..Default::default()
        };
        let mut item = table("item");
        item.columns.push(pg("int4").info("line_id"));
        item.foreign_keys.push(ForeignKeyInfo {
            name: "item_line_id_fkey".to_string(),
            columns: vec!["line_id".to_string()],
            referenced_table: "order_line".to_string(),
            referenced_columns: vec!["id".to_string()],
            ..Default::default()
        });
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![table("order_line"), table("OrderLine"), item],
            ..Default::default()
        };
        let (pulled, warnings) = render_postgres_pull(&db, &RenderExtras::default()).unwrap();
        prax_schema::validate_schema(&pulled).unwrap_or_else(|e| panic!("{e}\n{pulled}"));
        let target = prax_schema::parse_schema(&pulled).unwrap();
        assert_eq!(target.models.len(), 3, "{pulled}");
        assert_eq!(
            target.get_model("OrderLine").map(|m| m.table_name()),
            Some("OrderLine"),
            "{pulled}"
        );
        assert_eq!(
            target.get_model("OrderLine2").map(|m| m.table_name()),
            Some("order_line"),
            "{pulled}"
        );
        assert!(pulled.contains("OrderLine2 @relation("), "{pulled}");
        assert!(
            warnings.iter().any(|w| w.contains(
                "tables \"OrderLine\" and \"order_line\" both make model name OrderLine: \
                 table \"order_line\" is model OrderLine2"
            )),
            "{warnings:?}"
        );
        let target = prax_schema::validate_schema(&pulled).unwrap();
        let source = postgres_schema_from_database(&db, IntrospectionConfig::default())
            .unwrap()
            .schema;
        let diff = prax_migrate::SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        assert!(diff.is_empty(), "{pulled}\n{}", diff.summary());
    }

    /// A table, column or enum whose database name holds characters other
    /// than letters, digits, `_` and `.` is unsupported: `db pull` writes it
    /// commented out with a warning, the pulled schema validates, and
    /// `migrate dev`'s diff source leaves it out (so it is never created,
    /// altered or dropped). A column of such an enum goes with it.
    #[test]
    fn unsupported_names_are_commented_out_and_unmanaged() {
        use prax_query::introspection::RenderExtras;
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![
                TableInfo {
                    name: "Order Line".to_string(),
                    schema: Some("public".to_string()),
                    columns: vec![pg("int4").info("id")],
                    primary_key: vec!["id".to_string()],
                    ..Default::default()
                },
                TableInfo {
                    name: "customer".to_string(),
                    schema: Some("public".to_string()),
                    columns: vec![
                        pg("int4").info("id"),
                        pg("text").info("first name"),
                        column(
                            "state",
                            NormalizedType::Enum("order state".to_string()),
                            false,
                        ),
                    ],
                    primary_key: vec!["id".to_string()],
                    indexes: vec![IndexInfo {
                        name: "customer_first_name_idx".to_string(),
                        columns: vec![IndexColumn {
                            name: "first name".to_string(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            enums: vec![EnumInfo {
                name: "order state".to_string(),
                schema: Some("public".to_string()),
                values: vec!["open".to_string(), "closed".to_string()],
            }],
            ..Default::default()
        };
        let (pulled, warnings) = render_postgres_pull(&db, &RenderExtras::default()).unwrap();
        prax_schema::validate_schema(&pulled).unwrap_or_else(|e| panic!("{e}\n{pulled}"));
        let target = prax_schema::parse_schema(&pulled).unwrap();
        assert_eq!(target.models.len(), 1, "{pulled}");
        assert!(target.enums.is_empty(), "{pulled}");
        let customer = target
            .get_model("Customer")
            .unwrap_or_else(|| panic!("{pulled}"));
        assert_eq!(customer.fields.len(), 1, "{pulled}");
        assert!(
            !customer.attributes.iter().any(|a| a.is("index")),
            "{pulled}"
        );
        for expected in [
            "// prax: unsupported table \"Order Line\"",
            "// model \"Order Line\" {",
            "// prax: unsupported column \"first name\" text",
            "// prax: unsupported column \"state\"",
            "// prax: unsupported enum \"order state\"",
            "// enum \"order state\" {",
        ] {
            assert!(pulled.contains(expected), "{expected}\n{pulled}");
        }
        for expected in [
            "table \"Order Line\" is unsupported",
            "column \"first name\" of table \"customer\" is unsupported",
            "column \"state\" of table \"customer\" is unsupported: its enum type",
            "enum \"order state\" is unsupported",
            "index \"customer_first_name_idx\" of table \"customer\" uses an unsupported",
        ] {
            assert!(
                warnings.iter().any(|w| w.contains(expected)),
                "{expected}\n{warnings:?}"
            );
        }
        // `migrate dev`'s diff source leaves them out too, with the warnings.
        let source = postgres_schema_from_database(&db, IntrospectionConfig::default()).unwrap();
        assert_eq!(source.schema.models.len(), 1);
        assert!(source.schema.enums.is_empty());
        assert_eq!(source.schema.get_model("Customer").unwrap().fields.len(), 1);
        assert!(
            source
                .warnings
                .iter()
                .any(|w| w.contains("table \"Order Line\" is unsupported")),
            "{:?}",
            source.warnings
        );
    }

    /// Columns whose names differ only in case (`"id"` and `"ID"`, `"Name"`
    /// and `"name"`) are each a field of their own: none is dropped, every
    /// clashing one gets a suffixed name and keeps its column with `@map`.
    /// The pulled schema validates and diffs empty against the database.
    #[test]
    fn columns_differing_only_in_case_are_each_pulled() {
        use prax_migrate::SchemaDiffer;
        use prax_query::introspection::RenderExtras;
        let db = DatabaseSchema {
            name: "db".to_string(),
            schema: Some("public".to_string()),
            tables: vec![TableInfo {
                name: "thing".to_string(),
                schema: Some("public".to_string()),
                columns: vec![
                    pg("int4").info("id"),
                    pg("text").info("ID"),
                    pg("text").info("Name"),
                    pg("text").info("name"),
                ],
                primary_key: vec!["id".to_string()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let (pulled, _) = render_postgres_pull(&db, &RenderExtras::default()).unwrap();
        let target =
            prax_schema::validate_schema(&pulled).unwrap_or_else(|e| panic!("{e}\n{pulled}"));
        let model = target.models.values().next().unwrap();
        let mut columns: Vec<String> = model
            .fields
            .values()
            .map(|f| {
                f.get_attribute("map")
                    .and_then(|a| a.first_arg())
                    .and_then(|v| v.as_string())
                    .unwrap_or(f.name())
                    .to_string()
            })
            .collect();
        columns.sort();
        assert_eq!(columns, ["ID", "Name", "id", "name"], "{pulled}");
        let flat = pulled.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("@map(\"ID\")"), "{pulled}");
        let source = postgres_schema_from_database(&db, IntrospectionConfig::default())
            .unwrap()
            .schema;
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        assert!(diff.is_empty(), "{pulled}\n{}", diff.summary());
    }

    /// `db pull` of a database whose foreign key references a unique index
    /// a schema cannot declare as it is (`fillfactor`) writes a schema whose
    /// relation references a unique key: `relation_reference_problems`
    /// finds nothing.
    #[test]
    fn a_pulled_relation_to_an_unmanaged_unique_validates() {
        use prax_query::introspection::generate_prax_schema;
        let mut filled = IndexInfo {
            name: "org_code_fill".to_string(),
            columns: vec![IndexColumn {
                name: "code".to_string(),
                ..Default::default()
            }],
            is_unique: true,
            ..Default::default()
        };
        filled.index_type = Some("btree".to_string());
        filled.options = vec!["fillfactor=70".to_string()];
        let db = DatabaseSchema {
            name: "db".to_string(),
            tables: vec![
                TableInfo {
                    name: "org".to_string(),
                    columns: vec![
                        column("id", NormalizedType::Int, false),
                        column("code", NormalizedType::Int, false),
                    ],
                    primary_key: vec!["id".to_string()],
                    indexes: vec![filled],
                    ..Default::default()
                },
                TableInfo {
                    name: "member".to_string(),
                    columns: vec![
                        column("id", NormalizedType::Int, false),
                        column("org_code", NormalizedType::Int, false),
                    ],
                    primary_key: vec!["id".to_string()],
                    foreign_keys: vec![ForeignKeyInfo {
                        name: "member_code_fk".to_string(),
                        columns: vec!["org_code".to_string()],
                        referenced_table: "org".to_string(),
                        referenced_schema: None,
                        referenced_columns: vec!["code".to_string()],
                        on_delete: ReferentialAction::NoAction,
                        on_update: ReferentialAction::NoAction,
                        deferrable: false,
                        initially_deferred: false,
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let pulled = generate_prax_schema(&db);
        let schema = prax_schema::parse_schema(&pulled).unwrap();
        assert_eq!(
            prax_migrate::relation_reference_problems(&schema),
            Vec::<String>::new(),
            "{pulled}"
        );
    }
}
