//! Steps of a multi-step migration.

use serde::{Deserialize, Serialize};

/// One step of a migration, executed in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MigrationStep {
    /// A SQL script read from a file in the migration directory.
    Sql {
        /// Step name (the file name relative to the migration directory).
        name: String,
        /// SQL text.
        sql: String,
        /// Whether the step runs inside a transaction.
        transactional: bool,
    },
    /// A Rust function registered by the application, referenced by name.
    Rust {
        /// Name of the registered function.
        name: String,
        /// Whether the step runs inside a transaction.
        transactional: bool,
    },
    /// Drop legacy database objects (triggers, functions).
    DropLegacy {
        /// Objects to drop.
        objects: Vec<LegacyObject>,
        /// Whether the step runs inside a transaction.
        transactional: bool,
    },
}

/// A legacy database object removed by a [`MigrationStep::DropLegacy`] step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LegacyObject {
    /// A trigger on a table.
    Trigger {
        /// Trigger name.
        name: String,
        /// Table the trigger is attached to.
        table: String,
        /// Optional schema of the table.
        schema: Option<String>,
    },
    /// A function.
    Function {
        /// Function name.
        name: String,
        /// Argument type list, e.g. `"integer, text"` (empty for none).
        args: String,
        /// Optional schema of the function.
        schema: Option<String>,
    },
}

impl MigrationStep {
    /// The step's name.
    pub fn name(&self) -> &str {
        match self {
            Self::Sql { name, .. } | Self::Rust { name, .. } => name,
            Self::DropLegacy { .. } => "drop_legacy",
        }
    }

    /// Whether the step runs inside a transaction.
    pub fn transactional(&self) -> bool {
        match self {
            Self::Sql { transactional, .. }
            | Self::Rust { transactional, .. }
            | Self::DropLegacy { transactional, .. } => *transactional,
        }
    }
}

/// Quote an identifier, doubling any embedded `"`.
fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn qualified(schema: Option<&str>, name: &str) -> String {
    match schema {
        Some(schema) => format!("{}.{}", quote_ident(schema), quote_ident(name)),
        None => quote_ident(name),
    }
}

impl LegacyObject {
    /// The `DROP ... IF EXISTS` statement for this object.
    pub fn drop_sql(&self) -> String {
        match self {
            Self::Trigger {
                name,
                table,
                schema,
            } => format!(
                "DROP TRIGGER IF EXISTS {} ON {}",
                quote_ident(name),
                qualified(schema.as_deref(), table)
            ),
            Self::Function { name, args, schema } => format!(
                "DROP FUNCTION IF EXISTS {}({})",
                qualified(schema.as_deref(), name),
                args
            ),
        }
    }
}
