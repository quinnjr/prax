//! Prisma-specific type definitions for parsing.

use serde::{Deserialize, Serialize};

/// Opaque identifier for a `.prisma` source file when importing multi-file
/// Prisma schemas. Parallel to (but deliberately distinct from)
/// `prax_schema::SourceId`.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Ord, PartialOrd, Serialize, Deserialize)]
pub struct PrismaSourceId(pub u32);

/// Prisma datasource configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrismaDatasource {
    /// The provider name (postgresql, mysql, sqlite, etc.).
    pub provider: String,
    /// The database connection URL.
    pub url: String,
    /// Source file this datasource was parsed from (None for single-file path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<PrismaSourceId>,
}

/// Prisma model definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrismaModel {
    /// Model name.
    pub name: String,
    /// Model fields.
    pub fields: Vec<PrismaField>,
    /// Model-level attributes (@@id, @@index, etc.).
    pub attributes: Vec<PrismaModelAttribute>,
    /// Documentation comment.
    pub documentation: Option<String>,
    /// Source file this model was parsed from (None for single-file path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<PrismaSourceId>,
}

/// Prisma field definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrismaField {
    /// Field name.
    pub name: String,
    /// Field type.
    pub field_type: PrismaFieldType,
    /// Whether the field is optional.
    pub is_optional: bool,
    /// Whether the field is a list.
    pub is_list: bool,
    /// Field-level attributes (@id, @unique, @default, etc.).
    pub attributes: Vec<PrismaFieldAttribute>,
    /// Documentation comment.
    pub documentation: Option<String>,
}

/// Prisma field type.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum PrismaFieldType {
    /// String type.
    String,
    /// Boolean type.
    Boolean,
    /// Int type.
    Int,
    /// BigInt type.
    BigInt,
    /// Float type.
    Float,
    /// Decimal type.
    Decimal,
    /// DateTime type.
    DateTime,
    /// Json type.
    Json,
    /// Bytes type.
    Bytes,
    /// Custom type (enum or model reference).
    Custom(String),
}

/// Prisma field attribute.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PrismaFieldAttribute {
    /// @id attribute.
    Id,
    /// @unique attribute.
    Unique {
        /// Custom constraint name.
        map: Option<String>,
        /// Whether `sort: Desc` is given.
        descending: bool,
    },
    /// @default attribute.
    Default(PrismaDefaultValue),
    /// @map attribute.
    Map(String),
    /// @relation attribute.
    Relation {
        /// Relation name.
        name: Option<String>,
        /// Fields in this model.
        fields: Option<Vec<String>>,
        /// References in the related model.
        references: Option<Vec<String>>,
        /// On delete action.
        on_delete: Option<String>,
        /// On update action.
        on_update: Option<String>,
        /// Custom foreign key constraint name.
        map: Option<String>,
    },
    /// @updatedAt attribute.
    UpdatedAt,
}

/// Prisma default value.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PrismaDefaultValue {
    /// Literal value.
    Literal(String),
    /// Function call (autoincrement(), now(), uuid(), etc.).
    Function(String),
}

/// A field of `@@id`, `@@unique` or `@@index`, with its sort order:
/// `createdAt(sort: Desc)`. Its other options (`length:`, `ops:`) are not
/// read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrismaIndexField {
    /// Field name.
    pub name: String,
    /// Whether it sorts descending (`sort: Desc`).
    pub descending: bool,
}

/// Prisma model-level attribute.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PrismaModelAttribute {
    /// @@id attribute (composite primary key).
    Id {
        /// Fields in the primary key.
        fields: Vec<String>,
        /// Name of the constraint in the database (`map:`).
        map: Option<String>,
    },
    /// @@unique attribute.
    Unique {
        /// Fields in the unique constraint.
        fields: Vec<PrismaIndexField>,
        /// Name of the constraint.
        name: Option<String>,
        /// Name of the constraint in the database (`map:`).
        map: Option<String>,
    },
    /// @@index attribute.
    Index {
        /// Fields in the index.
        fields: Vec<PrismaIndexField>,
        /// Name of the index.
        name: Option<String>,
        /// Name of the index in the database (`map:`).
        map: Option<String>,
    },
    /// @@map attribute.
    Map(String),
}

/// Prisma enum definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrismaEnum {
    /// Enum name.
    pub name: String,
    /// Enum values.
    pub values: Vec<String>,
    /// Documentation comment.
    pub documentation: Option<String>,
    /// Source file this enum was parsed from (None for single-file path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<PrismaSourceId>,
}

/// Complete Prisma schema.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PrismaSchema {
    /// Datasource configuration.
    pub datasource: Option<PrismaDatasource>,
    /// Models.
    pub models: Vec<PrismaModel>,
    /// Enums.
    pub enums: Vec<PrismaEnum>,
}
