//! Database introspection and schema generation.
//!
//! This module provides types for introspecting existing databases and generating
//! Prax schema definitions from the discovered structure.
//!
//! # Database Support
//!
//! | Feature              | PostgreSQL | MySQL | SQLite | MSSQL | MongoDB       |
//! |----------------------|------------|-------|--------|-------|---------------|
//! | Table introspection  | ✅         | ✅    | ✅     | ✅    | ✅ Collection |
//! | Column types         | ✅         | ✅    | ✅     | ✅    | ✅ Inferred   |
//! | Primary keys         | ✅         | ✅    | ✅     | ✅    | ✅ _id        |
//! | Foreign keys         | ✅         | ✅    | ✅     | ✅    | ❌            |
//! | Indexes              | ✅         | ✅    | ✅     | ✅    | ✅            |
//! | Unique constraints   | ✅         | ✅    | ✅     | ✅    | ✅            |
//! | Default values       | ✅         | ✅    | ✅     | ✅    | ❌            |
//! | Enums                | ✅         | ✅    | ❌     | ❌    | ❌            |
//! | Views                | ✅         | ✅    | ✅     | ✅    | ✅            |

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::sql::{DatabaseType, escape_literal};

// ============================================================================
// Introspection Results
// ============================================================================

/// Complete introspection result for a database.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DatabaseSchema {
    /// Database name.
    pub name: String,
    /// Schema/namespace (PostgreSQL, MSSQL).
    pub schema: Option<String>,
    /// Tables discovered.
    pub tables: Vec<TableInfo>,
    /// Views discovered.
    pub views: Vec<ViewInfo>,
    /// Enums discovered.
    pub enums: Vec<EnumInfo>,
    /// Sequences discovered.
    pub sequences: Vec<SequenceInfo>,
    /// The version of a MySQL or MariaDB server, as `SELECT VERSION()` gives
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_version: Option<String>,
}

/// Information about a table.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TableInfo {
    /// Table name.
    pub name: String,
    /// Schema/namespace.
    pub schema: Option<String>,
    /// Table comment/description.
    pub comment: Option<String>,
    /// Columns.
    pub columns: Vec<ColumnInfo>,
    /// Primary key columns.
    pub primary_key: Vec<String>,
    /// Foreign keys.
    pub foreign_keys: Vec<ForeignKeyInfo>,
    /// Indexes.
    pub indexes: Vec<IndexInfo>,
    /// Unique constraints.
    pub unique_constraints: Vec<UniqueConstraint>,
    /// Check constraints.
    pub check_constraints: Vec<CheckConstraint>,
    /// Whether the server takes a `DESC` index column but indexes it
    /// ascending, and reports it so.
    #[serde(default)]
    pub ignores_index_order: bool,
    /// The foreign keys that have an index the server made for them, named
    /// as they are (MySQL): it is not in `indexes`.
    #[serde(default)]
    pub foreign_key_indexes: Vec<String>,
}

/// Information about a column.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ColumnInfo {
    /// Column name.
    pub name: String,
    /// Database-specific type name.
    pub db_type: String,
    /// Normalized type for schema generation.
    pub normalized_type: NormalizedType,
    /// Whether the column is nullable.
    pub nullable: bool,
    /// Default value expression.
    pub default: Option<String>,
    /// Whether this is an auto-increment/serial column.
    pub auto_increment: bool,
    /// Whether this is part of primary key.
    pub is_primary_key: bool,
    /// Whether this column has a unique constraint.
    pub is_unique: bool,
    /// Column comment.
    pub comment: Option<String>,
    /// Character maximum length (for varchar, etc.).
    pub max_length: Option<i32>,
    /// Numeric precision.
    pub precision: Option<i32>,
    /// Numeric scale.
    pub scale: Option<i32>,
    /// Fractional-seconds precision of a time or timestamp column
    /// (PostgreSQL's `information_schema.columns.datetime_precision`).
    #[serde(default)]
    pub datetime_precision: Option<i32>,
    /// The column's type as PostgreSQL names it (`information_schema`'s
    /// `udt_name`: `int4`, `jsonb`, `timetz`, `_text` for a `text[]`,
    /// `citext`, an enum's name), when the introspector read one. It keeps
    /// distinctions [`normalized_type`](Self::normalized_type) drops, such
    /// as `json` and `jsonb`.
    #[serde(default)]
    pub udt_name: Option<String>,
    /// The column's type in full as MySQL, MariaDB or SQL Server spells it
    /// (`varchar(64)`, `decimal(10,2)`; `JSON` for MariaDB's), or as SQLite
    /// declares it, when the introspector read one.
    #[serde(default)]
    pub column_type: Option<String>,
    /// What else MySQL, MariaDB or SQL Server needs to be told to define the
    /// column again as it is (`COLLATE ...`, `COMMENT '...'`; empty for
    /// nothing). `None` when it cannot be, as for a generated column.
    #[serde(default)]
    pub column_options: Option<String>,
    /// What SQL Server refuses to change the column under, and prax cannot
    /// create again from a schema (see [`queries::dependents_query`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependents: Vec<ColumnDependent>,
    /// Whether [`default`](Self::default) is one MySQL or MariaDB gives a
    /// required `TIMESTAMP` declared with none, while
    /// `explicit_defaults_for_timestamp` is off.
    #[serde(default)]
    pub implicit_default: bool,
    /// Enum type name (if applicable).
    pub enum_name: Option<String>,
    /// What generates the column, when the introspector read it.
    #[serde(default)]
    pub generated: Option<GeneratedColumn>,
}

/// What generates a column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedColumn {
    /// Its expression, as the database prints it.
    pub expression: String,
    /// Whether its values are stored, not computed when read.
    pub stored: bool,
}

/// Something of a SQL Server database that depends on a column.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnDependent {
    /// What it is: `index` (one a schema cannot say all of), `statistics`,
    /// `primary key`, `foreign key` (of the column), `referencing foreign
    /// key` (to the column), `check`, or `expression` (a computed column, or
    /// a view or function bound to the table).
    pub kind: String,
    /// Its name.
    pub name: String,
}

/// Normalized type for cross-database compatibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NormalizedType {
    /// Integer types.
    Int,
    BigInt,
    SmallInt,
    /// Floating point.
    Float,
    Double,
    /// Fixed precision.
    Decimal {
        precision: Option<i32>,
        scale: Option<i32>,
    },
    /// String types.
    String,
    Text,
    Char {
        length: Option<i32>,
    },
    VarChar {
        length: Option<i32>,
    },
    /// Binary.
    Bytes,
    /// Boolean.
    Boolean,
    /// Date/time.
    DateTime,
    Date,
    Time,
    Timestamp,
    /// JSON.
    Json,
    /// UUID.
    Uuid,
    /// Array of type.
    Array(Box<NormalizedType>),
    /// Enum reference.
    Enum(String),
    /// Unknown/unsupported.
    Unknown(String),
}

impl Default for NormalizedType {
    fn default() -> Self {
        Self::Unknown("unknown".to_string())
    }
}

impl NormalizedType {
    /// Convert to Prax schema type string.
    pub fn to_prax_type(&self) -> String {
        match self {
            Self::Int => "Int".to_string(),
            Self::BigInt => "BigInt".to_string(),
            Self::SmallInt => "Int".to_string(),
            Self::Float => "Float".to_string(),
            Self::Double => "Float".to_string(),
            Self::Decimal { .. } => "Decimal".to_string(),
            Self::String | Self::Text | Self::VarChar { .. } | Self::Char { .. } => {
                "String".to_string()
            }
            Self::Bytes => "Bytes".to_string(),
            Self::Boolean => "Boolean".to_string(),
            Self::DateTime | Self::Timestamp => "DateTime".to_string(),
            Self::Date => "DateTime".to_string(),
            Self::Time => "DateTime".to_string(),
            Self::Json => "Json".to_string(),
            Self::Uuid => "String".to_string(), // Or custom UUID type
            Self::Array(inner) => format!("{}[]", inner.to_prax_type()),
            // Must match the name `generate_enum` declares the enum under
            // (also PascalCased) — otherwise a field referencing this enum
            // points at a type the generated schema never declares.
            Self::Enum(name) => pascal_case(name),
            Self::Unknown(t) => format!("Unsupported<{}>", t),
        }
    }
}

/// Information about a foreign key.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ForeignKeyInfo {
    /// Constraint name.
    pub name: String,
    /// Local columns.
    pub columns: Vec<String>,
    /// Referenced table.
    pub referenced_table: String,
    /// Referenced schema.
    pub referenced_schema: Option<String>,
    /// Referenced columns.
    pub referenced_columns: Vec<String>,
    /// ON DELETE action.
    pub on_delete: ReferentialAction,
    /// ON UPDATE action.
    pub on_update: ReferentialAction,
    /// `DEFERRABLE` (PostgreSQL): the check can be deferred to commit.
    #[serde(default)]
    pub deferrable: bool,
    /// `INITIALLY DEFERRED` (PostgreSQL): the check is deferred to commit
    /// unless a transaction says otherwise. Only with `deferrable`.
    #[serde(default)]
    pub initially_deferred: bool,
}

/// Referential action for foreign keys.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReferentialAction {
    #[default]
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

impl ReferentialAction {
    /// Convert to Prax schema string.
    pub fn to_prax(&self) -> &'static str {
        match self {
            Self::NoAction => "NoAction",
            Self::Restrict => "Restrict",
            Self::Cascade => "Cascade",
            Self::SetNull => "SetNull",
            Self::SetDefault => "SetDefault",
        }
    }

    /// Parse from database string.
    pub fn from_str(s: &str) -> Self {
        match s.to_uppercase().as_str() {
            "NO ACTION" | "NOACTION" => Self::NoAction,
            "RESTRICT" => Self::Restrict,
            "CASCADE" => Self::Cascade,
            "SET NULL" | "SETNULL" => Self::SetNull,
            "SET DEFAULT" | "SETDEFAULT" => Self::SetDefault,
            _ => Self::NoAction,
        }
    }
}

/// Information about an index.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexInfo {
    /// Index name.
    pub name: String,
    /// Columns in the index.
    pub columns: Vec<IndexColumn>,
    /// Whether this is a unique index.
    pub is_unique: bool,
    /// Whether this is a primary key index.
    pub is_primary: bool,
    /// Index type (btree, hash, gin, etc.).
    pub index_type: Option<String>,
    /// Filter condition (partial index).
    pub filter: Option<String>,
    /// Whether NULLs compare equal (PostgreSQL 15+ `NULLS NOT DISTINCT`).
    #[serde(default)]
    pub nulls_not_distinct: bool,
    /// Storage parameters (`WITH (...)`), as `name=value`.
    #[serde(default)]
    pub options: Vec<String>,
    /// Whether the index is a UNIQUE constraint's (PostgreSQL,
    /// SQL Server), which `DROP INDEX` cannot drop.
    #[serde(default)]
    pub is_constraint: bool,
    /// Whether the index is an EXCLUDE constraint's (PostgreSQL), which
    /// `DROP INDEX` cannot drop either.
    #[serde(default)]
    pub is_exclusion: bool,
    /// Whether any key of the index is an expression (`lower(name)`,
    /// PostgreSQL), which `columns` does not list.
    #[serde(default)]
    pub has_expressions: bool,
    /// The non-key columns the index carries (`INCLUDE (...)`, PostgreSQL),
    /// not listed in `columns`.
    #[serde(default)]
    pub include: Vec<String>,
}

impl IndexInfo {
    /// Why a Prax schema cannot declare this index as it is, when it
    /// cannot: an EXCLUDE constraint, a key that is an expression which was not read (whether a
    /// schema can declare one that was is for its reader to tell), `INCLUDE`
    /// columns, a column with
    /// a collation other than its own, or storage parameters other than
    /// pgvector's (`m`, `ef_construction`, `lists`), such as `fillfactor`
    /// or `fastupdate`. `None` when its columns, method and options say all
    /// there is.
    #[must_use]
    pub fn unsupported_reason(&self) -> Option<&'static str> {
        let declarable = |option: &String| {
            let key = option.split('=').next().unwrap_or_default().trim();
            matches!(
                key.to_ascii_lowercase().as_str(),
                "m" | "ef_construction" | "lists"
            )
        };
        if self.is_exclusion {
            Some("an EXCLUDE constraint")
        } else if self.has_expressions && self.columns.iter().all(|c| c.expression.is_none()) {
            Some("a key that is an expression")
        } else if !self.include.is_empty() {
            Some("INCLUDE columns")
        } else if self.columns.iter().any(|c| c.collation.is_some()) {
            Some("a column with a non-default collation")
        } else if !self.options.iter().all(declarable) {
            Some("storage parameters other than `m`, `ef_construction` and `lists`")
        } else {
            None
        }
    }
}

/// A column in an index.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexColumn {
    /// Column name; empty for a key that is an expression.
    pub name: String,
    /// The key, as PostgreSQL prints it, when it is an expression.
    #[serde(default)]
    pub expression: Option<String>,
    /// Sort order.
    pub order: SortOrder,
    /// Nulls position. A database whose indexes have no such option (MySQL,
    /// SQLite, SQL Server) is read as [`NullsOrder::default_for`] `order`.
    pub nulls: NullsOrder,
    /// Operator class (PostgreSQL), when read.
    #[serde(default)]
    pub opclass: Option<String>,
    /// Whether `opclass` is the default for the column's type and the
    /// index method.
    #[serde(default)]
    pub opclass_is_default: bool,
    /// The collation the index uses for the column when it is not the
    /// column's own (`COLLATE "C"`, PostgreSQL).
    #[serde(default)]
    pub collation: Option<String>,
}

/// Sort order for index columns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SortOrder {
    #[default]
    Asc,
    Desc,
}

/// Nulls ordering for index columns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NullsOrder {
    #[default]
    Last,
    First,
}

impl NullsOrder {
    /// Where NULLs sort when an index column does not say (PostgreSQL):
    /// last ascending, first descending.
    #[must_use]
    pub fn default_for(order: SortOrder) -> Self {
        match order {
            SortOrder::Asc => Self::Last,
            SortOrder::Desc => Self::First,
        }
    }
}

impl IndexColumn {
    /// The column as `@@index` lists it, its field named `field`:
    /// `createdAt`, `createdAt(sort: Desc)`, `createdAt(nulls: First)`.
    /// The default NULLs position of its sort order is left out.
    fn to_prax(&self, field: &str) -> String {
        let mut options = Vec::new();
        if self.order == SortOrder::Desc {
            options.push("sort: Desc");
        }
        if self.nulls != NullsOrder::default_for(self.order) {
            options.push(match self.nulls {
                NullsOrder::First => "nulls: First",
                NullsOrder::Last => "nulls: Last",
            });
        }
        if options.is_empty() {
            field.to_string()
        } else {
            format!("{field}({})", options.join(", "))
        }
    }
}

