//! Steps of a multi-step migration.

use serde::{Deserialize, Serialize};

use crate::file::compute_checksum;

/// One step of a migration, executed in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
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
#[non_exhaustive]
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

    /// The SQL this step runs as one batch: the SQL text of a `Sql` step,
    /// the joined `DROP ... IF EXISTS` statements of a `DropLegacy` step.
    /// `None` for a `Rust` step, which runs a registered function instead.
    pub fn sql_batch(&self) -> Option<String> {
        match self {
            Self::Sql { sql, .. } => Some(sql.clone()),
            Self::DropLegacy { objects, .. } => Some(
                objects
                    .iter()
                    .map(LegacyObject::drop_sql)
                    .collect::<Vec<_>>()
                    .join(";\n"),
            ),
            Self::Rust { .. } => None,
        }
    }

    /// Checksum of this individual step's content, used to detect changes to
    /// already-applied steps when resuming a partially applied migration.
    ///
    /// SQL steps hash their SQL text; Rust steps hash their registered name;
    /// drop-legacy steps hash the rendered `DROP` statements.
    pub fn checksum(&self) -> String {
        match self {
            Self::Sql { sql, .. } => compute_checksum(sql),
            Self::Rust { name, .. } => compute_checksum(name),
            Self::DropLegacy { objects, .. } => {
                let rendered: Vec<String> = objects.iter().map(LegacyObject::drop_sql).collect();
                compute_checksum(&rendered.join(";\n"))
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::compute_checksum;

    #[test]
    fn sql_step_checksum_is_checksum_of_sql() {
        let step = MigrationStep::Sql {
            name: "01.sql".into(),
            sql: "SELECT 1;".into(),
            transactional: true,
        };
        assert_eq!(step.checksum(), compute_checksum("SELECT 1;"));
    }

    #[test]
    fn rust_step_checksum_depends_on_name() {
        let a = MigrationStep::Rust {
            name: "a".into(),
            transactional: true,
        };
        let b = MigrationStep::Rust {
            name: "b".into(),
            transactional: true,
        };
        assert_eq!(a.checksum(), a.clone().checksum());
        assert_ne!(a.checksum(), b.checksum());
    }

    #[test]
    fn drop_legacy_step_checksum_depends_on_rendered_sql() {
        let trigger = |name: &str| MigrationStep::DropLegacy {
            objects: vec![LegacyObject::Trigger {
                name: name.into(),
                table: "t".into(),
                schema: None,
            }],
            transactional: true,
        };
        assert_eq!(trigger("x").checksum(), trigger("x").checksum());
        assert_ne!(trigger("x").checksum(), trigger("y").checksum());
    }
}