/// Unique constraint information.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UniqueConstraint {
    /// Constraint name.
    pub name: String,
    /// Columns.
    pub columns: Vec<String>,
}

/// Check constraint information.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CheckConstraint {
    /// Constraint name.
    pub name: String,
    /// Check expression.
    pub expression: String,
}

/// Information about a view.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ViewInfo {
    /// View name.
    pub name: String,
    /// Schema.
    pub schema: Option<String>,
    /// View definition SQL.
    pub definition: Option<String>,
    /// Whether this is a materialized view.
    pub is_materialized: bool,
    /// Columns (inferred from definition).
    pub columns: Vec<ColumnInfo>,
    /// Its comment. For a PostgreSQL view prax created, the text before
    /// prax's record of it (the record itself is not part of it).
    #[serde(default)]
    pub comment: Option<String>,
    /// The relations of its schema it reads, as the database records them
    /// (PostgreSQL: `pg_depend`).
    #[serde(default)]
    pub dependencies: Vec<ViewDependencyInfo>,
    /// Its indexes (a materialized view's).
    #[serde(default)]
    pub indexes: Vec<IndexInfo>,
    /// The database's own definition of it (PostgreSQL: `pg_get_viewdef`,
    /// read with only `pg_catalog` searched), whatever `definition` is.
    #[serde(default)]
    pub viewdef: Option<String>,
}

/// A relation a view reads, or an enum type it uses, as the database
/// records it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewDependencyInfo {
    /// The table or view it reads, or the enum type it uses (PostgreSQL:
    /// a type never shares its name with a relation of its schema).
    pub relation: String,
    /// The column of it read; `None` for the relation as a whole, or a
    /// type.
    pub column: Option<String>,
}

/// Information about an enum type.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnumInfo {
    /// Enum type name.
    pub name: String,
    /// Schema.
    pub schema: Option<String>,
    /// Enum values.
    pub values: Vec<String>,
}

/// Information about a sequence.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SequenceInfo {
    /// Sequence name.
    pub name: String,
    /// Schema.
    pub schema: Option<String>,
    /// Start value.
    pub start: i64,
    /// Increment.
    pub increment: i64,
    /// Minimum value.
    pub min_value: Option<i64>,
    /// Maximum value.
    pub max_value: Option<i64>,
    /// Whether it cycles.
    pub cycle: bool,
    /// The type of its values, as SQL names it (`bigint`), when read.
    #[serde(default)]
    pub data_type: Option<String>,
    /// How many values a session takes at once, when read.
    #[serde(default)]
    pub cache: Option<i64>,
    /// The columns whose default uses it: (table, column).
    #[serde(default)]
    pub used_by: Vec<(String, String)>,
    /// The column it is dropped with: (table, column).
    #[serde(default)]
    pub owned_by: Option<(String, String)>,
}

// ============================================================================
// Introspection Queries
// ============================================================================

/// SQL queries for database introspection.
pub mod queries {
    use super::*;

    /// Get tables query.
    /// A PostgreSQL condition that the object `oid` of catalog `catalog`
    /// (`'pg_class'`, `'pg_type'`, ...) is no member of an extension
    /// (`pg_depend` `deptype = 'e'`): what `CREATE EXTENSION` creates (the
    /// views of `pg_stat_statements`, PostGIS's `spatial_ref_sys`) belongs
    /// to the extension, not to the schema it was installed in.
    pub fn not_extension_member(catalog: &str, oid: &str) -> String {
        format!(
            "NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend ext_member \
             WHERE ext_member.classid = {catalog}::regclass AND ext_member.objid = {oid} \
             AND ext_member.deptype = 'e')"
        )
    }

    pub fn tables_query(db_type: DatabaseType, schema: Option<&str>) -> String {
        match db_type {
            DatabaseType::PostgreSQL => {
                let schema_filter = escape_literal(schema.unwrap_or("public"));
                format!(
                    "SELECT table_name, obj_description((quote_ident(table_schema) || '.' || quote_ident(table_name))::regclass) as comment \
                     FROM information_schema.tables \
                     WHERE table_schema = '{}' AND table_type = 'BASE TABLE' \
                     AND {} \
                     ORDER BY table_name",
                    schema_filter,
                    not_extension_member(
                        "'pg_class'",
                        "(quote_ident(table_schema) || '.' || quote_ident(table_name))::regclass"
                    )
                )
            }
            DatabaseType::MySQL => {
                let schema_filter = schema
                    .map(|s| format!("AND table_schema = '{}'", escape_literal(s)))
                    .unwrap_or_default();
                format!(
                    "SELECT table_name, table_comment as comment \
                     FROM information_schema.tables \
                     WHERE table_type = 'BASE TABLE' {} \
                     ORDER BY table_name",
                    schema_filter
                )
            }
            DatabaseType::SQLite => "SELECT name as table_name, NULL as comment \
                 FROM sqlite_master \
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
                 ORDER BY name"
                .to_string(),
            DatabaseType::MSSQL => {
                let schema_filter = escape_literal(schema.unwrap_or("dbo"));
                format!(
                    "SELECT t.name as table_name, CAST(ep.value AS NVARCHAR(MAX)) as comment \
                     FROM sys.tables t \
                     LEFT JOIN sys.extended_properties ep ON ep.major_id = t.object_id AND ep.minor_id = 0 AND ep.name = 'MS_Description' \
                     JOIN sys.schemas s ON t.schema_id = s.schema_id \
                     WHERE s.name = '{}' \
                     ORDER BY t.name",
                    schema_filter
                )
            }
        }
    }

    /// Get columns query.
    pub fn columns_query(db_type: DatabaseType, table: &str, schema: Option<&str>) -> String {
        let table = escape_literal(table);
        match db_type {
            DatabaseType::PostgreSQL => {
                let schema_filter = escape_literal(schema.unwrap_or("public"));
                format!(
                    "SELECT \
                        c.column_name, \
                        c.data_type, \
                        c.udt_name, \
                        c.is_nullable = 'YES' as nullable, \
                        c.column_default, \
                        c.character_maximum_length, \
                        c.numeric_precision, \
                        c.numeric_scale, \
                        col_description((quote_ident(c.table_schema) || '.' || quote_ident(c.table_name))::regclass, c.ordinal_position) as comment, \
                        CASE WHEN c.column_default LIKE 'nextval%' THEN true ELSE false END as auto_increment \
                     FROM information_schema.columns c \
                     WHERE c.table_schema = '{}' AND c.table_name = '{}' \
                     ORDER BY c.ordinal_position",
                    schema_filter, table
                )
            }
            DatabaseType::MySQL => {
                format!(
                    "SELECT \
                        column_name, \
                        data_type, \
                        column_type as udt_name, \
                        is_nullable = 'YES' as nullable, \
                        column_default, \
                        character_maximum_length, \
                        numeric_precision, \
                        numeric_scale, \
                        column_comment as comment, \
                        extra LIKE '%auto_increment%' as auto_increment, \
                        extra as extra_info, \
                        collation_name as column_collation, \
                        (SELECT t.table_collation FROM information_schema.tables t \
                         WHERE t.table_schema = columns.table_schema \
                         AND t.table_name = columns.table_name) as table_collation, \
                        (SELECT t.engine FROM information_schema.tables t \
                         WHERE t.table_schema = columns.table_schema \
                         AND t.table_name = columns.table_name) as table_engine \
                     FROM information_schema.columns \
                     WHERE table_name = '{}' {} \
                     ORDER BY ordinal_position",
                    table,
                    schema
                        .map(|s| format!("AND table_schema = '{}'", escape_literal(s)))
                        .unwrap_or_default()
                )
            }
            DatabaseType::SQLite => {
                format!("PRAGMA table_info('{}')", table)
            }
            DatabaseType::MSSQL => {
                let schema_filter = escape_literal(schema.unwrap_or("dbo"));
                format!(
                    "SELECT \
                        c.name as column_name, \
                        t.name as data_type, \
                        t.name as udt_name, \
                        c.is_nullable as nullable, \
                        dc.definition as column_default, \
                        c.max_length as character_maximum_length, \
                        c.precision as numeric_precision, \
                        c.scale as numeric_scale, \
                        CAST(ep.value AS NVARCHAR(MAX)) as comment, \
                        c.is_identity as auto_increment, \
                        c.is_computed as is_computed, \
                        c.collation_name as column_collation, \
                        CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS NVARCHAR(128)) \
                            as database_collation \
                     FROM sys.columns c \
                     JOIN sys.types t ON c.user_type_id = t.user_type_id \
                     JOIN sys.tables tb ON c.object_id = tb.object_id \
                     JOIN sys.schemas s ON tb.schema_id = s.schema_id \
                     LEFT JOIN sys.default_constraints dc ON c.default_object_id = dc.object_id \
                     LEFT JOIN sys.extended_properties ep ON ep.major_id = c.object_id AND ep.minor_id = c.column_id AND ep.name = 'MS_Description' \
                     WHERE tb.name = '{}' AND s.name = '{}' \
                     ORDER BY c.column_id",
                    table, schema_filter
                )
            }
        }
    }

    /// Get primary keys query.
    pub fn primary_keys_query(db_type: DatabaseType, table: &str, schema: Option<&str>) -> String {
        let table = escape_literal(table);
        match db_type {
            DatabaseType::PostgreSQL => {
                let schema_filter = escape_literal(schema.unwrap_or("public"));
                format!(
                    "SELECT a.attname as column_name \
                     FROM pg_index i \
                     JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
                     JOIN pg_class c ON c.oid = i.indrelid \
                     JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE i.indisprimary AND c.relname = '{}' AND n.nspname = '{}' \
                     ORDER BY array_position(i.indkey, a.attnum)",
                    table, schema_filter
                )
            }
            DatabaseType::MySQL => {
                format!(
                    "SELECT column_name \
                     FROM information_schema.key_column_usage \
                     WHERE constraint_name = 'PRIMARY' AND table_name = '{}' {} \
                     ORDER BY ordinal_position",
                    table,
                    schema
                        .map(|s| format!("AND table_schema = '{}'", escape_literal(s)))
                        .unwrap_or_default()
                )
            }
            DatabaseType::SQLite => {
                format!("PRAGMA table_info('{}')", table) // Filter pk column in result
            }
            DatabaseType::MSSQL => {
                let schema_filter = escape_literal(schema.unwrap_or("dbo"));
                format!(
                    "SELECT c.name as column_name \
                     FROM sys.indexes i \
                     JOIN sys.index_columns ic ON i.object_id = ic.object_id AND i.index_id = ic.index_id \
                     JOIN sys.columns c ON ic.object_id = c.object_id AND ic.column_id = c.column_id \
                     JOIN sys.tables t ON i.object_id = t.object_id \
                     JOIN sys.schemas s ON t.schema_id = s.schema_id \
                     WHERE i.is_primary_key = 1 AND t.name = '{}' AND s.name = '{}' \
                     ORDER BY ic.key_ordinal",
                    table, schema_filter
                )
            }
        }
    }

    /// Get foreign keys query.
    pub fn foreign_keys_query(db_type: DatabaseType, table: &str, schema: Option<&str>) -> String {
        let table = escape_literal(table);
        match db_type {
            DatabaseType::PostgreSQL => {
                let schema_filter = escape_literal(schema.unwrap_or("public"));
                format!(
                    "SELECT \
                        tc.constraint_name, \
                        kcu.column_name, \
                        ccu.table_name as referenced_table, \
                        ccu.table_schema as referenced_schema, \
                        ccu.column_name as referenced_column, \
                        rc.delete_rule, \
                        rc.update_rule \
                     FROM information_schema.table_constraints tc \
                     JOIN information_schema.key_column_usage kcu ON tc.constraint_name = kcu.constraint_name \
                     JOIN information_schema.constraint_column_usage ccu ON ccu.constraint_name = tc.constraint_name \
                     JOIN information_schema.referential_constraints rc ON rc.constraint_name = tc.constraint_name \
                     WHERE tc.constraint_type = 'FOREIGN KEY' AND tc.table_name = '{}' AND tc.table_schema = '{}' \
                     ORDER BY tc.constraint_name, kcu.ordinal_position",
                    table, schema_filter
                )
            }
            DatabaseType::MySQL => {
                format!(
                    // `RESTRICT` is `NO ACTION` to InnoDB, and what MariaDB
                    // reports of a foreign key that says neither.
                    "SELECT \
                        k.constraint_name as constraint_name, \
                        k.column_name as column_name, \
                        k.referenced_table_name as referenced_table, \
                        k.referenced_table_schema as referenced_schema, \
                        k.referenced_column_name as referenced_column, \
                        REPLACE(r.delete_rule, 'RESTRICT', 'NO ACTION') as delete_rule, \
                        REPLACE(r.update_rule, 'RESTRICT', 'NO ACTION') as update_rule \
                     FROM information_schema.key_column_usage k \
                     LEFT JOIN information_schema.referential_constraints r \
                       ON r.constraint_schema = k.constraint_schema \
                      AND r.constraint_name = k.constraint_name AND r.table_name = k.table_name \
                     WHERE k.referenced_table_name IS NOT NULL AND k.table_name = '{}' {} \
                     ORDER BY k.constraint_name, k.ordinal_position",
                    table,
                    schema
                        .map(|s| format!("AND k.table_schema = '{}'", escape_literal(s)))
                        .unwrap_or_default()
                )
            }
            DatabaseType::SQLite => {
                format!("PRAGMA foreign_key_list('{}')", table)
            }
            DatabaseType::MSSQL => {
                let schema_filter = escape_literal(schema.unwrap_or("dbo"));
                format!(
                    "SELECT \
                        fk.name as constraint_name, \
                        c.name as column_name, \
                        rt.name as referenced_table, \
                        rs.name as referenced_schema, \
                        rc.name as referenced_column, \
                        fk.delete_referential_action_desc as delete_rule, \
                        fk.update_referential_action_desc as update_rule \
                     FROM sys.foreign_keys fk \
                     JOIN sys.foreign_key_columns fkc ON fk.object_id = fkc.constraint_object_id \
                     JOIN sys.columns c ON fkc.parent_object_id = c.object_id AND fkc.parent_column_id = c.column_id \
                     JOIN sys.tables t ON fk.parent_object_id = t.object_id \
                     JOIN sys.schemas s ON t.schema_id = s.schema_id \
                     JOIN sys.tables rt ON fk.referenced_object_id = rt.object_id \
                     JOIN sys.schemas rs ON rt.schema_id = rs.schema_id \
                     JOIN sys.columns rc ON fkc.referenced_object_id = rc.object_id AND fkc.referenced_column_id = rc.column_id \
                     WHERE t.name = '{}' AND s.name = '{}' \
                     ORDER BY fk.name",
                    table, schema_filter
                )
            }
        }
    }

    /// Get indexes query.
    pub fn indexes_query(db_type: DatabaseType, table: &str, schema: Option<&str>) -> String {
        let table = escape_literal(table);
        match db_type {
            DatabaseType::PostgreSQL => {
                let schema_filter = escape_literal(schema.unwrap_or("public"));
                format!(
                    "SELECT \
                        i.relname as index_name, \
                        a.attname as column_name, \
                        ix.indisunique as is_unique, \
                        ix.indisprimary as is_primary, \
                        am.amname as index_type, \
                        pg_get_expr(ix.indpred, ix.indrelid) as filter \
                     FROM pg_index ix \
                     JOIN pg_class t ON t.oid = ix.indrelid \
                     JOIN pg_class i ON i.oid = ix.indexrelid \
                     JOIN pg_namespace n ON n.oid = t.relnamespace \
                     JOIN pg_am am ON i.relam = am.oid \
                     JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = ANY(ix.indkey) \
                     WHERE t.relname = '{}' AND n.nspname = '{}' \
                     ORDER BY i.relname, array_position(ix.indkey, a.attnum)",
                    table, schema_filter
                )
            }
            DatabaseType::MySQL => {
                format!(
                    "SELECT \
                        index_name, \
                        column_name, \
                        NOT non_unique as is_unique, \
                        index_name = 'PRIMARY' as is_primary, \
                        index_type, \
                        NULL as filter, \
                        COALESCE(collation = 'D', FALSE) as is_descending \
                     FROM information_schema.statistics \
                     WHERE table_name = '{}' {} \
                     ORDER BY index_name, seq_in_index",
                    table,
                    schema
                        .map(|s| format!("AND table_schema = '{}'", escape_literal(s)))
                        .unwrap_or_default()
                )
            }
            DatabaseType::SQLite => {
                format!("PRAGMA index_list('{}')", table)
            }
            DatabaseType::MSSQL => {
                let schema_filter = escape_literal(schema.unwrap_or("dbo"));
                format!(
                    "SELECT \
                        i.name as index_name, \
                        c.name as column_name, \
                        i.is_unique, \
                        i.is_primary_key as is_primary, \
                        i.is_unique_constraint as is_constraint, \
                        i.type_desc as index_type, \
                        i.filter_definition as filter, \
                        ic.is_descending_key as is_descending \
                     FROM sys.indexes i \
                     JOIN sys.index_columns ic ON i.object_id = ic.object_id AND i.index_id = ic.index_id \
                     JOIN sys.columns c ON ic.object_id = c.object_id AND ic.column_id = c.column_id \
                     JOIN sys.tables t ON i.object_id = t.object_id \
                     JOIN sys.schemas s ON t.schema_id = s.schema_id \
                     WHERE t.name = '{}' AND s.name = '{}' AND i.name IS NOT NULL \
                       AND ic.is_included_column = 0 \
                     ORDER BY i.name, ic.key_ordinal",
                    table, schema_filter
                )
            }
        }
    }

    /// What depends on the columns of a SQL Server table and stands in the
    /// way of changing them (see [`ColumnDependent`]): a row of
    /// `column_name`, `kind` and `name` for each. An index is listed when a
    /// schema cannot say all of it: clustered, filtered, with `INCLUDE`
    /// columns, or with options other than the default.
    pub fn dependents_query(table: &str, schema: Option<&str>) -> String {
        format!(
            "SELECT DISTINCT c.name AS column_name, d.kind AS kind, d.name AS name \
             FROM sys.columns c \
             JOIN sys.tables t ON t.object_id = c.object_id \
             JOIN sys.schemas s ON s.schema_id = t.schema_id \
             JOIN ( \
                SELECT ic.object_id, ic.column_id, N'index' AS kind, i.name AS name \
                FROM sys.indexes i \
                JOIN sys.index_columns ic \
                  ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
                WHERE i.is_primary_key = 0 AND (i.type <> 2 OR i.has_filter = 1 \
                   OR i.is_disabled = 1 OR i.ignore_dup_key = 1 OR i.is_padded = 1 \
                   OR i.fill_factor <> 0 OR i.allow_row_locks = 0 OR i.allow_page_locks = 0 \
                   OR EXISTS (SELECT 1 FROM sys.index_columns x \
                        WHERE x.object_id = i.object_id AND x.index_id = i.index_id \
                          AND x.is_included_column = 1) \
                   OR EXISTS (SELECT 1 FROM sys.partitions p \
                        WHERE p.object_id = i.object_id AND p.index_id = i.index_id \
                          AND (p.data_compression <> 0 OR p.partition_number > 1)) \
                   OR NOT EXISTS (SELECT 1 FROM sys.filegroups f \
                        WHERE f.data_space_id = i.data_space_id AND f.is_default = 1)) \
                UNION ALL \
                SELECT ic.object_id, ic.column_id, N'primary key', i.name \
                FROM sys.indexes i \
                JOIN sys.index_columns ic \
                  ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
                WHERE i.is_primary_key = 1 \
                UNION ALL \
                SELECT st.object_id, sc.column_id, N'statistics', st.name \
                FROM sys.stats st \
                JOIN sys.stats_columns sc \
                  ON sc.object_id = st.object_id AND sc.stats_id = st.stats_id \
                WHERE st.user_created = 1 \
                UNION ALL \
                SELECT k.parent_object_id, k.parent_column_id, N'foreign key', f.name \
                FROM sys.foreign_key_columns k \
                JOIN sys.foreign_keys f ON f.object_id = k.constraint_object_id \
                UNION ALL \
                SELECT k.referenced_object_id, k.referenced_column_id, \
                       N'referencing foreign key', f.name \
                FROM sys.foreign_key_columns k \
                JOIN sys.foreign_keys f ON f.object_id = k.constraint_object_id \
                UNION ALL \
                SELECT e.referenced_id, e.referenced_minor_id, \
                       CASE WHEN i.name IS NOT NULL THEN N'index' \
                            WHEN o.type = 'C' THEN N'check' ELSE N'expression' END, \
                       COALESCE(i.name, cc.name, o.name) \
                FROM sys.sql_expression_dependencies e \
                JOIN sys.objects o ON o.object_id = e.referencing_id \
                LEFT JOIN sys.indexes i ON e.referencing_class = 7 \
                  AND i.object_id = e.referencing_id AND i.index_id = e.referencing_minor_id \
                LEFT JOIN sys.columns cc ON e.referencing_class = 1 \
                  AND cc.object_id = e.referencing_id AND cc.column_id = e.referencing_minor_id \
                WHERE e.is_schema_bound_reference = 1 AND e.referenced_minor_id > 0 \
             ) d ON d.object_id = c.object_id AND d.column_id = c.column_id \
             WHERE t.name = '{}' AND s.name = '{}' \
             ORDER BY c.name, d.kind, d.name",
            escape_literal(table),
            escape_literal(schema.unwrap_or("dbo"))
        )
    }

    /// Get enums query (PostgreSQL only).
    pub fn enums_query(schema: Option<&str>) -> String {
        let schema_filter = escape_literal(schema.unwrap_or("public"));
        format!(
            "SELECT t.typname as enum_name, e.enumlabel as enum_value \
             FROM pg_type t \
             JOIN pg_enum e ON t.oid = e.enumtypid \
             JOIN pg_namespace n ON n.oid = t.typnamespace \
             WHERE n.nspname = '{}' AND {} \
             ORDER BY t.typname, e.enumsortorder",
            schema_filter,
            not_extension_member("'pg_type'", "t.oid")
        )
    }

    /// Get views query.
    pub fn views_query(db_type: DatabaseType, schema: Option<&str>) -> String {
        match db_type {
            DatabaseType::PostgreSQL => {
                let schema_filter = escape_literal(schema.unwrap_or("public"));
                format!(
                    "SELECT table_name as view_name, view_definition, false as is_materialized \
                     FROM information_schema.views \
                     WHERE table_schema = '{}' AND {} \
                     UNION ALL \
                     SELECT matviewname as view_name, definition as view_definition, true as is_materialized \
                     FROM pg_matviews \
                     WHERE schemaname = '{}' AND {} \
                     ORDER BY view_name",
                    schema_filter,
                    not_extension_member(
                        "'pg_class'",
                        "(quote_ident(table_schema) || '.' || quote_ident(table_name))::regclass"
                    ),
                    schema_filter,
                    not_extension_member(
                        "'pg_class'",
                        "(quote_ident(schemaname) || '.' || quote_ident(matviewname))::regclass"
                    )
                )
            }
            DatabaseType::MySQL => {
                format!(
                    "SELECT table_name as view_name, view_definition, false as is_materialized \
                     FROM information_schema.views \
                     WHERE table_schema = '{}' \
                     ORDER BY view_name",
                    escape_literal(schema.unwrap_or("information_schema"))
                )
            }
            DatabaseType::SQLite => {
                "SELECT name as view_name, sql as view_definition, 0 as is_materialized \
                 FROM sqlite_master \
                 WHERE type = 'view' \
                 ORDER BY name"
                    .to_string()
            }
            DatabaseType::MSSQL => {
                let schema_filter = escape_literal(schema.unwrap_or("dbo"));
                format!(
                    "SELECT v.name as view_name, m.definition as view_definition, \
                     CASE WHEN i.object_id IS NOT NULL THEN 1 ELSE 0 END as is_materialized \
                     FROM sys.views v \
                     JOIN sys.schemas s ON v.schema_id = s.schema_id \
                     JOIN sys.sql_modules m ON v.object_id = m.object_id \
                     LEFT JOIN sys.indexes i ON v.object_id = i.object_id AND i.index_id = 1 \
                     WHERE s.name = '{}' \
                     ORDER BY v.name",
                    schema_filter
                )
            }
        }
    }
}

// ============================================================================
// Type Mapping
// ============================================================================

/// The type name to pass to [`normalize_type`] for a PostgreSQL column read
/// from `information_schema.columns`: its `udt_name`, except that an array
/// column (`data_type = "ARRAY"`), whose udt name is the element type's
/// prefixed with `_` (`_int4`, `_Role`), becomes `element[]` (`int4[]`,
/// `Role[]`), which `normalize_type` reads as an array of the element.
pub fn postgres_column_type(data_type: &str, udt_name: &str) -> String {
    match udt_name.strip_prefix('_') {
        Some(element) if data_type.eq_ignore_ascii_case("ARRAY") => format!("{element}[]"),
        _ => udt_name.to_string(),
    }
}

/// Map database types to normalized types.
///
/// ⚠️ MySQL `enum(...)` columns are NOT resolved here: synthesizing the
/// enum's name needs table/column context this function never sees, so a
/// raw `COLUMN_TYPE` like `"enum('a','b')"` falls through to
/// `Unknown`. Callers must intercept `data_type.eq_ignore_ascii_case("enum")`
/// *before* calling this and read the value list with
/// [`parse_mysql_enum_values`] instead — see `prax-cli`'s MySQL
/// introspector (`commands::introspect::mysql::populate_table`), the only
/// in-repo caller that handles enum columns. Adding a MySQL type here that
/// also needs table/column context (e.g. `set(...)`) requires a second
/// interception point there too.
pub fn normalize_type(
    db_type: DatabaseType,
    type_name: &str,
    max_length: Option<i32>,
    precision: Option<i32>,
    scale: Option<i32>,
) -> NormalizedType {
    let type_lower = type_name.to_lowercase();

    match db_type {
        DatabaseType::PostgreSQL => {
            // `element[]`: see `postgres_column_type` for the `_element`
            // udt names `information_schema` reports for arrays.
            if let Some(element) = type_name.strip_suffix("[]") {
                let element = normalize_type(db_type, element, None, None, None);
                return NormalizedType::Array(Box::new(element));
            }
            match normalize_postgres_type(&type_lower, max_length, precision, scale) {
                // A user-defined type (enum, domain, composite) is named as
                // Postgres stores it: `"Role"` and `role` are different
                // types, and enums are matched by exact name. Built-in
                // names are matched case-insensitively.
                NormalizedType::Unknown(_) => NormalizedType::Unknown(type_name.to_string()),
                other => other,
            }
        }
        DatabaseType::MySQL => normalize_mysql_type(&type_lower, max_length, precision, scale),
        DatabaseType::SQLite => normalize_sqlite_type(&type_lower),
        DatabaseType::MSSQL => normalize_mssql_type(&type_lower, max_length, precision, scale),
    }
}

fn normalize_postgres_type(
    type_name: &str,
    _max_length: Option<i32>,
    precision: Option<i32>,
    scale: Option<i32>,
) -> NormalizedType {
    match type_name {
        "int2" | "smallint" | "smallserial" => NormalizedType::SmallInt,
        "int4" | "integer" | "int" | "serial" => NormalizedType::Int,
        "int8" | "bigint" | "bigserial" => NormalizedType::BigInt,
        "real" | "float4" => NormalizedType::Float,
        "double precision" | "float8" => NormalizedType::Double,
        "numeric" | "decimal" => NormalizedType::Decimal { precision, scale },
        "bool" | "boolean" => NormalizedType::Boolean,
        "text" => NormalizedType::Text,
        "varchar" | "character varying" => NormalizedType::VarChar {
            length: _max_length,
        },
        "char" | "character" | "bpchar" => NormalizedType::Char {
            length: _max_length,
        },
        "bytea" => NormalizedType::Bytes,
        "timestamp" | "timestamp without time zone" => NormalizedType::Timestamp,
        "timestamptz" | "timestamp with time zone" => NormalizedType::DateTime,
        "date" => NormalizedType::Date,
        "time" | "time without time zone" | "timetz" | "time with time zone" => {
            NormalizedType::Time
        }
        "json" | "jsonb" => NormalizedType::Json,
        "uuid" => NormalizedType::Uuid,
        // `element[]` is handled by `normalize_type` before this.
        t => NormalizedType::Unknown(t.to_string()),
    }
}

fn normalize_mysql_type(
    type_name: &str,
    max_length: Option<i32>,
    precision: Option<i32>,
    scale: Option<i32>,
) -> NormalizedType {
    match type_name {
        "tinyint" | "smallint" => NormalizedType::SmallInt,
        "int" | "integer" | "mediumint" => NormalizedType::Int,
        "bigint" => NormalizedType::BigInt,
        "float" => NormalizedType::Float,
        "double" | "real" => NormalizedType::Double,
        "decimal" | "numeric" => NormalizedType::Decimal { precision, scale },
        "bit" | "bool" | "boolean" => NormalizedType::Boolean,
        "text" | "mediumtext" | "longtext" => NormalizedType::Text,
        "varchar" => NormalizedType::VarChar { length: max_length },
        "char" => NormalizedType::Char { length: max_length },
        "tinyblob" | "blob" | "mediumblob" | "longblob" | "binary" | "varbinary" => {
            NormalizedType::Bytes
        }
        "datetime" | "timestamp" => NormalizedType::DateTime,
        "date" => NormalizedType::Date,
        "time" => NormalizedType::Time,
        "json" => NormalizedType::Json,
        // Enum columns need table/column context to synthesize a name and
        // aren't normalized here — `prax-cli`'s MySQL introspector
        // (`commands::introspect::mysql::populate_table`) intercepts
        // `data_type.eq_ignore_ascii_case("enum")` columns *before* calling
        // this function, reading `COLUMN_TYPE` (passed here as `udt_name`,
        // never as `type_name`) via `parse_mysql_enum_values`. Adding a new
        // MySQL type here that also needs table/column context (e.g.
        // `set(...)`) requires a second interception point there too — this
        // match alone never sees enough context to build one.
        t => NormalizedType::Unknown(t.to_string()),
    }
}

/// Parse the quoted value list out of a MySQL `COLUMN_TYPE` enum string, e.g.
/// `"enum('active','inactive')"` -> `["active", "inactive"]`. Handles the
/// `''`-escaped quote MySQL uses for a literal `'` inside a value.
pub fn parse_mysql_enum_values(column_type: &str) -> Vec<String> {
    let trimmed = column_type.trim();
    // MySQL always reports COLUMN_TYPE with a lowercase `enum` keyword, but
    // match case-insensitively anyway since the caller detects the column
    // via `data_type.eq_ignore_ascii_case("enum")`. `get(..5)` (not a raw
    // byte-range index) avoids panicking on non-ASCII input shorter than 5
    // bytes or whose byte offset 5 isn't a UTF-8 char boundary — this is a
    // public function callable with arbitrary strings.
    let inner = match trimmed.get(..5) {
        Some(prefix) if prefix.eq_ignore_ascii_case("enum(") => {
            trimmed[5..].strip_suffix(')').unwrap_or("")
        }
        _ => "",
    };

    let mut values = Vec::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\'' {
            continue;
        }
        let mut value = String::new();
        while let Some(next) = chars.next() {
            if next == '\'' {
                if chars.peek() == Some(&'\'') {
                    value.push('\'');
                    chars.next();
                    continue;
                }
                break;
            }
            // MySQL doubles a backslash here too.
            if next == '\\' && chars.peek() == Some(&'\\') {
                chars.next();
            }
            value.push(next);
        }
        values.push(value);
    }
    values
}

fn normalize_sqlite_type(type_name: &str) -> NormalizedType {
    // SQLite has dynamic typing, so we map by affinity
    match type_name {
        "integer" | "int" => NormalizedType::Int,
        "real" | "float" | "double" => NormalizedType::Double,
        "text" | "varchar" | "char" | "clob" => NormalizedType::Text,
        "blob" => NormalizedType::Bytes,
        "boolean" | "bool" => NormalizedType::Boolean,
        "datetime" | "timestamp" | "date" | "time" => NormalizedType::DateTime,
        t => NormalizedType::Unknown(t.to_string()),
    }
}

fn normalize_mssql_type(
    type_name: &str,
    max_length: Option<i32>,
    precision: Option<i32>,
    scale: Option<i32>,
) -> NormalizedType {
    match type_name {
        "tinyint" | "smallint" => NormalizedType::SmallInt,
        "int" => NormalizedType::Int,
        "bigint" => NormalizedType::BigInt,
        "real" | "float" => NormalizedType::Float,
        "decimal" | "numeric" | "money" | "smallmoney" => {
            NormalizedType::Decimal { precision, scale }
        }
        "bit" => NormalizedType::Boolean,
        "text" | "ntext" => NormalizedType::Text,
        "varchar" | "nvarchar" => NormalizedType::VarChar { length: max_length },
        "char" | "nchar" => NormalizedType::Char { length: max_length },
        "binary" | "varbinary" | "image" => NormalizedType::Bytes,
        "datetime" | "datetime2" | "datetimeoffset" | "smalldatetime" => NormalizedType::DateTime,
        "date" => NormalizedType::Date,
        "time" => NormalizedType::Time,
        "uniqueidentifier" => NormalizedType::Uuid,
        t => NormalizedType::Unknown(t.to_string()),
    }
}

/// The [`column_options`](ColumnInfo::column_options) of a MySQL or MariaDB
/// column, from its `information_schema.columns` row: its `extra`, its
/// `collation` when it is not the table's, and its `comment`; and the
/// condition of the `CHECK` it was defined with (`check`), which MariaDB
/// keeps as part of the column, and comes last, as MariaDB wants it.
#[must_use]
pub fn mysql_column_options(
    extra: &str,
    collation: Option<&str>,
    comment: Option<&str>,
    check: Option<&str>,
) -> Option<String> {
    let extra = extra.to_lowercase();
    // `DEFAULT_GENERATED` only says that the default is an expression.
    if extra.contains("virtual") || extra.contains("stored") || extra.contains("persistent") {
        return None;
    }
    let mut options = Vec::new();
    if let Some(collation) = collation {
        options.push(format!("COLLATE {collation}"));
    }
    if extra.contains("auto_increment") {
        options.push("AUTO_INCREMENT".to_string());
    }
    if let Some((_, tail)) = extra.split_once("on update ") {
        let function = tail.split_whitespace().next().unwrap_or_default();
        options.push(format!("ON UPDATE {}", function.to_uppercase()));
    }
    if extra.split([' ', ',']).any(|word| word == "invisible") {
        options.push("INVISIBLE".to_string());
    }
    if let Some(comment) = comment.filter(|c| !c.is_empty()) {
        let text = comment.replace('\\', "\\\\").replace('\'', "''");
        options.push(format!("COMMENT '{text}'"));
    }
    if let Some(check) = check {
        options.push(format!("CHECK ({check})"));
    }
    Some(options.join(" "))
}

/// The default of a MySQL or MariaDB column as SQL writes it, from its
/// `information_schema.columns` row: its `column_default`, `column_type` and
/// `extra`. `None` when it is `NULL`.
///
/// MariaDB reports SQL, with the quotes in a string escaped (`'it\'s'`).
/// MySQL reports a string bare (`x`), and one given as an expression, the
/// only default a text column has, with its character set and escaped quotes
/// (`_utf8mb4\'x\'`). The time a row is written is `CURRENT_TIMESTAMP`,
/// however the server spells it, when it has the column's precision.
#[must_use]
pub fn mysql_column_default(
    default: &str,
    column_type: &str,
    extra: &str,
    is_mariadb: bool,
) -> Option<String> {
    let column_type = column_type.to_lowercase();
    let (type_name, rest) = column_type.split_at(
        column_type
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(column_type.len()),
    );
    let precision = rest
        .strip_prefix('(')
        .and_then(|r| r.split_once(')'))
        .map_or("0", |(digits, _)| digits);
    if matches!(type_name, "timestamp" | "datetime") {
        let lower = default.to_lowercase();
        let now = ["current_timestamp", "now"]
            .iter()
            .find_map(|name| lower.strip_prefix(name))
            .map(|args| args.trim_start_matches('(').trim_end_matches(')'));
        if now.is_some_and(|p| p == precision || (p.is_empty() && precision == "0")) {
            return Some("CURRENT_TIMESTAMP".to_string());
        }
    }
    // A bit is a boolean, `1` or `0`.
    if type_name == "bit"
        && let Some(bit) = default
            .strip_prefix("b'")
            .and_then(|d| d.strip_suffix('\''))
            .filter(|bits| matches!(*bits, "0" | "1"))
    {
        return Some(bit.to_string());
    }
    let quoted = |text: &str| Some(format!("'{}'", text.replace('\'', "''")));
    if is_mariadb {
        if default.eq_ignore_ascii_case("null") {
            return None;
        }
        return match default
            .strip_prefix('\'')
            .and_then(|d| d.strip_suffix('\''))
        {
            Some(text) => quoted(&unescape_mysql(&text.replace("''", "\\'"))),
            None => Some(default.to_string()),
        };
    }
    if extra.to_lowercase().contains("default_generated") {
        let literal = default
            .strip_prefix('_')
            .and_then(|d| d.split_once("\\'"))
            .filter(|(charset, _)| charset.chars().all(|c| c.is_ascii_alphanumeric()))
            .and_then(|(_, tail)| tail.strip_suffix("\\'"));
        return match literal {
            // Escaped once as a literal and once more in the report.
            Some(text) => quoted(&unescape_mysql(&unescape_mysql(text))),
            None => Some(default.to_string()),
        };
    }
    let is_number = matches!(
        type_name,
        "tinyint"
            | "smallint"
            | "mediumint"
            | "int"
            | "bigint"
            | "decimal"
            | "float"
            | "double"
            | "bit"
            | "year"
    );
    // 5.7 does not mark a `CURRENT_TIMESTAMP` as an expression.
    let is_function = matches!(type_name, "timestamp" | "datetime")
        && default.starts_with(|c: char| c.is_ascii_alphabetic());
    if is_number || is_function {
        Some(default.to_string())
    } else {
        quoted(default)
    }
}

/// Whether `check`, the condition of the `CHECK` of MariaDB column `column`,
/// lets nothing but JSON in: it is `json_valid(...)` of the column, as
/// MariaDB's `JSON` has it, or that and more.
#[must_use]
pub fn mariadb_check_is_json(check: &str, column: &str) -> bool {
    let is_json = format!("json_valid(`{}`)", column.replace('`', "``"));
    let mut terms = Vec::new();
    let (mut start, mut depth) = (0, 0);
    let mut quote = None;
    let mut chars = check.char_indices();
    while let Some((at, c)) = chars.next() {
        match (quote, c) {
            (Some('\''), '\\') => {
                chars.next();
            }
            (Some(q), _) if q == c => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '`') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth -= 1,
            (None, ' ') if depth == 0 => {
                let rest = check[at..].to_ascii_lowercase();
                if rest.starts_with(" or ") || rest.starts_with(" xor ") {
                    return false;
                }
                if rest.starts_with(" and ") {
                    terms.push(&check[start..at]);
                    start = at + " and ".len();
                }
            }
            _ => {}
        }
    }
    terms.push(&check[start..]);
    terms.iter().any(|term| term.trim() == is_json)
}

/// Whether a MySQL or MariaDB server of `version` (`SELECT VERSION()`) takes
/// a `DESC` index column but indexes it ascending: MySQL before 8.0 and
/// MariaDB before 10.8 do.
#[must_use]
pub fn mysql_ignores_index_order(version: &str) -> bool {
    // An old replication prefix: `5.5.5-10.6.12-MariaDB`.
    let is_mariadb = version.contains("MariaDB");
    let version = match version.strip_prefix("5.5.5-") {
        Some(rest) if is_mariadb => rest,
        _ => version,
    };
    let mut parts = version
        .split(|c: char| !c.is_ascii_digit())
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let release = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    release < if is_mariadb { (10, 8) } else { (8, 0) }
}

/// Whether `default`, as [`mysql_column_default`] reads it, is what MySQL
/// gives a required column of `column_type` declared without one while
/// `explicit_defaults_for_timestamp` is off: a table's first `TIMESTAMP`
/// gets `CURRENT_TIMESTAMP`, `ON UPDATE` (in `extra`) too, and the others a
/// zero time.
#[must_use]
pub fn is_implicit_mysql_default(default: &str, column_type: &str, extra: &str) -> bool {
    column_type.to_lowercase().starts_with("timestamp")
        && ((default == "CURRENT_TIMESTAMP" && extra.to_lowercase().contains("on update"))
            || default.starts_with("'0000-00-00 00:00:00"))
}

/// The default of a SQL Server column as SQL writes it, from the
/// `definition` of its constraint: without the parentheses the server puts
/// around it (`('x')`, `((0))`), a string's `N` and the point it puts after
/// a number too large for an `INT` (`((9007199254740993.))`). `None` when it
/// is `NULL`.
#[must_use]
pub fn mssql_column_default(definition: &str) -> Option<String> {
    let mut default = definition.trim();
    while let Some(inner) = strip_parentheses(default) {
        default = inner.trim();
    }
    if default.eq_ignore_ascii_case("null") {
        return None;
    }
    if default.eq_ignore_ascii_case("getdate()") {
        return Some("CURRENT_TIMESTAMP".to_string());
    }
    if let Some(number) = default.strip_suffix('.').filter(|n| is_integer(n)) {
        return Some(number.to_string());
    }
    Some(match default.strip_prefix(['N', 'n']) {
        Some(literal) if literal.starts_with('\'') => literal.to_string(),
        _ => default.to_string(),
    })
}

/// Whether `text` is digits alone, but for a sign.
fn is_integer(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// `sql` without the parentheses around it, if one pair encloses all of it.
fn strip_parentheses(sql: &str) -> Option<&str> {
    let inner = sql.strip_prefix('(')?.strip_suffix(')')?;
    let mut depth = 0;
    let mut in_quotes = false;
    for c in inner.chars() {
        match c {
            '\'' => in_quotes = !in_quotes,
            '(' if !in_quotes => depth += 1,
            ')' if !in_quotes => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    Some(inner)
}

/// `text` with its backslash escapes read: `\'`, `\\`, `\n`, ...
fn unescape_mysql(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some('Z') => out.push('\u{1a}'),
            Some(next) => out.push(next),
            None => out.push(c),
        }
    }
    out
}

/// The type in full of a SQL Server column of type `type_name`, from the
/// `max_length` (in bytes; -1 for `max`), `precision` and `scale` of
/// `sys.columns`: `nvarchar(64)`, `varbinary(max)`, `decimal(10,2)`,
/// `datetime2(7)`.
#[must_use]
pub fn mssql_column_type(
    type_name: &str,
    max_length: Option<i32>,
    precision: Option<i32>,
    scale: Option<i32>,
) -> String {
    let name = type_name.to_lowercase();
    let length = |unit: i32| match max_length {
        Some(-1) => format!("{name}(max)"),
        Some(bytes) => format!("{name}({})", bytes / unit),
        None => name.clone(),
    };
    match name.as_str() {
        "varchar" | "char" | "varbinary" | "binary" => length(1),
        "nvarchar" | "nchar" => length(2),
        "decimal" | "numeric" => match (precision, scale) {
            (Some(p), Some(s)) => format!("{name}({p},{s})"),
            _ => name,
        },
        "time" | "datetime2" | "datetimeoffset" => match scale {
            Some(s) => format!("{name}({s})"),
            None => name,
        },
        _ => name,
    }
}

// ============================================================================
// Schema Generation
// ============================================================================

/// Caller-supplied additions to the generated Prax schema text.
///
/// Lets callers (e.g. `prax db pull`) inject database-specific attribute
/// lines and blocks without the generator knowing about them.
#[derive(Debug, Clone, Default)]
pub struct RenderExtras {
    /// Extra lines per table name, rendered verbatim (the caller supplies
    /// indentation) after the model's generated attributes, before `}`.
    pub model_attributes: HashMap<String, Vec<String>>,
    /// Extra blocks appended after the views, each followed by `\n`.
    pub extra_blocks: Vec<String>,
    /// Database view names that the caller renders itself and must be skipped.
    pub skip_views: HashSet<String>,
}

/// Generate Prax schema from introspection result.
pub fn generate_prax_schema(db: &DatabaseSchema) -> String {
    generate_prax_schema_with(db, &RenderExtras::default())
}

/// Generate Prax schema from introspection result, applying [`RenderExtras`].
///
/// With default extras the output is identical to [`generate_prax_schema`].
pub fn generate_prax_schema_with(db: &DatabaseSchema, extras: &RenderExtras) -> String {
    let mut output = String::new();

    // Header comment
    output.push_str("// Generated by Prax introspection\n");
    output.push_str(&format!("// Database: {}\n\n", db.name));

    // Generate enums
    for enum_info in &db.enums {
        output.push_str(&generate_enum(enum_info));
        output.push('\n');
    }

    // Generate models
    for table in &db.tables {
        let extra = extras
            .model_attributes
            .get(&table.name)
            .map_or(&[][..], Vec::as_slice);
        output.push_str(&generate_model_with(table, db, extra));
        output.push('\n');
    }

    // Generate views
    for view in &db.views {
        if extras.skip_views.contains(&view.name) {
            continue;
        }
        output.push_str(&generate_view(view));
        output.push('\n');
    }

    // Caller-rendered blocks
    for block in &extras.extra_blocks {
        output.push_str(block);
        output.push('\n');
    }

    output
}

fn generate_enum(enum_info: &EnumInfo) -> String {
    // PascalCase the name to match the diff-source builder's
    // `to_pascal_case`, so a re-introspected source enum has the same name
    // as the one just written here (otherwise every diff proposes dropping
    // one and adding the other, forever).
    let mut output = format!("enum {} {{\n", pascal_case(&enum_info.name));
    let sanitized = sanitize_variants(&enum_info.values);
    for (raw, value) in enum_info.values.iter().zip(sanitized) {
        // `EnumVariant::db_value()` falls back to the variant name when no
        // `@map` is present — the same fallback gap `@@map` above fixes for
        // the enum's own name. Pin a raw value that needed sanitizing (e.g.
        // MySQL's `"in-progress"` -> `in_progress`), or the diff source
        // built from this enum uses the sanitized name instead of the
        // value actually stored in the database.
        if value == *raw {
            output.push_str(&format!("    {}\n", value));
        } else {
            output.push_str(&format!(
                "    {} @map(\"{}\")\n",
                value,
                escape_map_value(raw)
            ));
        }
    }
    // Always pin the real DB type name with @@map, mirroring
    // `prax_migrate::introspect::build_enum` (and `generate_model`'s
    // `@@map` for tables). `Enum::database_name()` falls back to the
    // (PascalCased) enum name when no `@@map` is present, so without this
    // a Postgres enum `user_role` would generate/diff SQL against a type
    // named `UserRole` — which doesn't exist in the live database — while
    // the real `user_role` type is left untouched.
    output.push_str(&format!(
        "    @@map(\"{}\")\n",
        escape_map_value(&enum_info.name)
    ));
    output.push_str("}\n");
    output
}

/// Sanitize each of an enum's raw values, disambiguating any that collide
/// after sanitization (e.g. `"in-progress"` and `"in_progress"` both map to
/// `in_progress`) with a numeric suffix so no enum ends up with two
/// identically-named variants.
///
/// Mirrors `prax_migrate::introspect`'s identically-named helper — both must
/// apply the same transform, in the same order, to the same
/// `EnumInfo::values`, so a re-introspected diff source's variant names
/// match what was written to disk here.
pub fn sanitize_variants(values: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::with_capacity(values.len());
    values
        .iter()
        .map(|raw| disambiguate(&sanitize_identifier(raw), |c| c.to_string(), &mut seen))
        .collect()
}

/// Append a numeric suffix to `base` until `key(candidate)` hasn't been
/// reserved in `used_keys` yet, reserving it and returning that candidate.
/// Shared by every "two different inputs must not resolve to the same
/// declared name" case in this module (and by `prax-cli`'s
/// `reserve_unique_enum_name`, since that crate already depends on this
/// one) — `key` lets a caller dedupe on a transformed form of the candidate
/// (e.g. its `PascalCase`) while still returning the untransformed one.
pub fn disambiguate(
    base: &str,
    mut key: impl FnMut(&str) -> String,
    used_keys: &mut std::collections::HashSet<String>,
) -> String {
    let mut suffix = 2;
    let mut candidate = base.to_string();
    loop {
        if used_keys.insert(key(&candidate)) {
            return candidate;
        }
        candidate = format!("{}_{}", base, suffix);
        suffix += 1;
    }
}

/// Sanitize a raw introspected value into a legal `.prax` identifier
/// (`ASCII_ALPHA (ASCII_ALPHANUMERIC | '_')*`). A MySQL enum value can be
/// arbitrary text (`"in-progress"`, `"1"`, `""`), none of which the schema
/// grammar's `identifier` rule accepts verbatim.
///
/// ⚠️ Duplicated verbatim as `prax_migrate::introspect::sanitize_identifier`
/// — `prax-migrate` depends only on `prax-schema`, not on this crate, so it
/// can't call this copy directly. Change the transform in both places, or
/// `db pull`'s written schema and `migrate dev`'s diff source will
/// sanitize the same raw value differently and churn forever.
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

/// Make a raw value safe to embed in a `.prax` string literal
/// (`@map("...")`/`@@map("...")`). Mirrors the grammar's `string_content`
/// escape rules (`\"` and `\\`, see `prax-schema`'s `escape_prax_string` —
/// duplicated here because this crate must not depend on `prax-schema`):
/// backslashes first, then quotes, so the written file parses back to the
/// exact raw value. Never substitute characters — a MySQL enum value is
/// arbitrary text and the diff source must carry it verbatim.
///
/// Public so other crates (e.g. the CLI) can reuse it instead of copying it.
pub fn escape_map_value(raw: &str) -> String {
    raw.replace('\\', "\\\\").replace('"', "\\\"")
}

fn generate_model_with(table: &TableInfo, db: &DatabaseSchema, extra_lines: &[String]) -> String {
    let all_tables = &db.tables;
    let mut output = String::new();

    // Comment
    if let Some(ref comment) = table.comment {
        for line in comment.lines() {
            output.push_str(format!("/// {line}").trim_end());
            output.push('\n');
        }
    }

    output.push_str(&format!("model {} {{\n", pascal_case(&table.name)));

    // Fields
    for col in &table.columns {
        output.push_str(&generate_field(col, &table.primary_key, &db.enums));
    }

    // Relations
    let mut used_names = table.columns.iter().map(|c| camel_case(&c.name)).collect();
    for fk in &table.foreign_keys {
        output.push_str(&generate_relation(
            &table.name,
            fk,
            all_tables,
            &mut used_names,
        ));
    }

    // Model attributes
    let attrs = generate_model_attributes(table, all_tables);
    if !attrs.is_empty() {
        output.push('\n');
        output.push_str(&attrs);
    }

    if !extra_lines.is_empty() {
        if attrs.is_empty() {
            output.push('\n');
        }
        for line in extra_lines {
            output.push_str(line);
            output.push('\n');
        }
    }

    output.push_str("}\n");
    output
}

fn generate_field(col: &ColumnInfo, primary_key: &[String], enums: &[EnumInfo]) -> String {
    let mut attrs = Vec::new();

    // Single-column primary key only; a composite key is declared once with
    // `@@id([...])` (see `generate_model_attributes`), and a per-field `@id`
    // on each member would fail schema validation.
    if primary_key.len() == 1 && primary_key.contains(&col.name) {
        attrs.push("@id".to_string());
    }

    // Auto increment
    if col.auto_increment {
        attrs.push("@auto".to_string());
    }

    // Unique
    if col.is_unique && !primary_key.contains(&col.name) {
        attrs.push("@unique".to_string());
    }

    // Default
    if let Some(ref default) = col.default
        && !col.auto_increment
    {
        let default_val = match (&col.normalized_type, default.as_str()) {
            // MySQL, SQL Server and SQLite keep a boolean as a number.
            (NormalizedType::Boolean, "1") => "true".to_string(),
            (NormalizedType::Boolean, "0") => "false".to_string(),
            (NormalizedType::Enum(name), default) => {
                enum_default(name, default, enums).unwrap_or_else(|| simplify_default(default))
            }
            _ => simplify_default(default),
        };
        attrs.push(format!("@default({})", default_val));
    }

    // Map if name differs
    let field_name = camel_case(&col.name);
    if field_name != col.name {
        attrs.push(format!("@map(\"{}\")", escape_map_value(&col.name)));
    }

    // Build type string
    let type_str = col.normalized_type.to_prax_type();
    let optional = if col.nullable { "?" } else { "" };

    let attrs_str = if attrs.is_empty() {
        String::new()
    } else {
        format!(" {}", attrs.join(" "))
    };

    format!("    {} {}{}{}\n", field_name, type_str, optional, attrs_str)
}

/// The variant of enum `name` that `default`, a string literal, is, as
/// [`generate_enum`] names it.
fn enum_default(name: &str, default: &str, enums: &[EnumInfo]) -> Option<String> {
    let value = default.trim().strip_prefix('\'')?.strip_suffix('\'')?;
    let value = value.replace("''", "'");
    let values = &enums.iter().find(|e| e.name == name)?.values;
    let i = values.iter().position(|v| *v == value)?;
    sanitize_variants(values).into_iter().nth(i)
}

/// The relation of foreign key `fk` of `table`, named unlike the fields
/// `used_names` of its model, where its name is added.
fn generate_relation(
    table: &str,
    fk: &ForeignKeyInfo,
    all_tables: &[TableInfo],
    used_names: &mut std::collections::HashSet<String>,
) -> String {
    // Find the referenced table
    let _ref_table = all_tables.iter().find(|t| t.name == fk.referenced_table);
    let ref_name = pascal_case(&fk.referenced_table);

    let base = if fk.columns.len() == 1 {
        // Derive relation name from FK column (e.g., user_id -> user)
        let col = &fk.columns[0];
        if col.ends_with("_id") {
            camel_case(&col[..col.len() - 3])
        } else {
            camel_case(&fk.referenced_table)
        }
    } else {
        camel_case(&fk.referenced_table)
    };
    // Not a column's, nor another foreign key's to the same table.
    let field_name = disambiguate(&base, str::to_string, used_names);

    let mut attrs = [format!(
        "@relation(fields: [{}], references: [{}]",
        fk.columns
            .iter()
            .map(|c| camel_case(c))
            .collect::<Vec<_>>()
            .join(", "),
        fk.referenced_columns
            .iter()
            .map(|c| camel_case(c))
            .collect::<Vec<_>>()
            .join(", ")
    )];

    // Add referential actions if not default
    if fk.on_delete != ReferentialAction::NoAction {
        attrs[0].push_str(&format!(", onDelete: {}", fk.on_delete.to_prax()));
    }
    if fk.on_update != ReferentialAction::NoAction {
        attrs[0].push_str(&format!(", onUpdate: {}", fk.on_update.to_prax()));
    }

    // The name, unless it is the one a relation without gets: the next diff
    // would give the foreign key that one.
    if !fk.name.is_empty() && fk.name != format!("fk_{table}_{}", fk.columns.join("_")) {
        attrs[0].push_str(&format!(", map: \"{}\"", escape_map_value(&fk.name)));
    }

    attrs[0].push(')');

    format!("    {} {} {}\n", field_name, ref_name, attrs.join(" "))
}

fn generate_model_attributes(table: &TableInfo, all_tables: &[TableInfo]) -> String {
    let mut output = String::new();

    // Pin the real table name whenever it differs *exactly* from the model
    // name. A case-insensitive comparison would skip `metrics` -> `Metrics`,
    // but `Model::table_name()` falls back to the model name, so the pulled
    // schema would target `"Metrics"` instead of `metrics`.
    let model_name = pascal_case(&table.name);
    if model_name != table.name {
        output.push_str(&format!(
            "    @@map(\"{}\")\n",
            escape_map_value(&table.name)
        ));
    }

    // Composite primary key
    if table.primary_key.len() > 1 {
        let fields: Vec<_> = table.primary_key.iter().map(|c| camel_case(c)).collect();
        output.push_str(&format!("    @@id([{}])\n", fields.join(", ")));
    }

    // Indexes. One a schema cannot declare (an expression key, INCLUDE
    // columns) is left out with a comment, rather than written as a
    // different index on its plain columns.
    for idx in &table.indexes {
        let expression = idx.has_expressions.then_some("a key that is an expression");
        let reason = idx.unsupported_reason().or(expression);
        if let Some(reason) = reason.filter(|_| !idx.is_primary) {
            // A unique one a foreign key references is declared by its
            // columns all the same (under its name, which migrations take
            // to be it and leave alone), so the relation references a
            // unique key and the pulled schema validates.
            let sorted = |columns: Vec<String>| {
                let mut columns = columns;
                columns.sort_unstable();
                columns
            };
            let key = sorted(idx.columns.iter().map(|c| c.name.clone()).collect());
            let referenced = idx.is_unique
                && !idx.has_expressions
                && idx.filter.is_none()
                && !key.is_empty()
                && all_tables.iter().any(|t| {
                    t.foreign_keys.iter().any(|fk| {
                        fk.referenced_table == table.name
                            && sorted(fk.referenced_columns.clone()) == key
                    })
                });
            if referenced {
                let cols: Vec<_> = idx.columns.iter().map(|c| camel_case(&c.name)).collect();
                output.push_str(&format!(
                    "    // index \"{}\" has {reason}, which a schema cannot declare: declared by \
                     its columns, as a foreign key references it; migrations leave it as it is\n\
                     \x20   @@unique([{}], map: \"{}\")\n",
                    idx.name.replace(['\n', '\r'], " "),
                    cols.join(", "),
                    escape_map_value(&idx.name)
                ));
                continue;
            }
            output.push_str(&format!(
                "    // index \"{}\" has {reason}, which a schema cannot declare: left out\n",
                idx.name.replace(['\n', '\r'], " ")
            ));
            continue;
        }
        if !idx.is_primary {
            let cols: Vec<_> = idx
                .columns
                .iter()
                .map(|c| c.to_prax(&camel_case(&c.name)))
                .collect();
            if idx.is_unique {
                output.push_str(&format!("    @@unique([{}])\n", cols.join(", ")));
            } else {
                output.push_str(&format!("    @@index([{}])\n", cols.join(", ")));
            }
        }
    }

    output
}

/// A view as a schema declares one: a `view` block (`@@materialized` for a
/// materialized one), its columns as fields (`@map` when a field's name is
/// not its column's), `@@map` when the block's name is not the view's, and
/// its definition as `@@sql`.
fn generate_view(view: &ViewInfo) -> String {
    let mut output = String::new();
    let name = pascal_case(&view.name);
    output.push_str(&format!("view {name} {{\n"));

    for col in &view.columns {
        let type_str = col.normalized_type.to_prax_type();
        let optional = if col.nullable { "?" } else { "" };
        let field = camel_case(&col.name);
        let map = if field == col.name {
            String::new()
        } else {
            format!(" @map(\"{}\")", escape_map_value(&col.name))
        };
        output.push_str(&format!("    {field} {type_str}{optional}{map}\n"));
    }

    output.push('\n');
    if name != view.name {
        output.push_str(&format!(
            "    @@map(\"{}\")\n",
            escape_map_value(&view.name)
        ));
    }
    if view.is_materialized {
        output.push_str("    @@materialized\n");
    }
    if let Some(ref def) = view.definition {
        output.push_str(&format!("    @@sql(\"{}\")\n", escape_map_value(def)));
    }

    output.push_str("}\n");
    output
}

// ============================================================================
// MongoDB Introspection
// ============================================================================

/// MongoDB collection introspection.
pub mod mongodb {
    use serde_json::Value as JsonValue;

    use super::{ColumnInfo, NormalizedType, TableInfo};

    /// Infer schema from MongoDB documents.
    #[derive(Debug, Clone, Default)]
    pub struct SchemaInferrer {
        /// Field types discovered.
        pub fields: std::collections::HashMap<String, FieldSchema>,
        /// Sample size.
        pub samples: usize,
    }

    /// Inferred field schema.
    #[derive(Debug, Clone, Default)]
    pub struct FieldSchema {
        /// Field name.
        pub name: String,
        /// Types observed.
        pub types: Vec<String>,
        /// Whether field is always present.
        pub required: bool,
        /// Nested fields (for objects).
        pub nested: Option<Box<SchemaInferrer>>,
        /// Array element type.
        pub array_type: Option<String>,
    }

    impl SchemaInferrer {
        /// Create a new inferrer.
        pub fn new() -> Self {
            Self::default()
        }

        /// Add a document sample.
        pub fn add_document(&mut self, doc: &JsonValue) {
            self.samples += 1;

            if let Some(obj) = doc.as_object() {
                for (key, value) in obj {
                    self.infer_field(key, value);
                }
            }
        }

        fn infer_field(&mut self, name: &str, value: &JsonValue) {
            let field = self
                .fields
                .entry(name.to_string())
                .or_insert_with(|| FieldSchema {
                    name: name.to_string(),
                    required: true,
                    ..Default::default()
                });

            let type_name = match value {
                JsonValue::Null => "null",
                JsonValue::Bool(_) => "boolean",
                JsonValue::Number(n) if n.is_i64() => "int",
                JsonValue::Number(n) if n.is_f64() => "double",
                JsonValue::Number(_) => "number",
                JsonValue::String(s) => {
                    // Try to detect special types
                    if s.len() == 24 && s.chars().all(|c| c.is_ascii_hexdigit()) {
                        "objectId"
                    } else if is_iso_datetime(s) {
                        "date"
                    } else {
                        "string"
                    }
                }
                JsonValue::Array(arr) => {
                    if let Some(first) = arr.first() {
                        let elem_type = match first {
                            JsonValue::Object(_) => "object",
                            JsonValue::String(_) => "string",
                            JsonValue::Number(_) => "number",
                            JsonValue::Bool(_) => "boolean",
                            _ => "mixed",
                        };
                        field.array_type = Some(elem_type.to_string());
                    }
                    "array"
                }
                JsonValue::Object(_) => {
                    // Recurse for nested objects
                    let mut nested = field.nested.take().unwrap_or_default();
                    nested.add_document(value);
                    field.nested = Some(nested);
                    "object"
                }
            };

            if !field.types.contains(&type_name.to_string()) {
                field.types.push(type_name.to_string());
            }
        }

        /// Convert to TableInfo.
        pub fn to_table_info(&self, collection_name: &str) -> TableInfo {
            let mut columns = Vec::new();

            for (name, field) in &self.fields {
                let normalized = infer_normalized_type(field);
                columns.push(ColumnInfo {
                    name: name.clone(),
                    db_type: field.types.join("|"),
                    normalized_type: normalized,
                    nullable: !field.required || field.types.contains(&"null".to_string()),
                    is_primary_key: name == "_id",
                    ..Default::default()
                });
            }

            TableInfo {
                name: collection_name.to_string(),
                columns,
                primary_key: vec!["_id".to_string()],
                ..Default::default()
            }
        }
    }

    fn infer_normalized_type(field: &FieldSchema) -> NormalizedType {
        // Pick most specific type
        if field.types.contains(&"objectId".to_string()) {
            NormalizedType::String // ObjectId maps to String
        } else if field.types.contains(&"date".to_string()) {
            NormalizedType::DateTime
        } else if field.types.contains(&"boolean".to_string()) {
            NormalizedType::Boolean
        } else if field.types.contains(&"int".to_string()) {
            NormalizedType::Int
        } else if field.types.contains(&"double".to_string())
            || field.types.contains(&"number".to_string())
        {
            NormalizedType::Double
        } else if field.types.contains(&"array".to_string()) {
            let inner = match field.array_type.as_deref() {
                Some("string") => NormalizedType::String,
                Some("number") => NormalizedType::Double,
                Some("boolean") => NormalizedType::Boolean,
                _ => NormalizedType::Json,
            };
            NormalizedType::Array(Box::new(inner))
        } else if field.types.contains(&"object".to_string()) {
            NormalizedType::Json
        } else if field.types.contains(&"string".to_string()) {
            NormalizedType::String
        } else {
            NormalizedType::Unknown(field.types.join("|"))
        }
    }

    /// Generate MongoDB collection indexes command.
    pub fn list_indexes_command(collection: &str) -> JsonValue {
        serde_json::json!({
            "listIndexes": collection
        })
    }

    /// Generate MongoDB list collections command.
    pub fn list_collections_command() -> JsonValue {
        serde_json::json!({
            "listCollections": 1
        })
    }

    /// Simple ISO datetime detection without a datetime-library dependency.
    fn is_iso_datetime(s: &str) -> bool {
        // Check for ISO 8601 format: YYYY-MM-DDTHH:MM:SS or similar
        if s.len() < 10 {
            return false;
        }

        let bytes = s.as_bytes();
        // Check YYYY-MM-DD pattern
        bytes.get(4) == Some(&b'-')
            && bytes.get(7) == Some(&b'-')
            && bytes[0..4].iter().all(|b| b.is_ascii_digit())
            && bytes[5..7].iter().all(|b| b.is_ascii_digit())
            && bytes[8..10].iter().all(|b| b.is_ascii_digit())
    }
}

// ============================================================================
// Helpers
// ============================================================================

/// Convert `snake_case` (or any `_`-delimited name) to `PascalCase`.
///
/// Idempotent on an input that's already `PascalCase` with no underscores
/// (capitalizing an already-uppercase first character is a no-op), so
/// callers that pre-derive a `PascalCase` name (e.g. the MySQL introspector
/// disambiguating a synthesized enum name against this same transform) can
/// still round-trip it through here safely.
pub fn pascal_case(s: &str) -> String {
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

/// Convert a snake_case identifier to camelCase.
///
/// A leading run of capitals (an acronym) is lowercased as a whole: `ID`
/// is `id`, `HTTP2Code` is `http2Code`, and `HTTPCode` is `httpCode` (the
/// last capital, which starts the next word, is kept).
pub fn camel_case(s: &str) -> String {
    let pascal = pascal_case(s);
    let chars: Vec<char> = pascal.chars().collect();
    let run = chars.iter().take_while(|c| c.is_uppercase()).count();
    // The run's last capital starts the next word when a lowercase letter
    // follows it (`HTTPCode`); a lone leading capital is just lowercased.
    let lowered = if run > 1 && chars.get(run).is_some_and(|c| c.is_lowercase()) {
        run - 1
    } else {
        run.max(1)
    };
    chars
        .iter()
        .enumerate()
        .flat_map(|(i, c)| {
            if i < lowered {
                c.to_lowercase().collect::<Vec<_>>()
            } else {
                vec![*c]
            }
        })
        .collect()
}

fn simplify_default(default: &str) -> String {
    // Simplify common default expressions
    let d = default.trim();

    if d.eq_ignore_ascii_case("now()") || d.eq_ignore_ascii_case("current_timestamp") {
        return "now()".to_string();
    }

    if d.starts_with("'") && d.ends_with("'") {
        let text = d[1..d.len() - 1].replace("''", "'");
        return format!("\"{}\"", escape_map_value(&text));
    }

    if d.eq_ignore_ascii_case("true") || d.eq_ignore_ascii_case("false") {
        return d.to_lowercase();
    }

    if d.parse::<i64>().is_ok() || d.parse::<f64>().is_ok() {
        return d.to_string();
    }

    format!("dbgenerated(\"{}\")", escape_map_value(d))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extras_fixture() -> DatabaseSchema {
        DatabaseSchema {
            name: "db".into(),
            tables: vec![TableInfo {
                name: "metrics".into(),
                columns: vec![ColumnInfo {
                    name: "id".into(),
                    db_type: "int4".into(),
                    ..Default::default()
                }],
                primary_key: vec!["id".into()],
                ..Default::default()
            }],
            views: vec![
                ViewInfo {
                    name: "v".into(),
                    ..Default::default()
                },
                ViewInfo {
                    name: "w".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    fn index(name: &str, columns: &[&str]) -> IndexInfo {
        IndexInfo {
            name: name.into(),
            columns: columns
                .iter()
                .map(|c| IndexColumn {
                    name: (*c).into(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    /// A unique index a schema cannot declare as it is (here a DESC
    /// column, or a storage parameter) that a foreign key references is
    /// still declared by its columns (`@@unique(..., map:)`, under its
    /// name, with a comment), so the pulled relation references a unique
    /// key; one no foreign key references is left out.
    #[test]
    fn an_unmanaged_unique_a_foreign_key_references_is_declared() {
        let mut included = index("org_code_inc", &["code"]);
        included.is_unique = true;
        included.include = vec!["a".into()];
        let mut filled = index("org_ab_fill", &["a", "b"]);
        filled.is_unique = true;
        filled.options = vec!["fillfactor=70".into()];
        let mut lonely = index("org_c_fill", &["c"]);
        lonely.is_unique = true;
        lonely.options = vec!["fillfactor=70".into()];
        let column = |name: &str| ColumnInfo {
            name: name.into(),
            normalized_type: NormalizedType::Int,
            ..Default::default()
        };
        let fk = |name: &str, columns: &[&str], referenced: &[&str]| ForeignKeyInfo {
            name: name.into(),
            columns: columns.iter().map(|c| c.to_string()).collect(),
            referenced_table: "org".into(),
            referenced_schema: None,
            referenced_columns: referenced.iter().map(|c| c.to_string()).collect(),
            on_delete: ReferentialAction::NoAction,
            on_update: ReferentialAction::NoAction,
            ..Default::default()
        };
        let db = DatabaseSchema {
            name: "db".into(),
            tables: vec![
                TableInfo {
                    name: "org".into(),
                    columns: ["id", "code", "a", "b", "c"]
                        .into_iter()
                        .map(column)
                        .collect(),
                    primary_key: vec!["id".into()],
                    indexes: vec![included, filled, lonely],
                    ..Default::default()
                },
                TableInfo {
                    name: "member".into(),
                    columns: ["id", "org_code", "x", "y"]
                        .into_iter()
                        .map(column)
                        .collect(),
                    primary_key: vec!["id".into()],
                    foreign_keys: vec![
                        fk("member_code_fk", &["org_code"], &["code"]),
                        fk("member_ab_fk", &["x", "y"], &["b", "a"]),
                    ],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let pulled = generate_prax_schema(&db);
        assert!(
            pulled.contains("    @@unique([code], map: \"org_code_inc\")\n"),
            "{pulled}"
        );
        assert!(
            pulled.contains("    @@unique([a, b], map: \"org_ab_fill\")\n"),
            "{pulled}"
        );
        assert!(
            pulled.contains(
                "// index \"org_code_inc\" has INCLUDE columns, which a \
                 schema cannot declare: declared by its columns, as a foreign key references it; \
                 migrations leave it as it is"
            ),
            "{pulled}"
        );
        assert!(!pulled.contains("map: \"org_c_fill\""), "{pulled}");
        assert!(
            pulled.contains("// index \"org_c_fill\" has storage parameters"),
            "{pulled}"
        );
    }

    /// An index's column orders are written as `sort:` and `nulls:`, the
    /// default NULLs position of a sort order left out.
    #[test]
    fn index_orders_are_pulled() {
        let mut idx = index("i", &["a", "b", "c", "due_at"]);
        for (column, order, nulls) in [
            (0, SortOrder::Desc, NullsOrder::First),
            (1, SortOrder::Desc, NullsOrder::Last),
            (2, SortOrder::Asc, NullsOrder::First),
        ] {
            idx.columns[column].order = order;
            idx.columns[column].nulls = nulls;
        }
        assert_eq!(idx.unsupported_reason(), None);
        let mut db = extras_fixture();
        db.tables[0].indexes = vec![idx];
        let pulled = generate_prax_schema(&db);
        assert!(
            pulled.contains(
                "    @@index([a(sort: Desc), b(sort: Desc, nulls: Last), c(nulls: First), dueAt])\n"
            ),
            "{pulled}"
        );
    }

    /// An expression key, INCLUDE columns, a collation and storage
    /// parameters are what a schema cannot declare; `db pull` leaves such an index
    /// out with a comment instead of writing another index.
    #[test]
    fn indexes_a_schema_cannot_declare() {
        assert_eq!(index("plain", &["a", "b"]).unsupported_reason(), None);
        let mut expression = index("expr", &["tenant_id"]);
        expression.has_expressions = true;
        assert_eq!(
            expression.unsupported_reason(),
            Some("a key that is an expression")
        );
        let mut include = index("inc", &["a"]);
        include.include = vec!["c".into()];
        assert_eq!(include.unsupported_reason(), Some("INCLUDE columns"));
        // A column with a collation other than its own (`COLLATE "C"`).
        let mut collated = index("coll", &["a"]);
        collated.columns[0].collation = Some("C".into());
        assert_eq!(
            collated.unsupported_reason(),
            Some("a column with a non-default collation")
        );
        // Storage parameters other than pgvector's (which a schema
        // declares as `m:`, `ef_construction:` and `lists:`).
        for option in ["fillfactor=70", "fastupdate=off", "deduplicate_items=off"] {
            let mut stored = index("ff", &["a"]);
            stored.options = vec!["m=16".into(), option.into()];
            assert_eq!(
                stored.unsupported_reason(),
                Some("storage parameters other than `m`, `ef_construction` and `lists`"),
                "{option}"
            );
        }
        let mut vector = index("hnsw", &["a"]);
        vector.options = vec![
            "m=16".into(),
            "ef_construction=64".into(),
            "lists=10".into(),
        ];
        assert_eq!(vector.unsupported_reason(), None);

        let mut db = extras_fixture();
        db.tables[0].columns.push(ColumnInfo {
            name: "tenant_id".into(),
            db_type: "int4".into(),
            ..Default::default()
        });
        db.tables[0].indexes = vec![expression, index("metrics_tenant", &["tenant_id"])];
        let out = generate_prax_schema(&db);
        assert!(
            out.contains("// index \"expr\" has a key that is an expression"),
            "{out}"
        );
        assert_eq!(out.matches("@@index([tenantId])").count(), 1, "{out}");
    }

    /// Each line of a table's comment is documentation, not schema text.
    #[test]
    fn a_comment_of_several_lines_is_documentation() {
        let mut db = extras_fixture();
        db.tables[0].comment = Some("one\ntwo }\r\n\nthree".into());
        let out = generate_prax_schema(&db);
        assert!(
            out.contains("/// one\n/// two }\n///\n/// three\nmodel "),
            "{out}"
        );
    }

    #[test]
    fn test_generate_with_empty_extras_is_identical() {
        let db = extras_fixture();
        assert_eq!(
            generate_prax_schema_with(&db, &RenderExtras::default()),
            generate_prax_schema(&db)
        );
    }

    #[test]
    fn test_generate_with_model_attributes() {
        let db = extras_fixture();
        let line = "    @@timescale.retention(dropAfter: \"90 days\")";
        let mut extras = RenderExtras::default();
        extras
            .model_attributes
            .insert("metrics".into(), vec![line.to_string()]);
        let out = generate_prax_schema_with(&db, &extras);
        let start = out.find("model Metrics {").unwrap();
        let end = start + out[start..].find("\n}\n").unwrap();
        assert!(out[start..end].contains(line));
    }

    #[test]
    fn test_generate_with_skip_views_and_blocks() {
        let db = extras_fixture();
        let mut extras = RenderExtras::default();
        extras.skip_views.insert("v".into());
        extras.extra_blocks.push("view Agg {\n}\n".into());
        let out = generate_prax_schema_with(&db, &extras);
        assert!(!out.contains("view V {"));
        assert!(out.contains("view W {"));
        assert!(out.ends_with("view Agg {\n}\n\n"));
    }

    #[test]
    fn test_pascal_case() {
        assert_eq!(pascal_case("user_profile"), "UserProfile");
        assert_eq!(pascal_case("id"), "Id");
        assert_eq!(pascal_case("created_at"), "CreatedAt");
    }

    #[test]
    fn test_camel_case() {
        assert_eq!(camel_case("user_profile"), "userProfile");
        assert_eq!(camel_case("created_at"), "createdAt");
        assert_eq!(camel_case("createdAt"), "createdAt");
        // A leading run of capitals (an acronym) is lowercased: all of it
        // when the name is all capitals or a digit follows, else all but
        // the capital that starts the next word.
        assert_eq!(camel_case("ID"), "id");
        assert_eq!(camel_case("URL"), "url");
        assert_eq!(camel_case("HTTPCode"), "httpCode");
        assert_eq!(camel_case("HTTP2Code"), "http2Code");
        assert_eq!(camel_case("HTTP_code"), "httpCode");
        assert_eq!(camel_case("UserID"), "userID");
        assert_eq!(camel_case("Users"), "users");
    }

    #[test]
    fn test_normalize_postgres_type() {
        assert_eq!(
            normalize_postgres_type("int4", None, None, None),
            NormalizedType::Int
        );
        assert_eq!(
            normalize_postgres_type("bigint", None, None, None),
            NormalizedType::BigInt
        );
        assert_eq!(
            normalize_postgres_type("text", None, None, None),
            NormalizedType::Text
        );
        assert_eq!(
            normalize_postgres_type("timestamptz", None, None, None),
            NormalizedType::DateTime
        );
        assert_eq!(
            normalize_postgres_type("jsonb", None, None, None),
            NormalizedType::Json
        );
        assert_eq!(
            normalize_postgres_type("uuid", None, None, None),
            NormalizedType::Uuid
        );
    }

    /// A default as each server reports it is read as the SQL that wrote it.
    #[test]
    fn a_mariadb_check_is_json_if_nothing_else_passes() {
        for (check, is_json) in [
            ("json_valid(`j`)", true),
            ("json_valid(`j`) and `j` <> '1'", true),
            ("`j` <> 'a or b' and json_valid(`j`) and `j` > 1", true),
            (r"`j` <> 'it\'s or' and json_valid(`j`)", true),
            ("json_valid(`j`) and (`j` = 1 or `j` = 2)", true),
            ("json_valid(`j`) or `j` = ''", false),
            ("json_valid(`j`) and `j` = 1 or `j` = 2", false),
            ("(json_valid(`j`) or `j` = 1) and `j` <> 2", false),
            ("json_valid(`k`) and `j` <> 1", false),
            ("`j` = ' and json_valid(`j`)'", false),
        ] {
            assert_eq!(mariadb_check_is_json(check, "j"), is_json, "{check}");
        }
        assert!(mariadb_check_is_json("json_valid(`a``b`)", "a`b"));
    }

    /// Two foreign keys to a table, and one whose name a column has, are
    /// relations of different names.
    #[test]
    fn relations_have_names_of_their_own() {
        let foreign_key = |column: &str| ForeignKeyInfo {
            name: match column {
                "a" => "fk_post_a".into(),
                _ => format!("f_{column}"),
            },
            columns: vec![column.into()],
            referenced_table: "user".into(),
            referenced_columns: vec!["id".into()],
            ..Default::default()
        };
        let column = |name: &str| ColumnInfo {
            name: name.into(),
            ..Default::default()
        };
        let table = TableInfo {
            name: "post".into(),
            columns: ["user", "a", "b", "c_id", "c"].map(column).to_vec(),
            foreign_keys: ["a", "b", "c_id"].map(foreign_key).to_vec(),
            ..Default::default()
        };
        let model = generate_model_with(&table, &DatabaseSchema::default(), &[]);
        for name in ["user_2 User ", "user_3 User ", "c_2 User "] {
            assert!(model.contains(&format!("    {name}")), "{model}");
        }
        assert!(!model.contains("fk_post_a"), "{model}");
        assert!(
            model.contains("references: [id], map: \"f_c_id\")"),
            "{model}"
        );
    }

    #[test]
    fn mysql_defaults_are_read_as_sql() {
        for (maria, extra, column_type, reported, sql) in [
            (false, "", "varchar(9)", "x", Some("'x'")),
            (false, "", "varchar(9)", "5", Some("'5'")),
            (false, "", "varchar(9)", "", Some("''")),
            (false, "", "varchar(9)", "'x'", Some("'''x'''")),
            (false, "", "varchar(9)", r"a\b", Some(r"'a\b'")),
            (
                false,
                "",
                "varchar(40)",
                "CURRENT_TIMESTAMP",
                Some("'CURRENT_TIMESTAMP'"),
            ),
            (false, "", "enum('a','b')", "a", Some("'a'")),
            (false, "", "int(11)", "-5", Some("-5")),
            (false, "", "bit(1)", "b'0'", Some("0")),
            (true, "", "bit(1)", "b'1'", Some("1")),
            (false, "", "bit(8)", "b'101'", Some("b'101'")),
            (false, "", "date", "2020-01-02", Some("'2020-01-02'")),
            (
                false,
                "",
                "timestamp",
                "2020-01-02 03:04:05",
                Some("'2020-01-02 03:04:05'"),
            ),
            (
                false,
                "",
                "timestamp",
                "CURRENT_TIMESTAMP",
                Some("CURRENT_TIMESTAMP"),
            ),
            (
                false,
                "DEFAULT_GENERATED",
                "datetime(3)",
                "CURRENT_TIMESTAMP(3)",
                Some("CURRENT_TIMESTAMP"),
            ),
            (
                false,
                "DEFAULT_GENERATED",
                "datetime",
                "now()",
                Some("CURRENT_TIMESTAMP"),
            ),
            (
                false,
                "DEFAULT_GENERATED",
                "text",
                r"_utf8mb4\'x\'",
                Some("'x'"),
            ),
            (
                false,
                "DEFAULT_GENERATED",
                "text",
                r"_utf8mb4\'it\\\'s\'",
                Some("'it''s'"),
            ),
            (
                false,
                "DEFAULT_GENERATED",
                "varchar(36)",
                "uuid()",
                Some("uuid()"),
            ),
            (true, "", "varchar(9)", "'x'", Some("'x'")),
            (true, "", "varchar(9)", r"'it\'s'", Some("'it''s'")),
            (
                true,
                "",
                "varchar(9)",
                r"'it''s \\ b\n'",
                Some("'it''s \\ b\n'"),
            ),
            (true, "", "varchar(9)", "NULL", None),
            (
                true,
                "",
                "timestamp",
                "current_timestamp()",
                Some("CURRENT_TIMESTAMP"),
            ),
            (
                true,
                "",
                "timestamp(3)",
                "current_timestamp(3)",
                Some("CURRENT_TIMESTAMP"),
            ),
            (
                true,
                "",
                "timestamp(6)",
                "current_timestamp(3)",
                Some("current_timestamp(3)"),
            ),
        ] {
            assert_eq!(
                mysql_column_default(reported, column_type, extra, maria).as_deref(),
                sql,
                "{reported}"
            );
        }
    }

    #[test]
    fn old_mysql_servers_ignore_an_index_order() {
        for (version, ignores) in [
            ("5.7.44", true),
            ("5.7.44-log", true),
            ("8.0.36", false),
            ("8.4.3", false),
            ("10.6.18-MariaDB-ubu2004", true),
            ("5.5.5-10.6.12-MariaDB-log", true),
            ("5.5.5-10.11.6-MariaDB", false),
            ("11.4.14-MariaDB-ubu2404", false),
        ] {
            assert_eq!(mysql_ignores_index_order(version), ignores, "{version}");
        }
    }

    /// The default and `ON UPDATE` of a first `TIMESTAMP`, or a zero time.
    #[test]
    fn mysql_implicit_defaults_are_told_apart() {
        let on_update = "on update CURRENT_TIMESTAMP";
        for (default, column_type, extra, implicit) in [
            ("CURRENT_TIMESTAMP", "timestamp", on_update, true),
            ("CURRENT_TIMESTAMP", "timestamp(3)", on_update, true),
            ("CURRENT_TIMESTAMP", "timestamp", "", false),
            ("CURRENT_TIMESTAMP", "datetime", on_update, false),
            ("'0000-00-00 00:00:00'", "timestamp", "", true),
            ("'2020-01-01 00:00:00'", "timestamp", "", false),
        ] {
            assert_eq!(
                is_implicit_mysql_default(default, column_type, extra),
                implicit,
                "{default} {column_type} {extra}"
            );
        }
    }

    /// SQL Server puts parentheses around a default, two around a number.
    #[test]
    fn mssql_defaults_are_read_as_sql() {
        for (definition, sql) in [
            ("('x')", Some("'x'")),
            ("((9007199254740993.))", Some("9007199254740993")),
            ("((-9007199254740993.))", Some("-9007199254740993")),
            ("('5.')", Some("'5.'")),
            ("((1.5))", Some("1.5")),
            ("(N'x')", Some("'x'")),
            ("('it''s (b)')", Some("'it''s (b)'")),
            ("(')')", Some("')'")),
            ("((-5))", Some("-5")),
            ("(getdate())", Some("CURRENT_TIMESTAMP")),
            ("(newid())", Some("newid()")),
            ("((1)+(2))", Some("(1)+(2)")),
            ("(NULL)", None),
        ] {
            assert_eq!(
                mssql_column_default(definition).as_deref(),
                sql,
                "{definition}"
            );
        }
    }

    /// What a column's definition says besides its type, nullability and
    /// default; nothing can be said again of a generated one.
    #[test]
    fn mysql_options_restate_a_column() {
        for (extra, collation, comment, options) in [
            ("", None, Some(""), Some("")),
            ("DEFAULT_GENERATED", None, None, Some("")),
            ("auto_increment", None, None, Some("AUTO_INCREMENT")),
            (
                "DEFAULT_GENERATED on update CURRENT_TIMESTAMP(3)",
                None,
                None,
                Some("ON UPDATE CURRENT_TIMESTAMP(3)"),
            ),
            (
                "",
                Some("utf8mb4_bin"),
                Some("it's"),
                Some("COLLATE utf8mb4_bin COMMENT 'it''s'"),
            ),
            ("STORED GENERATED", None, None, None),
        ] {
            assert_eq!(
                mysql_column_options(extra, collation, comment, None).as_deref(),
                options,
                "{extra}"
            );
        }
    }

    /// `sys.columns` counts bytes, two a character for the `n` types, and
    /// says `max` as -1.
    #[test]
    fn sql_server_types_are_spelled_in_full() {
        for (name, length, precision, scale, full) in [
            ("varchar", 64, 0, 0, "varchar(64)"),
            ("nvarchar", 128, 0, 0, "nvarchar(64)"),
            ("nvarchar", -1, 0, 0, "nvarchar(max)"),
            ("varbinary", -1, 0, 0, "varbinary(max)"),
            ("nchar", 16, 0, 0, "nchar(8)"),
            ("decimal", 9, 10, 2, "decimal(10,2)"),
            ("time", 4, 12, 3, "time(3)"),
            ("datetime2", 8, 27, 7, "datetime2(7)"),
            ("int", 4, 10, 0, "int"),
            ("money", 8, 19, 4, "money"),
        ] {
            assert_eq!(
                mssql_column_type(name, Some(length), Some(precision), Some(scale)),
                full
            );
        }
    }

    /// A user-defined Postgres type (enum, domain, composite) keeps the
    /// case Postgres stores it in: `"Role"` and `role` are different types,
    /// and introspected enums are matched by their exact name.
    #[test]
    fn test_normalize_postgres_type_keeps_user_defined_case() {
        assert_eq!(
            normalize_type(DatabaseType::PostgreSQL, "Role", None, None, None),
            NormalizedType::Unknown("Role".to_string())
        );
        assert_eq!(
            normalize_type(DatabaseType::PostgreSQL, "role", None, None, None),
            NormalizedType::Unknown("role".to_string())
        );
        assert_eq!(
            normalize_type(DatabaseType::PostgreSQL, "Role[]", None, None, None),
            NormalizedType::Array(Box::new(NormalizedType::Unknown("Role".to_string())))
        );
        // Built-in names still match case-insensitively.
        assert_eq!(
            normalize_type(DatabaseType::PostgreSQL, "INT4", None, None, None),
            NormalizedType::Int
        );
    }

    /// PostgreSQL reports an array column as `data_type = "ARRAY"` with the
    /// array type's udt name, the element's name prefixed by `_` (`_int4`,
    /// `_Role`): it normalizes to an array of the element, user-defined
    /// element names keeping their case. A user-defined type whose own name
    /// starts with `_` is not an array.
    #[test]
    fn test_postgres_array_udt_names_normalize_to_arrays() {
        let normalize = |data_type: &str, udt: &str| {
            normalize_type(
                DatabaseType::PostgreSQL,
                &postgres_column_type(data_type, udt),
                None,
                None,
                None,
            )
        };
        assert_eq!(
            normalize("ARRAY", "_int4"),
            NormalizedType::Array(Box::new(NormalizedType::Int))
        );
        assert_eq!(
            normalize("ARRAY", "_text"),
            NormalizedType::Array(Box::new(NormalizedType::Text))
        );
        assert_eq!(
            normalize("ARRAY", "_Role"),
            NormalizedType::Array(Box::new(NormalizedType::Unknown("Role".to_string())))
        );
        assert_eq!(
            normalize("ARRAY", "__status"),
            NormalizedType::Array(Box::new(NormalizedType::Unknown("_status".to_string())))
        );
        assert_eq!(
            normalize("USER-DEFINED", "_status"),
            NormalizedType::Unknown("_status".to_string())
        );
        assert_eq!(normalize("integer", "int4"), NormalizedType::Int);
        assert_eq!(
            NormalizedType::Array(Box::new(NormalizedType::Int)).to_prax_type(),
            "Int[]"
        );
    }

    #[test]
    fn test_normalize_mysql_type() {
        assert_eq!(
            normalize_mysql_type("int", None, None, None),
            NormalizedType::Int
        );
        assert_eq!(
            normalize_mysql_type("varchar", Some(255), None, None),
            NormalizedType::VarChar { length: Some(255) }
        );
        assert_eq!(
            normalize_mysql_type("datetime", None, None, None),
            NormalizedType::DateTime
        );
    }

    #[test]
    fn test_parse_mysql_enum_values() {
        assert_eq!(
            parse_mysql_enum_values("enum('active','inactive')"),
            vec!["active".to_string(), "inactive".to_string()]
        );
        assert_eq!(
            parse_mysql_enum_values("enum('it''s ok','plain')"),
            vec!["it's ok".to_string(), "plain".to_string()]
        );
        assert_eq!(
            parse_mysql_enum_values("enum('solo')"),
            vec!["solo".to_string()]
        );
        // Values may contain a literal comma; the parser tracks quotes
        // rather than splitting on ',', so this must not be split in two.
        assert_eq!(
            parse_mysql_enum_values("enum('a,b','c')"),
            vec!["a,b".to_string(), "c".to_string()]
        );
        // COLUMN_TYPE's `enum` keyword is matched case-insensitively.
        assert_eq!(
            parse_mysql_enum_values("ENUM('active')"),
            vec!["active".to_string()]
        );
        // Must not panic on non-ASCII input whose byte length happens to be
        // >= 5 but has no char boundary at byte offset 5.
        assert_eq!(parse_mysql_enum_values("日本語"), Vec::<String>::new());
        assert_eq!(parse_mysql_enum_values("日本"), Vec::<String>::new());
        assert_eq!(parse_mysql_enum_values(""), Vec::<String>::new());
    }

    #[test]
    fn test_sanitize_identifier() {
        assert_eq!(sanitize_identifier("active"), "active");
        assert_eq!(sanitize_identifier("in-progress"), "in_progress");
        assert_eq!(sanitize_identifier("1"), "V1");
        assert_eq!(sanitize_identifier(""), "V");
    }

    #[test]
    fn test_escape_map_value() {
        assert_eq!(escape_map_value("plain"), "plain");
        // Lossless backslash escapes — the `.prax` grammar supports `\"`
        // and `\\`, so the value must survive a generate→parse round-trip
        // instead of being silently substituted.
        assert_eq!(escape_map_value("say \"hi\""), "say \\\"hi\\\"");
        assert_eq!(escape_map_value("a\\b"), "a\\\\b");
    }

    #[test]
    fn test_sanitize_variants_disambiguates_collisions() {
        let raw = vec![
            "in-progress".to_string(),
            "in_progress".to_string(),
            "done".to_string(),
        ];
        assert_eq!(
            sanitize_variants(&raw),
            vec![
                "in_progress".to_string(),
                "in_progress_2".to_string(),
                "done".to_string(),
            ]
        );
    }

    #[test]
    fn test_enum_to_prax_type_matches_generate_enum_declaration() {
        let enum_info = EnumInfo {
            name: "users_status".to_string(),
            schema: None,
            values: vec!["active".to_string()],
        };
        let declared = generate_enum(&enum_info);
        assert!(declared.starts_with("enum UsersStatus {"));
        // `@@map` pins the real DB type name so a diff/migration targets
        // `users_status`, not the PascalCased `UsersStatus` (which doesn't
        // exist in the live database).
        assert!(declared.contains("@@map(\"users_status\")"));
        assert_eq!(
            NormalizedType::Enum("users_status".to_string()).to_prax_type(),
            "UsersStatus"
        );
    }

    #[test]
    fn test_generate_enum_pins_sanitized_variant_values_with_map() {
        let enum_info = EnumInfo {
            name: "task_status".to_string(),
            schema: None,
            values: vec!["in-progress".to_string(), "done".to_string()],
        };
        let declared = generate_enum(&enum_info);
        // A value that needed sanitizing gets `@map` with the real value...
        assert!(declared.contains("in_progress @map(\"in-progress\")"));
        // ...one that didn't need it (already a legal identifier) doesn't.
        assert!(declared.contains("    done\n"));
        assert!(!declared.contains("done @map"));
    }

    #[test]
    fn test_generate_enum_escapes_embedded_quotes_in_map_value() {
        // The `.prax` grammar supports `\"`/`\\` escapes, so a MySQL enum
        // value containing `"` must be escaped — never substituted — or
        // the written file parses back to a different value. Must emit a
        // parseable file.
        let enum_info = EnumInfo {
            name: "task_status".to_string(),
            schema: None,
            values: vec!["say \"hi\"".to_string(), "a\\b".to_string()],
        };
        let declared = generate_enum(&enum_info);
        assert!(declared.contains("@map(\"say \\\"hi\\\"\")"));
        assert!(declared.contains("@map(\"a\\\\b\")"));
    }

    #[test]
    fn test_referential_action() {
        assert_eq!(
            ReferentialAction::from_str("CASCADE"),
            ReferentialAction::Cascade
        );
        assert_eq!(
            ReferentialAction::from_str("SET NULL"),
            ReferentialAction::SetNull
        );
        assert_eq!(
            ReferentialAction::from_str("NO ACTION"),
            ReferentialAction::NoAction
        );
    }

    #[test]
    fn test_generate_simple_model() {
        let table = TableInfo {
            name: "users".to_string(),
            columns: vec![
                ColumnInfo {
                    name: "id".to_string(),
                    normalized_type: NormalizedType::Int,
                    auto_increment: true,
                    ..Default::default()
                },
                ColumnInfo {
                    name: "email".to_string(),
                    normalized_type: NormalizedType::String,
                    is_unique: true,
                    ..Default::default()
                },
                ColumnInfo {
                    name: "created_at".to_string(),
                    normalized_type: NormalizedType::DateTime,
                    nullable: true,
                    default: Some("now()".to_string()),
                    ..Default::default()
                },
            ],
            primary_key: vec!["id".to_string()],
            ..Default::default()
        };

        let schema = generate_model_with(&table, &DatabaseSchema::default(), &[]);
        assert!(schema.contains("model Users"));
        // `Users` != `users`, so the real table name must be pinned.
        assert!(schema.contains("@@map(\"users\")"));
        assert!(schema.contains("id Int @id @auto"));
        assert!(schema.contains("email String @unique"));
        assert!(schema.contains("createdAt DateTime?"));
    }

    #[test]
    fn test_lowercase_single_word_table_pins_map() {
        let table = TableInfo {
            name: "metrics".to_string(),
            columns: vec![ColumnInfo {
                name: "id".to_string(),
                ..Default::default()
            }],
            primary_key: vec!["id".to_string()],
            ..Default::default()
        };
        let schema = generate_model_with(&table, &DatabaseSchema::default(), &[]);
        assert!(schema.contains("model Metrics"));
        assert!(schema.contains("@@map(\"metrics\")"));
    }

    #[test]
    fn test_simplify_default() {
        assert_eq!(simplify_default("NOW()"), "now()");
        assert_eq!(simplify_default("CURRENT_TIMESTAMP"), "now()");
        assert_eq!(simplify_default("'hello'"), "\"hello\"");
        // String defaults are `.prax` string literals: embedded quotes and
        // backslashes must be escaped, not emitted raw.
        assert_eq!(simplify_default("'say \"hi\"'"), "\"say \\\"hi\\\"\"");
        assert_eq!(simplify_default("42"), "42");
        assert_eq!(simplify_default("true"), "true");
    }

    /// A view is written as the schema declares one: `view` (with
    /// `@@materialized`), mapped fields, `@@map` and `@@sql`.
    #[test]
    fn test_generate_view_is_a_schema_view() {
        let view = ViewInfo {
            name: "order_totals".into(),
            definition: Some("SELECT \"total_cents\" FROM orders".into()),
            is_materialized: true,
            columns: vec![ColumnInfo {
                name: "total_cents".into(),
                normalized_type: NormalizedType::Int,
                nullable: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let out = generate_view(&view);
        assert!(!out.contains("materializedView"), "{out}");
        for expected in [
            "view OrderTotals {",
            "totalCents Int? @map(\"total_cents\")",
            "@@map(\"order_totals\")",
            "@@materialized",
            "@@sql(\"SELECT \\\"total_cents\\\" FROM orders\")",
        ] {
            assert!(out.contains(expected), "{expected}:\n{out}");
        }
    }

    #[test]
    fn test_queries_tables() {
        let pg = queries::tables_query(DatabaseType::PostgreSQL, Some("public"));
        assert!(pg.contains("information_schema.tables"));
        assert!(pg.contains("public"));

        let mysql = queries::tables_query(DatabaseType::MySQL, None);
        assert!(mysql.contains("information_schema.tables"));

        let sqlite = queries::tables_query(DatabaseType::SQLite, None);
        assert!(sqlite.contains("sqlite_master"));
    }

    /// PostgreSQL's tables, views and enums leave out what an extension
    /// created (`pg_depend` `deptype = 'e'`).
    #[test]
    fn postgres_queries_leave_out_extension_members() {
        let member = "ext_member.deptype = 'e'";
        let tables = queries::tables_query(DatabaseType::PostgreSQL, Some("app"));
        assert!(
            tables.contains(member) && tables.contains("'pg_class'"),
            "{tables}"
        );
        let enums = queries::enums_query(Some("app"));
        assert!(
            enums.contains(member) && enums.contains("'pg_type'"),
            "{enums}"
        );
        let views = queries::views_query(DatabaseType::PostgreSQL, Some("app"));
        assert_eq!(views.matches(member).count(), 2, "{views}");
        // The others have no extensions.
        assert!(!queries::tables_query(DatabaseType::MySQL, None).contains(member));
    }

    #[test]
    fn test_escape_literal() {
        assert_eq!(escape_literal("public"), "public");
        assert_eq!(escape_literal("o'brien"), "o''brien");
        assert_eq!(
            escape_literal("'; DROP TABLE users; --"),
            "''; DROP TABLE users; --"
        );
    }

    #[test]
    fn test_queries_escape_interpolated_names() {
        // SQLite PRAGMA takes the table name as a string literal.
        let sql = queries::columns_query(DatabaseType::SQLite, "we'ird", None);
        assert!(sql.contains("PRAGMA table_info('we''ird')"), "got: {sql}");

        // MySQL / PostgreSQL schema filters.
        let sql = queries::tables_query(DatabaseType::MySQL, Some("my'schema"));
        assert!(
            sql.contains("AND table_schema = 'my''schema'"),
            "got: {sql}"
        );
        let sql = queries::tables_query(DatabaseType::PostgreSQL, Some("my'schema"));
        assert!(sql.contains("table_schema = 'my''schema'"), "got: {sql}");
    }

    mod mongodb_tests {
        use super::super::mongodb::*;

        #[test]
        fn test_schema_inferrer() {
            let mut inferrer = SchemaInferrer::new();

            inferrer.add_document(&serde_json::json!({
                "_id": "507f1f77bcf86cd799439011",
                "name": "Alice",
                "age": 30,
                "active": true
            }));

            inferrer.add_document(&serde_json::json!({
                "_id": "507f1f77bcf86cd799439012",
                "name": "Bob",
                "age": 25,
                "active": false,
                "email": "bob@example.com"
            }));

            let table = inferrer.to_table_info("users");
            assert_eq!(table.name, "users");
            assert!(table.columns.iter().any(|c| c.name == "_id"));
            assert!(table.columns.iter().any(|c| c.name == "name"));
            assert!(table.columns.iter().any(|c| c.name == "age"));
        }
    }
}
