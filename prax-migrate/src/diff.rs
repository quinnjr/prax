//! Schema diffing for generating migrations.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use prax_schema::Schema;
use prax_schema::ast::{
    Field, FieldType, GeneratedAttribute, IndexKey, IndexOrder, IndexType, Model, VectorOps, View,
};
use prax_schema::expr::SqlExpr;

use crate::canonical::{CanonicalForms, CanonicalKind, CanonicalRequest, TableChange};
use crate::checks::{
    CheckDiff, CheckRename, Misread, RenamedValues, Unread, columns_of, compared,
    condition_declaration, declared_checks, keep_unsayable_checks, key_declaration, pair_checks,
    uses_column, with_renamed_values,
};
use crate::dialect::SqlBackend;
use crate::error::{MigrateResult, MigrationError};
use crate::expr::{Type, mentions, normalized, parse_catalog, with_renamed_literals};
use crate::procedure::{
    ProcedureDefinition, ProcedureDiff, ProcedureDiffer, ProcedureLanguage, Volatility,
};
use crate::timescale::{
    TimescaleCatalog, TimescaleChangeKind, TimescaleDiff, diff_timescale, opts_into_timescale,
};

/// A diff between two schemas.
#[derive(Debug, Clone, Default)]
pub struct SchemaDiff {
    /// PostgreSQL extensions to create.
    pub create_extensions: Vec<ExtensionDiff>,
    /// PostgreSQL extensions to drop.
    pub drop_extensions: Vec<String>,
    /// Models to create.
    pub create_models: Vec<ModelDiff>,
    /// Models to drop.
    pub drop_models: Vec<String>,
    /// Models to alter.
    pub alter_models: Vec<ModelAlterDiff>,
    /// Enums to create.
    pub create_enums: Vec<EnumDiff>,
    /// Enums to drop.
    pub drop_enums: Vec<String>,
    /// Enums to alter.
    pub alter_enums: Vec<EnumAlterDiff>,
    /// Sequences to create.
    pub create_sequences: Vec<SequenceDiff>,
    /// Sequences to drop (destructive: the place of each is lost).
    pub drop_sequences: Vec<String>,
    /// Sequences to alter: (as the database has it, as the schema does).
    pub alter_sequences: Vec<(SequenceDiff, SequenceDiff)>,
    /// Views to create.
    pub create_views: Vec<ViewDiff>,
    /// Views to drop.
    pub drop_views: Vec<String>,
    /// Views to alter (recreate with new definition).
    pub alter_views: Vec<ViewDiff>,
    /// Existing views whose definition is the schema's though the SQL
    /// differs as written (prax's record of it, in the view's comment, is
    /// missing or stale, or the schema's SQL was reworded): only their
    /// comment is written again (its text kept, then the record).
    pub record_views: Vec<ViewDiff>,
    /// Indexes to create.
    pub create_indexes: Vec<IndexDiff>,
    /// Indexes to drop.
    pub drop_indexes: Vec<IndexDiff>,
    /// The indexes to drop of the materialized views kept as they are: one
    /// the schema does not declare (destructive: `migrate dev` holds it
    /// back without `--allow-destructive`), or one it declares changed
    /// (also in `create_indexes`). Dropped with `DROP INDEX` alone: a
    /// materialized view has no constraints.
    pub drop_view_indexes: Vec<IndexDiff>,
    /// Procedure changes.
    pub procedures: Option<ProcedureDiff>,
    /// TimescaleDB changes (hypertables, columnstore, retention, continuous
    /// aggregates).
    pub timescale: TimescaleDiff,
    /// Warnings about differences the diff leaves alone, e.g. a column of a
    /// type prax cannot change that the schema declares with another type.
    /// [`SqlDialect::generate_migration`](crate::SqlDialect::generate_migration)
    /// carries them into [`MigrationSql::warnings`](crate::MigrationSql::warnings).
    pub warnings: Vec<String>,
    /// The tables of a MariaDB database, new ones too, that have a required
    /// `TIMESTAMP` without a default, when it is of a release where a statement can be
    /// run with `explicit_defaults_for_timestamp` on: without, a change of
    /// the table, whatever it is, may give that column a default.
    pub explicit_timestamps: Vec<String>,
    /// What the database's existing views read, when known
    /// ([`SchemaDiffer::with_view_dependencies`]): the views dropped (and
    /// the old form of those recreated) are dropped in an order where a
    /// view goes before the views it reads, none with `CASCADE`.
    pub view_dependencies: Vec<ViewDependency>,
}

/// A sequence and everything it sets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceDiff {
    /// Database name.
    pub name: String,
    /// What it sets.
    pub options: prax_schema::ast::SequenceOptions,
}

impl SequenceDiff {
    /// Whether no value of `old` is one of its own.
    pub(crate) fn starts_again_after(&self, old: &Self) -> bool {
        self.options.min > old.options.max || self.options.max < old.options.min
    }
}

/// Diff for PostgreSQL extensions.
#[derive(Debug, Clone)]
pub struct ExtensionDiff {
    /// Extension name.
    pub name: String,
    /// Optional schema to install into.
    pub schema: Option<String>,
    /// Optional version.
    pub version: Option<String>,
}

impl SchemaDiff {
    /// Check if there are any differences.
    pub fn is_empty(&self) -> bool {
        self.create_extensions.is_empty()
            && self.drop_extensions.is_empty()
            && self.create_models.is_empty()
            && self.drop_models.is_empty()
            && self.alter_models.is_empty()
            && self.create_enums.is_empty()
            && self.drop_enums.is_empty()
            && self.alter_enums.is_empty()
            && self.create_sequences.is_empty()
            && self.drop_sequences.is_empty()
            && self.alter_sequences.is_empty()
            && self.create_views.is_empty()
            && self.drop_views.is_empty()
            && self.alter_views.is_empty()
            && self.record_views.is_empty()
            && self.create_indexes.is_empty()
            && self.drop_indexes.is_empty()
            && self.drop_view_indexes.is_empty()
            && self.procedures.as_ref().is_none_or(|p| p.is_empty())
            && self.timescale.is_empty()
    }

    /// Remove every gated TimescaleDB change and what is coupled to it.
    ///
    /// Drops the gated entries of `timescale.changes`, the `create_views`
    /// entries a stripped aggregate set hands off, and the column alters and
    /// drops that force a stripped recreation (`alter_models` entries left
    /// empty are removed). Returns one note per stripped change, in change
    /// order. A stripped aggregate set that creates aggregates also reports
    /// that their refresh policy and `materializedOnly` values are deferred.
    pub fn strip_timescale_gated(&mut self) -> Vec<String> {
        let mut notes = Vec::new();
        let mut handoffs: Vec<String> = Vec::new();
        let mut coupled: Vec<(String, String)> = Vec::new();

        let changes = std::mem::take(&mut self.timescale.changes);
        for change in changes {
            if !change.gated {
                self.timescale.changes.push(change);
                continue;
            }
            let mut note = change.note.unwrap_or_default();
            if let TimescaleChangeKind::AggregateSet(set) = &change.kind {
                if !set.create.is_empty() {
                    note = append_sentence(
                        &note,
                        "The recreated aggregates' new refresh-policy and materializedOnly \
                         values are deferred with it",
                    );
                }
                handoffs.extend(set.handoff_views.iter().cloned());
                coupled.extend(set.coupled_columns.iter().cloned());
            }
            notes.push(note);
        }

        // Hand-offs are database view names.
        self.create_views
            .retain(|v| !handoffs.contains(&v.view_name));

        for alter in &mut self.alter_models {
            for (_, column) in coupled.iter().filter(|(t, _)| *t == alter.table_name) {
                alter.alter_fields.retain(|f| f.column_name != *column);
                alter
                    .recreate_fields
                    .retain(|f| f.new.column_name != *column);
                alter.drop_fields.retain(|c| c != column);
            }
        }
        self.alter_models.retain(|a| !a.is_empty());

        notes
    }

    /// Get a human-readable summary of the diff.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();

        if !self.create_extensions.is_empty() {
            parts.push(format!(
                "Create {} extensions",
                self.create_extensions.len()
            ));
        }
        if !self.drop_extensions.is_empty() {
            parts.push(format!("Drop {} extensions", self.drop_extensions.len()));
        }
        if !self.create_models.is_empty() {
            parts.push(format!("Create {} models", self.create_models.len()));
        }
        if !self.drop_models.is_empty() {
            parts.push(format!("Drop {} models", self.drop_models.len()));
        }
        if !self.alter_models.is_empty() {
            parts.push(format!("Alter {} models", self.alter_models.len()));
        }
        if !self.create_enums.is_empty() {
            parts.push(format!("Create {} enums", self.create_enums.len()));
        }
        if !self.drop_enums.is_empty() {
            parts.push(format!("Drop {} enums", self.drop_enums.len()));
        }
        for (what, count) in [
            ("Create", self.create_sequences.len()),
            ("Drop", self.drop_sequences.len()),
            ("Alter", self.alter_sequences.len()),
        ] {
            if count > 0 {
                parts.push(format!("{what} {count} sequences"));
            }
        }
        if !self.create_views.is_empty() {
            parts.push(format!("Create {} views", self.create_views.len()));
        }
        if !self.drop_views.is_empty() {
            parts.push(format!("Drop {} views", self.drop_views.len()));
        }
        if !self.alter_views.is_empty() {
            parts.push(format!("Alter {} views", self.alter_views.len()));
        }
        if !self.record_views.is_empty() {
            parts.push(format!("Record {} views", self.record_views.len()));
        }
        if !self.create_indexes.is_empty() {
            parts.push(format!("Create {} indexes", self.create_indexes.len()));
        }
        if !self.drop_indexes.is_empty() {
            parts.push(format!("Drop {} indexes", self.drop_indexes.len()));
        }
        if !self.drop_view_indexes.is_empty() {
            parts.push(format!(
                "Drop {} materialized view indexes",
                self.drop_view_indexes.len()
            ));
        }

        if let Some(proc_diff) = &self.procedures {
            if !proc_diff.create.is_empty() {
                parts.push(format!("Create {} procedures", proc_diff.create.len()));
            }
            if !proc_diff.drop.is_empty() {
                parts.push(format!("Drop {} procedures", proc_diff.drop.len()));
            }
            if !proc_diff.alter.is_empty() {
                parts.push(format!("Alter {} procedures", proc_diff.alter.len()));
            }
            if !proc_diff.create_triggers.is_empty() {
                parts.push(format!(
                    "Create {} triggers",
                    proc_diff.create_triggers.len()
                ));
            }
            if !proc_diff.drop_triggers.is_empty() {
                parts.push(format!("Drop {} triggers", proc_diff.drop_triggers.len()));
            }
            if !proc_diff.alter_triggers.is_empty() {
                parts.push(format!("Alter {} triggers", proc_diff.alter_triggers.len()));
            }
        }

        if !self.timescale.is_empty() {
            parts.push(format!(
                "Apply {} TimescaleDB changes",
                self.timescale.changes.len()
            ));
        }

        if parts.is_empty() {
            "No changes".to_string()
        } else {
            parts.join(", ")
        }
    }

    /// Return `create_models` ordered so that referenced tables appear before
    /// the tables that reference them. Self-references and FKs that point at
    /// tables outside this batch (i.e. tables that already exist) do not
    /// constrain the ordering. If the FK graph contains a cycle, the remaining
    /// models are emitted in their original order — engines that need cycles
    /// resolved must use deferred constraints regardless of emission order.
    pub fn ordered_create_models(&self) -> Vec<&ModelDiff> {
        let in_batch: HashSet<&str> = self
            .create_models
            .iter()
            .map(|m| m.table_name.as_str())
            .collect();

        let mut indegree: HashMap<&str, usize> = self
            .create_models
            .iter()
            .map(|m| (m.table_name.as_str(), 0))
            .collect();
        let mut deps: HashMap<&str, Vec<&str>> = HashMap::new();

        for model in &self.create_models {
            let mut seen = HashSet::new();
            for fk in &model.foreign_keys {
                let target = fk.referenced_table.as_str();
                if target == model.table_name {
                    continue;
                }
                if !in_batch.contains(target) {
                    continue;
                }
                if !seen.insert(target) {
                    continue;
                }
                deps.entry(target)
                    .or_default()
                    .push(model.table_name.as_str());
                *indegree.entry(model.table_name.as_str()).or_insert(0) += 1;
            }
        }

        let by_name: HashMap<&str, &ModelDiff> = self
            .create_models
            .iter()
            .map(|m| (m.table_name.as_str(), m))
            .collect();

        let mut ready: VecDeque<&str> = self
            .create_models
            .iter()
            .filter(|m| indegree.get(m.table_name.as_str()).copied().unwrap_or(0) == 0)
            .map(|m| m.table_name.as_str())
            .collect();

        let mut ordered: Vec<&ModelDiff> = Vec::with_capacity(self.create_models.len());
        let mut emitted: HashSet<&str> = HashSet::new();

        while let Some(name) = ready.pop_front() {
            if !emitted.insert(name) {
                continue;
            }
            if let Some(model) = by_name.get(name) {
                ordered.push(*model);
            }
            if let Some(children) = deps.get(name) {
                for child in children {
                    if let Some(deg) = indegree.get_mut(child) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            ready.push_back(child);
                        }
                    }
                }
            }
        }

        if ordered.len() < self.create_models.len() {
            for model in &self.create_models {
                if !emitted.contains(model.table_name.as_str()) {
                    ordered.push(model);
                }
            }
        }

        ordered
    }
}

/// Diff for creating a model.
#[derive(Debug, Clone)]
pub struct ModelDiff {
    /// Model name.
    pub name: String,
    /// Table name.
    pub table_name: String,
    /// Fields to create.
    pub fields: Vec<FieldDiff>,
    /// Primary key columns.
    pub primary_key: Vec<String>,
    /// The primary key constraint's name when the schema names it
    /// (`@@id(..., map: "...")` or `@id(map: "...")`); `None` leaves it to
    /// the database (`<table>_pkey` on PostgreSQL).
    pub primary_key_name: Option<String>,
    /// Indexes.
    pub indexes: Vec<IndexDiff>,
    /// Unique constraints.
    pub unique_constraints: Vec<UniqueConstraint>,
    /// Foreign key constraints.
    pub foreign_keys: Vec<ForeignKeyDiff>,
    /// CHECK constraints (`@@check`).
    pub checks: Vec<CheckDiff>,
    /// The comments on the table and its columns.
    pub comments: Vec<crate::comments::CommentDiff>,
}

/// Diff for altering a model.
#[derive(Debug, Clone, Default)]
pub struct ModelAlterDiff {
    /// Model name.
    pub name: String,
    /// Table name.
    pub table_name: String,
    /// Fields to add.
    pub add_fields: Vec<FieldDiff>,
    /// Fields to drop.
    pub drop_fields: Vec<String>,
    /// Fields to alter.
    pub alter_fields: Vec<FieldAlterDiff>,
    /// Columns (PostgreSQL) dropped and added again, as what generates one
    /// cannot be changed in place.
    pub recreate_fields: Vec<FieldRecreate>,
    /// Generated columns (PostgreSQL) that become ordinary ones, keeping
    /// their values: their database names.
    pub drop_expressions: Vec<String>,
    /// Indexes to add.
    pub add_indexes: Vec<IndexDiff>,
    /// Indexes to drop, as the database has them.
    pub drop_indexes: Vec<IndexDiff>,
    /// Indexes whose definition (method, operator class, predicate,
    /// `NULLS NOT DISTINCT`, storage parameters) changes: dropped and
    /// created again. Not destructive (no data is lost), and reversible.
    pub change_indexes: Vec<IndexChange>,
    /// Indexes the schema names differently (`map:`), with the same
    /// definition: renamed (`ALTER INDEX ... RENAME TO`, or `RENAME
    /// CONSTRAINT` for a UNIQUE constraint's), reversibly. `old` carries
    /// the database's name, `new` the schema's.
    pub rename_indexes: Vec<IndexChange>,
    /// Foreign keys to add.
    pub add_foreign_keys: Vec<ForeignKeyDiff>,
    /// Foreign keys to drop, as the database has them. Not destructive (a
    /// foreign key holds no data): the down adds each back when its
    /// columns and the ones it references still exist. A foreign key whose
    /// definition changes (columns, referenced table or columns, actions)
    /// is dropped here and added again in `add_foreign_keys`.
    pub drop_foreign_keys: Vec<ForeignKeyDiff>,
    /// Foreign keys the schema names differently, with the same
    /// definition: renamed (`ALTER TABLE ... RENAME CONSTRAINT`),
    /// reversibly. `old` carries the database's name, `new` the schema's.
    pub rename_foreign_keys: Vec<ForeignKeyRename>,
    /// Foreign keys (PostgreSQL) whose only change is when they are checked
    /// ([`Deferrability`]): altered in place (`ALTER TABLE ... ALTER
    /// CONSTRAINT`, which revalidates no rows), reversibly. `old` carries
    /// the database's deferrability, `new` the schema's; their names match.
    pub alter_foreign_keys: Vec<ForeignKeyRename>,
    /// The primary key, when its columns or its name change.
    pub primary_key: Option<PrimaryKeyChange>,
    /// CHECK constraints to add. One whose condition changes is in
    /// `drop_checks` too.
    pub add_checks: Vec<CheckDiff>,
    /// CHECK constraints to drop, as the database has them.
    pub drop_checks: Vec<CheckDiff>,
    /// CHECK constraints the schema names differently, with the same
    /// condition.
    pub rename_checks: Vec<CheckRename>,
    /// The comments that change, on the table and its columns.
    pub comments: Vec<crate::comments::CommentDiff>,
}

/// A generated column dropped and added again, with what is dropped with it
/// and is created again as it was.
#[derive(Debug, Clone)]
pub struct FieldRecreate {
    /// The column as the database has it. An ordinary one (nothing
    /// generates it) loses its values.
    pub old: FieldDiff,
    /// The column as the schema declares it.
    pub new: FieldDiff,
    /// When it is generated as before: the columns it reads whose type
    /// changes, without which it is left alone.
    pub only_for: Vec<String>,
    /// The indexes on it (a UNIQUE constraint's too).
    pub indexes: Vec<IndexDiff>,
    /// The CHECK constraints on it.
    pub checks: Vec<CheckDiff>,
}

/// A table's primary key constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimaryKeyDiff {
    /// Constraint name.
    pub name: String,
    /// Columns, in key order.
    pub columns: Vec<String>,
}

/// A primary key that changes: `old` (the database's) is dropped and `new`
/// (the schema's) added, unless only the name changes, which renames it.
/// The foreign keys that reference the old key's columns (in other tables
/// too) are dropped first and added again after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrimaryKeyChange {
    /// The primary key the database has, if any.
    pub old: Option<PrimaryKeyDiff>,
    /// The primary key the schema declares, if any.
    pub new: Option<PrimaryKeyDiff>,
}

impl PrimaryKeyChange {
    /// Whether only the name changes (same columns): a rename.
    #[must_use]
    pub fn is_rename(&self) -> bool {
        match (&self.old, &self.new) {
            (Some(old), Some(new)) => old.columns == new.columns && old.name != new.name,
            _ => false,
        }
    }
}

/// A foreign key as the database has it and as the schema declares it:
/// renamed, its definition unchanged (`rename_foreign_keys`), or under its
/// name with another deferrability (`alter_foreign_keys`).
#[derive(Debug, Clone)]
pub struct ForeignKeyRename {
    /// The foreign key as the database has it.
    pub old: ForeignKeyDiff,
    /// The foreign key as the schema declares it.
    pub new: ForeignKeyDiff,
}

/// An index recreated with a new definition.
#[derive(Debug, Clone)]
pub struct IndexChange {
    /// The index as the database has it.
    pub old: IndexDiff,
    /// The index as the schema declares it.
    pub new: IndexDiff,
}

impl ModelAlterDiff {
    /// The columns whose type changes or that are recreated: nothing in the
    /// database may read one meanwhile.
    pub fn replaced_columns(&self) -> impl Iterator<Item = &str> {
        let retyped = self.alter_fields.iter().filter(|f| f.new_type.is_some());
        let recreated = self.recreate_fields.iter().map(|f| &f.new.column_name);
        retyped
            .map(|f| &f.column_name)
            .chain(recreated)
            .map(String::as_str)
    }

    /// Whether the alter changes nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.add_fields.is_empty()
            && self.drop_fields.is_empty()
            && self.alter_fields.is_empty()
            && self.recreate_fields.is_empty()
            && self.drop_expressions.is_empty()
            && self.add_indexes.is_empty()
            && self.drop_indexes.is_empty()
            && self.change_indexes.is_empty()
            && self.rename_indexes.is_empty()
            && self.add_foreign_keys.is_empty()
            && self.drop_foreign_keys.is_empty()
            && self.rename_foreign_keys.is_empty()
            && self.alter_foreign_keys.is_empty()
            && self.primary_key.is_none()
            && self.add_checks.is_empty()
            && self.drop_checks.is_empty()
            && self.rename_checks.is_empty()
            && self.comments.is_empty()
    }
}

/// Append `sentence` to the user-facing `note` as a new sentence: `note` ends
/// in exactly one period (added when missing, collapsed when repeated), then
/// a space and `sentence`.
pub(crate) fn append_sentence(note: &str, sentence: &str) -> String {
    format!("{}. {sentence}", note.trim_end().trim_end_matches('.'))
}

/// A foreign key constraint diff.
#[derive(Debug, Clone)]
pub struct ForeignKeyDiff {
    /// Constraint name (from `map` or auto-generated).
    pub constraint_name: String,
    /// Columns on this table.
    pub columns: Vec<String>,
    /// Referenced table name.
    pub referenced_table: String,
    /// Referenced columns.
    pub referenced_columns: Vec<String>,
    /// On delete action.
    pub on_delete: Option<String>,
    /// On update action.
    pub on_update: Option<String>,
    /// When the constraint is checked (PostgreSQL's `DEFERRABLE`): the
    /// relation's `deferrable:` (introspection writes the database's
    /// there). Compared on PostgreSQL: a change alone alters the foreign
    /// key in place (`ALTER CONSTRAINT`), and the down restores the
    /// database's.
    pub deferrability: Deferrability,
}

/// When a foreign key is checked: PostgreSQL's `NOT DEFERRABLE` (the
/// default), `DEFERRABLE` (`INITIALLY IMMEDIATE`) or `DEFERRABLE INITIALLY
/// DEFERRED`.
///
/// A schema declares it with `@relation(..., deferrable: Immediate)` or
/// `deferrable: Deferred` (PostgreSQL only; the other generators ignore
/// it), and introspection reads it back into the same argument.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Deferrability {
    /// `NOT DEFERRABLE`: checked after each statement.
    #[default]
    NotDeferrable,
    /// `DEFERRABLE INITIALLY IMMEDIATE`: checked after each statement
    /// unless a transaction defers it (`SET CONSTRAINTS ... DEFERRED`).
    Immediate,
    /// `DEFERRABLE INITIALLY DEFERRED`: checked at commit.
    Deferred,
}

impl Deferrability {
    /// The clause PostgreSQL adds to the constraint (with a leading
    /// space), or `""` for the default.
    #[must_use]
    pub fn as_sql(self) -> &'static str {
        match self {
            Self::NotDeferrable => "",
            Self::Immediate => " DEFERRABLE INITIALLY IMMEDIATE",
            Self::Deferred => " DEFERRABLE INITIALLY DEFERRED",
        }
    }

    /// From PostgreSQL's `condeferrable` and `condeferred`.
    #[must_use]
    pub fn from_flags(deferrable: bool, initially_deferred: bool) -> Self {
        match (deferrable, initially_deferred) {
            (false, _) => Self::NotDeferrable,
            (true, false) => Self::Immediate,
            (true, true) => Self::Deferred,
        }
    }

    /// The value of the `deferrable:` argument introspection writes on
    /// the source's `@relation` (`None` for the default).
    #[must_use]
    pub fn as_argument(self) -> Option<&'static str> {
        match self {
            Self::NotDeferrable => None,
            Self::Immediate => Some("Immediate"),
            Self::Deferred => Some("Deferred"),
        }
    }

    /// The deferrability `@relation(deferrable: ...)` gives.
    fn of_relation(field: &Field) -> Self {
        let value = field
            .get_attribute("relation")
            .and_then(|a| a.get_arg("deferrable"));
        match value {
            Some(prax_schema::ast::AttributeValue::Ident(v)) if v.as_str() == "Deferred" => {
                Self::Deferred
            }
            Some(prax_schema::ast::AttributeValue::Ident(v)) if v.as_str() == "Immediate" => {
                Self::Immediate
            }
            _ => Self::NotDeferrable,
        }
    }
}

/// Diff for a field.
#[derive(Debug, Clone)]
pub struct FieldDiff {
    /// Field name.
    pub name: String,
    /// Column name.
    pub column_name: String,
    /// SQL type.
    pub sql_type: String,
    /// Whether the field is nullable.
    pub nullable: bool,
    /// Default value expression, rendered in ANSI/Postgres form (see
    /// `render_default_sql_ansi`). Non-Postgres generators must remap
    /// dialect-specific functions — notably `gen_random_uuid()` → MySQL
    /// `(UUID())`, MSSQL `NEWID()`, SQLite `lower(hex(randomblob(16)))` or
    /// app-side generation with a warning.
    pub default: Option<String>,
    /// Whether this is a primary key.
    pub is_primary_key: bool,
    /// Whether this has auto increment.
    pub is_auto_increment: bool,
    /// Whether this is unique.
    pub is_unique: bool,
    /// Optional vector column metadata. Only used by SQLite backends; other
    /// generators ignore this field. Populated by the differ when a field
    /// declares a `Vector`/`HalfVector` type with `@dim(N)` (or a type-level
    /// dimension), plus optional `@vectorType`/`@metric`/`@index` attributes.
    pub vector: Option<VectorColumnInfo>,
    /// If this field is an enum type, the enum name; otherwise None.
    /// Dialects can choose how to render: Postgres uses `"name"` as the column
    /// type referencing a pre-created enum type; SQLite/MySQL/MSSQL/DuckDB use
    /// TEXT (optionally with a CHECK constraint of valid variants).
    pub enum_name: Option<String>,
    /// If this field is a generated/computed column, the `@generated` attribute
    /// payload. Generators use this to emit dialect-specific GENERATED AS syntax.
    pub generated: Option<GeneratedAttribute>,
}

/// Diff for altering a field.
#[derive(Debug, Clone)]
pub struct FieldAlterDiff {
    /// Field name.
    pub name: String,
    /// Column name.
    pub column_name: String,
    /// Old SQL type, if changed; or, with no `new_type`, the column's type as
    /// MySQL or SQL Server spells it, options included, to state it again.
    pub old_type: Option<String>,
    /// New SQL type (if changed), with the column's options for MySQL and
    /// SQL Server.
    pub new_type: Option<String>,
    /// Old nullable. Always populated (both schemas are available to the
    /// differ) so generators whose ALTER syntax reissues the full column
    /// definition (MySQL `MODIFY COLUMN`, MSSQL `ALTER COLUMN`) can preserve
    /// nullability when only the type changed — on those engines omitting
    /// the NULL/NOT NULL clause silently relaxes the column to nullable.
    pub old_nullable: Option<bool>,
    /// New nullable (if changed).
    pub new_nullable: Option<bool>,
    /// Old default (if changed). Rendered in ANSI/Postgres form — see
    /// `render_default_sql_ansi` for the dialect-remapping contract.
    pub old_default: Option<String>,
    /// New default (if changed). `old_default` `Some` and this `None` means
    /// the default was removed: every generator drops it (`DROP DEFAULT`,
    /// or on SQL Server the column's default constraint).
    pub new_default: Option<String>,
}

/// Diff for an enum.
#[derive(Debug, Clone)]
pub struct EnumDiff {
    /// Enum name.
    pub name: String,
    /// The values the database stores, in order: each variant's `@map`,
    /// else its name.
    pub values: Vec<String>,
}

/// Diff for altering an enum. Its values are the values the database
/// stores (each variant's `@map`, else its name).
#[derive(Debug, Clone, Default)]
pub struct EnumAlterDiff {
    /// Enum name.
    pub name: String,
    /// Values to add.
    pub add_values: Vec<String>,
    /// Values to rename, `(old, new)`: a variant whose stored value
    /// changed (its `@map` added, changed or removed). PostgreSQL renames
    /// the label in place (`ALTER TYPE ... RENAME VALUE`), so the rows
    /// keep their value and the down renames it back. The DuckDB generator
    /// ignores it (DuckDB cannot rename an enum value).
    pub rename_values: Vec<(String, String)>,
    /// Values to remove.
    ///
    /// The PostgreSQL generator recreates the type without them (one `DO`
    /// block: it fails, changing nothing, while a row holds a removed
    /// value, and rewrites every column of the type, keeping their
    /// defaults, index predicates and check constraints); the migration has
    /// no down. LIMITATION: the DuckDB generator ignores `remove_values`, so
    /// there a removal needs a hand-written migration.
    pub remove_values: Vec<String>,
}

/// pgvector's HNSW `m` when an index does not set it (`HNSW_DEFAULT_M`;
/// these defaults are read back from the index metapages of pgvector 1.0).
pub const PGVECTOR_HNSW_DEFAULT_M: u32 = 16;
/// pgvector's HNSW `ef_construction` when an index does not set it
/// (`HNSW_DEFAULT_EF_CONSTRUCTION`).
pub const PGVECTOR_HNSW_DEFAULT_EF_CONSTRUCTION: u32 = 64;
/// pgvector's IVFFlat `lists` when an index does not set it
/// (`IVFFLAT_DEFAULT_LISTS`).
pub const PGVECTOR_IVFFLAT_DEFAULT_LISTS: u32 = 100;

/// Index diff.
#[derive(Debug, Clone)]
pub struct IndexDiff {
    /// Index name.
    pub name: String,
    /// Table name.
    pub table_name: String,
    /// Columns in the index.
    pub columns: Vec<String>,
    /// How each column sorts (`createdAt(sort: Desc)`), one per column;
    /// empty when none says (ascending, NULLs last).
    pub orders: Vec<IndexOrder>,
    /// Whether this is a unique index.
    pub unique: bool,
    /// Index type (btree, hash, hnsw, ivfflat, etc.).
    pub index_type: Option<IndexType>,
    /// Vector distance operation (for HNSW/IVFFlat indexes).
    pub vector_ops: Option<VectorOps>,
    /// HNSW m parameter (max connections per layer).
    pub hnsw_m: Option<u32>,
    /// HNSW ef_construction parameter.
    pub hnsw_ef_construction: Option<u32>,
    /// IVFFlat lists parameter.
    pub ivfflat_lists: Option<u32>,
    /// Operator classes (`ops:`): none; one, applied to every column; or
    /// one per column. A pgvector distance is stored as its operator class
    /// (`Cosine` is `vector_cosine_ops`, see `vector_ops`).
    pub opclasses: Vec<String>,
    /// The operator classes an introspected index uses when they are their
    /// column types' defaults (no `ops:` needed): one for every column, or
    /// one per column; an explicit `ops:` naming them matches. Set by
    /// introspection only.
    pub default_opclasses: Vec<String>,
    /// Partial index predicate (`where:`), SQL.
    pub predicate: Option<String>,
    /// `predicate`, read, to be compared by meaning: set by the differ when
    /// it reads it.
    pub condition: Option<IndexCondition>,
    /// The keys that are expressions, one per column: `None` for one that is
    /// a column. Empty when all are. `columns` then has the key's SQL.
    pub expressions: Vec<Option<IndexExpression>>,
    /// `NULLS NOT DISTINCT` (`nulls: NotDistinct`, unique indexes only).
    pub nulls_not_distinct: bool,
    /// Whether the index is a UNIQUE constraint's (a field-level `@unique`,
    /// or one introspection read as such: `constraint: true`): created
    /// with `ADD CONSTRAINT ... UNIQUE` and dropped with `DROP CONSTRAINT`.
    pub constraint: bool,
    /// Whether the schema names the index itself (`map:` or `name:`)
    /// rather than leaving it to the derived name. An explicit name that
    /// differs from the database's on an otherwise identical index renames
    /// it; a derived one leaves the database's name alone.
    pub explicit_name: bool,
    /// Whether the index is one the database has but a schema cannot
    /// declare as it is (a key that is an expression, `INCLUDE` columns, an
    /// unknown method): introspection marks it
    /// `unmanaged: true`, with no columns. It is never compared, dropped or
    /// recreated, and a schema index of the same name is taken to be it.
    pub unmanaged: bool,
}

/// A key of an index that is an expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexExpression {
    /// The expression.
    pub expr: SqlExpr,
    /// It, as the differ compares it.
    compared: SqlExpr,
    /// Whether it uses a column whose type the migration changes: the
    /// index, made for the old type, is recreated.
    retyped: bool,
}

/// An index's predicate as the differ compares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexCondition {
    /// `None` when it is not read, and compared as text.
    expr: Option<prax_schema::expr::SqlExpr>,
    /// Whether it uses a column whose type the migration changes: the
    /// index, made for the old type, is recreated.
    retyped: bool,
}

impl IndexDiff {
    /// Create a new index diff.
    pub fn new(
        name: impl Into<String>,
        table_name: impl Into<String>,
        columns: Vec<String>,
    ) -> Self {
        Self {
            name: name.into(),
            table_name: table_name.into(),
            columns,
            orders: Vec::new(),
            unique: false,
            index_type: None,
            vector_ops: None,
            hnsw_m: None,
            hnsw_ef_construction: None,
            ivfflat_lists: None,
            opclasses: Vec::new(),
            default_opclasses: Vec::new(),
            predicate: None,
            condition: None,
            expressions: Vec::new(),
            nulls_not_distinct: false,
            constraint: false,
            explicit_name: false,
            unmanaged: false,
        }
    }

    /// Set the operator class applied to every column.
    pub fn with_opclass(mut self, opclass: impl Into<String>) -> Self {
        self.opclasses = vec![opclass.into()];
        self
    }

    /// Set one operator class per column.
    pub fn with_opclasses(mut self, opclasses: Vec<String>) -> Self {
        self.opclasses = opclasses;
        self
    }

    /// Set how each column sorts, one order per column.
    pub fn with_orders(mut self, orders: Vec<IndexOrder>) -> Self {
        self.orders = orders;
        self
    }

    /// How each column sorts, with `nulls` only where it is not the
    /// default for the sort order: equal lists are equal orders.
    pub fn column_orders(&self) -> Vec<IndexOrder> {
        (0..self.columns.len())
            .map(|i| self.orders.get(i).copied().unwrap_or_default().normalized())
            .collect()
    }

    /// The expression of key `i`, when it is one.
    pub(crate) fn expression(&self, i: usize) -> Option<&IndexExpression> {
        self.expressions.get(i)?.as_ref()
    }

    /// Whether a key is an expression.
    pub(crate) fn has_expressions(&self) -> bool {
        self.expressions.iter().any(Option::is_some)
    }

    /// The columns the keys are or use.
    fn key_columns(&self) -> Vec<String> {
        let mut columns = Vec::new();
        for (i, column) in self.columns.iter().enumerate() {
            match self.expression(i) {
                Some(key) => columns_of(&key.expr, &mut columns),
                None => columns.push(column.clone()),
            }
        }
        columns
    }

    /// Whether the two have the same keys, apart from their options.
    fn has_keys_of(&self, other: &Self) -> bool {
        self.columns.len() == other.columns.len()
            && (0..self.columns.len()).all(|i| match (self.expression(i), other.expression(i)) {
                (Some(a), Some(b)) => a.compared == b.compared,
                (None, None) => self.columns[i] == other.columns[i],
                _ => false,
            })
    }

    /// Whether a column sorts other than ascending with NULLs last.
    fn has_order(&self) -> bool {
        self.orders.iter().any(|order| !order.is_default())
    }

    /// Make this a partial index with `predicate`.
    pub fn with_predicate(mut self, predicate: impl Into<String>) -> Self {
        self.predicate = Some(predicate.into());
        self
    }

    /// Treat NULLs as equal (`NULLS NOT DISTINCT`).
    pub fn nulls_not_distinct(mut self) -> Self {
        self.nulls_not_distinct = true;
        self
    }

    /// The operator class of each column: `opclasses` (one for all, or
    /// one per column), else the pgvector distance's (`vector_ops`), else,
    /// for a vector index (HNSW, IVFFlat), `vector_cosine_ops`; `None` for
    /// a column without one.
    pub fn column_opclasses(&self) -> Vec<Option<String>> {
        let all = match self.opclasses.as_slice() {
            [] => self
                .vector_ops
                .map(|o| o.as_ops_class().to_string())
                .or_else(|| {
                    self.is_vector_index()
                        .then(|| VectorOps::Cosine.as_ops_class().to_string())
                }),
            [one] => Some(one.clone()),
            per_column => return per_column.iter().cloned().map(Some).collect(),
        };
        vec![all; self.columns.len()]
    }

    /// The default operator class of each column, as introspection read
    /// it (`default_opclasses`: one for all, or one per column).
    fn column_default_opclasses(&self) -> Vec<Option<String>> {
        match self.default_opclasses.as_slice() {
            [] => vec![None; self.columns.len()],
            [one] => vec![Some(one.clone()); self.columns.len()],
            per_column => per_column.iter().cloned().map(Some).collect(),
        }
    }

    /// Whether the index has an option beyond its columns and uniqueness:
    /// a key that is an expression, a method other than B-tree, an operator
    /// class, a column sorted other than ascending with NULLs last, a predicate, `NULLS NOT
    /// DISTINCT` or a storage parameter.
    pub fn has_options(&self) -> bool {
        self.has_expressions()
            || !matches!(self.index_type, None | Some(IndexType::BTree))
            || self.column_opclasses().iter().any(Option::is_some)
            || self.has_order()
            || self.predicate.is_some()
            || self.nulls_not_distinct
            || self.hnsw_m.is_some()
            || self.hnsw_ef_construction.is_some()
            || self.ivfflat_lists.is_some()
    }

    /// Whether the index can be a UNIQUE constraint's: unique, with no
    /// method other than B-tree, operator class, column order, predicate or
    /// parameters (`NULLS NOT DISTINCT` is allowed). A schema's `@unique` and
    /// `@@unique` that can be are always created as constraints, so a
    /// table gets the same form whether it is created or altered.
    #[must_use]
    pub fn fits_a_constraint(&self) -> bool {
        let plain = IndexDiff {
            nulls_not_distinct: false,
            ..self.clone()
        };
        self.unique && !plain.has_options()
    }

    /// Make this a UNIQUE constraint's index (implies unique).
    pub fn as_constraint(mut self) -> Self {
        self.unique = true;
        self.constraint = true;
        self
    }

    /// Set as unique index.
    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }

    /// Set the index type.
    pub fn with_type(mut self, index_type: IndexType) -> Self {
        self.index_type = Some(index_type);
        self
    }

    /// Set vector options.
    pub fn with_vector_ops(mut self, ops: VectorOps) -> Self {
        self.vector_ops = Some(ops);
        self
    }

    /// Set HNSW m parameter.
    pub fn with_hnsw_m(mut self, m: u32) -> Self {
        self.hnsw_m = Some(m);
        self
    }

    /// Set HNSW ef_construction parameter.
    pub fn with_hnsw_ef_construction(mut self, ef: u32) -> Self {
        self.hnsw_ef_construction = Some(ef);
        self
    }

    /// Set IVFFlat lists parameter.
    pub fn with_ivfflat_lists(mut self, lists: u32) -> Self {
        self.ivfflat_lists = Some(lists);
        self
    }

    /// The HNSW `m` the index is built with: `m:`, else pgvector's default
    /// ([`PGVECTOR_HNSW_DEFAULT_M`]); `None` unless an HNSW index.
    pub fn effective_hnsw_m(&self) -> Option<u32> {
        (self.index_type == Some(IndexType::Hnsw))
            .then(|| self.hnsw_m.unwrap_or(PGVECTOR_HNSW_DEFAULT_M))
    }

    /// The HNSW `ef_construction` the index is built with:
    /// `ef_construction:`, else pgvector's default
    /// ([`PGVECTOR_HNSW_DEFAULT_EF_CONSTRUCTION`]); `None` unless an HNSW
    /// index.
    pub fn effective_hnsw_ef_construction(&self) -> Option<u32> {
        (self.index_type == Some(IndexType::Hnsw)).then(|| {
            self.hnsw_ef_construction
                .unwrap_or(PGVECTOR_HNSW_DEFAULT_EF_CONSTRUCTION)
        })
    }

    /// The IVFFlat `lists` the index is built with: `lists:`, else
    /// pgvector's default ([`PGVECTOR_IVFFLAT_DEFAULT_LISTS`]); `None`
    /// unless an IVFFlat index.
    pub fn effective_ivfflat_lists(&self) -> Option<u32> {
        (self.index_type == Some(IndexType::IvfFlat))
            .then(|| self.ivfflat_lists.unwrap_or(PGVECTOR_IVFFLAT_DEFAULT_LISTS))
    }

    /// Check if this is a vector index.
    pub fn is_vector_index(&self) -> bool {
        self.index_type
            .as_ref()
            .is_some_and(|t| t.is_vector_index())
    }
}

/// Unique constraint.
#[derive(Debug, Clone)]
pub struct UniqueConstraint {
    /// Constraint name.
    pub name: Option<String>,
    /// Columns.
    pub columns: Vec<String>,
    /// `NULLS NOT DISTINCT` (PostgreSQL 15+; `nulls: NotDistinct`).
    pub nulls_not_distinct: bool,
}

/// Diff for creating or altering a view.
#[derive(Debug, Clone, Default)]
pub struct ViewDiff {
    /// View name.
    pub name: String,
    /// Database view name.
    pub view_name: String,
    /// SQL query that defines the view.
    pub sql_query: String,
    /// Whether the view is materialized.
    pub is_materialized: bool,
    /// Refresh interval for materialized views (if any).
    pub refresh_interval: Option<String>,
    /// Fields in the view (for documentation/validation).
    pub fields: Vec<ViewFieldDiff>,
    /// A materialized view's indexes (`@@index`, `@@unique`), created
    /// after it.
    pub indexes: Vec<IndexDiff>,
    /// The indexes the database has on a materialized view this recreates
    /// that the schema does not declare, or cannot (it may have another of
    /// that name in [`Self::indexes`]): lost with the old view
    /// (destructive).
    pub lost_indexes: Vec<String>,
    /// For an existing materialized view recreated only because a change
    /// reaches it: the indexes its schema adds or changes, each with the
    /// one of that name it replaces, if any. Recreating the view creates
    /// them ([`Self::indexes`]); held back, the view gets them in place
    /// ([`Self::keep`]).
    pub index_changes: Vec<(Option<IndexDiff>, IndexDiff)>,
    /// What reaches an existing view recreated only because a change
    /// reaches it (its own definition unchanged); empty for one recreated
    /// for a change of its own (its SQL, its kind, or a change by hand).
    /// A view no change still made reaches is not recreated: `migrate dev`
    /// holds it back with the changes it holds back.
    pub reached_by: Vec<ViewReach>,
    /// The view as the database has it, for one recreated because a
    /// change reaches it or because its SQL changed (its previous SQL
    /// known: prax's record of it, not PostgreSQL's definition): the down
    /// drops the new form and creates this one again (with its indexes),
    /// so the recreation is reversible. `None` when not known, or when the
    /// view changes kind (the recreation then has no down).
    pub previous: Option<Box<ViewDiff>>,
}

impl ViewDiff {
    /// Keep the view, its recreation held back: what changes of its
    /// indexes is made in place, in `diff`.
    pub fn keep(self, diff: &mut SchemaDiff) {
        for (replaced, index) in self.index_changes {
            diff.drop_view_indexes.extend(replaced);
            diff.create_indexes.push(index);
        }
    }
}

/// A change that reaches an existing view, recreating it
/// ([`ViewDiff::reached_by`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewReach {
    /// Column `column` of table `table`, which it reads, is retyped (or,
    /// for a view reading the table's whole row, retyped or dropped).
    Column {
        /// The table's database name.
        table: String,
        /// The column's database name.
        column: String,
    },
    /// The view it reads (its database name) is recreated or dropped.
    View(String),
    /// The enum type it uses (its database name) is recreated: values are
    /// removed from it.
    Enum(String),
}

impl ViewReach {
    /// Whether `diff` still makes the change.
    pub fn is_made_by(&self, diff: &SchemaDiff) -> bool {
        match self {
            Self::Column { table, column } => diff
                .alter_models
                .iter()
                .filter(|a| a.table_name == *table)
                .any(|a| {
                    a.drop_fields.iter().any(|c| c == column)
                        || a.replaced_columns().any(|c| c == column)
                }),
            Self::View(name) => {
                diff.alter_views.iter().any(|v| v.view_name == *name)
                    || diff.drop_views.iter().any(|v| v == name)
            }
            Self::Enum(name) => diff
                .alter_enums
                .iter()
                .any(|a| a.name == *name && !a.remove_values.is_empty()),
        }
    }
}

/// An existing view's definition as the database has it (PostgreSQL:
/// `pg_get_viewdef`, read with only `pg_catalog` searched).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewDefinition {
    /// The view's database name.
    pub view: String,
    /// PostgreSQL's definition of it.
    pub viewdef: String,
}

/// A relation an existing view (or materialized view) reads, as the
/// database records it (PostgreSQL: `pg_depend` of the view's rewrite
/// rule).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewDependency {
    /// The view's database name.
    pub view: String,
    /// The table or view it reads, or the enum type it uses (its database
    /// name: a type never shares one with a relation of its schema).
    pub relation: String,
    /// The column of `relation` it reads; `None` for the relation as a
    /// whole (no column of it in particular: every column), or a type.
    pub column: Option<String>,
}

/// Field in a view diff (for documentation purposes).
#[derive(Debug, Clone)]
pub struct ViewFieldDiff {
    /// Field name.
    pub name: String,
    /// Column name in the view.
    pub column_name: String,
    /// SQL type.
    pub sql_type: String,
    /// Whether the field is nullable.
    pub nullable: bool,
}

/// The text of a string quoted with `quote` whose opening quote is just
/// before `body` (a doubled quote is one quote; with `backslash_escapes`, as
/// in `E'...'`, a backslash escapes the next character), and what follows
/// its closing quote.
fn quoted(body: &str, quote: char, backslash_escapes: bool) -> (String, &str) {
    let mut text = String::new();
    let mut chars = body.char_indices();
    while let Some((i, d)) = chars.next() {
        if backslash_escapes && d == '\\' {
            if let Some((_, escaped)) = chars.next() {
                text.push(escaped);
            }
            continue;
        }
        if d == quote {
            let after = &body[i + d.len_utf8()..];
            if after.starts_with(quote) {
                text.push(quote);
                chars.next();
                continue;
            }
            return (text, after);
        }
        text.push(d);
    }
    (text, "")
}

/// The extensions `sql` creates (`CREATE EXTENSION [IF NOT EXISTS] name`,
/// keywords in any case, the name quoted or not), lowercased, in the order
/// they appear. Comments, string literals (`'...'`, `E'...'` with its
/// backslash escapes) and dollar-quoted bodies (`$$...$$`, `$tag$...$tag$`,
/// as a function's) are skipped: a CREATE EXTENSION in one is text.
///
/// [`SchemaDiffer::with_migrated_extensions`] takes these, read from every
/// migration file, so a declared extension is written into a migration
/// unless an earlier one already creates it.
#[must_use]
pub fn extensions_created_by(sql: &str) -> Vec<String> {
    #[derive(PartialEq)]
    enum Token {
        Word(String),
        Quoted(String),
        Other,
    }
    let mut tokens = Vec::new();
    let mut rest = sql;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        if c.is_whitespace() {
            rest = after;
            continue;
        }
        if rest.starts_with("--") {
            rest = rest.find('\n').map_or("", |end| &rest[end + 1..]);
            continue;
        }
        if let Some(body) = rest.strip_prefix("/*") {
            rest = body.find("*/").map_or("", |end| &body[end + 2..]);
            continue;
        }
        // A dollar-quoted string (`$$...$$`, `$tag$...$tag$`): text up to
        // the same delimiter. `$1` (a parameter) is not one.
        if c == '$'
            && let Some(close) = after.find('$')
            && after[..close]
                .chars()
                .enumerate()
                .all(|(i, d)| d == '_' || d.is_alphabetic() || (i > 0 && d.is_ascii_digit()))
        {
            let delimiter = &rest[..close + 2];
            let body = &rest[delimiter.len()..];
            rest = body
                .find(delimiter)
                .map_or("", |end| &body[end + delimiter.len()..]);
            tokens.push(Token::Other);
            continue;
        }
        if c == '\'' || c == '"' {
            let (text, remainder) = quoted(after, c, false);
            rest = remainder;
            tokens.push(if c == '"' {
                Token::Quoted(text)
            } else {
                Token::Other
            });
            continue;
        }
        if c.is_alphanumeric() || c == '_' {
            let end = rest
                .find(|d: char| !(d.is_alphanumeric() || d == '_' || d == '$'))
                .unwrap_or(rest.len());
            let word = rest[..end].to_ascii_lowercase();
            rest = &rest[end..];
            // An escape string (`E'...'`): a backslash escapes the next
            // character, a quote included.
            if word == "e"
                && let Some(body) = rest.strip_prefix('\'')
            {
                let (_, remainder) = quoted(body, '\'', true);
                rest = remainder;
                tokens.push(Token::Other);
                continue;
            }
            tokens.push(Token::Word(word));
            continue;
        }
        rest = after;
        tokens.push(Token::Other);
    }

    let word = |t: Option<&Token>, w: &str| matches!(t, Some(Token::Word(x)) if x == w);
    let mut names = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        if word(tokens.get(i), "create") && word(tokens.get(i + 1), "extension") {
            let mut j = i + 2;
            if word(tokens.get(j), "if")
                && word(tokens.get(j + 1), "not")
                && word(tokens.get(j + 2), "exists")
            {
                j += 3;
            }
            match tokens.get(j) {
                Some(Token::Word(name)) | Some(Token::Quoted(name)) => {
                    names.push(name.to_ascii_lowercase());
                }
                _ => {}
            }
            i = j;
        }
        i += 1;
    }
    names
}

/// `value` as a schema writes it (`[a, b]`, `"text"`, `Gin`, ...).
fn render_attribute_value(value: &prax_schema::ast::AttributeValue) -> String {
    use prax_schema::ast::AttributeValue;
    let list = |items: Vec<String>| format!("[{}]", items.join(", "));
    match value {
        AttributeValue::String(s) => format!("{s:?}"),
        AttributeValue::Int(n) => n.to_string(),
        AttributeValue::Float(f) => f.to_string(),
        AttributeValue::Boolean(b) => b.to_string(),
        AttributeValue::Ident(s) | AttributeValue::FieldRef(s) => s.to_string(),
        AttributeValue::Function(name, args) => format!(
            "{name}({})",
            args.iter()
                .map(render_attribute_value)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        AttributeValue::Array(items) => list(items.iter().map(render_attribute_value).collect()),
        AttributeValue::FieldRefList(items) => list(items.iter().map(|i| i.to_string()).collect()),
        AttributeValue::Expr(expr) => expr.to_string(),
        AttributeValue::SearchVector(vector) => vector.to_string(),
        AttributeValue::IndexFieldList(items) => {
            list(items.iter().map(|i| i.to_string()).collect())
        }
        AttributeValue::IndexKeyList(items) => list(items.iter().map(|i| i.to_string()).collect()),
    }
}

/// A model-level attribute as a schema writes it: `@@index([name], type: Gin)`.
fn render_model_attribute(attr: &prax_schema::ast::Attribute) -> String {
    let args: Vec<String> = attr
        .args
        .iter()
        .map(|arg| match &arg.name {
            Some(name) => format!("{}: {}", name.as_str(), render_attribute_value(&arg.value)),
            None => render_attribute_value(&arg.value),
        })
        .collect();
    format!("@@{}({})", attr.name(), args.join(", "))
}

/// The database name of `@@index`/`@@unique` `attr` of `model`: its `map:`
/// (or `name:`), else `idx_`/`uq_`, the table and the columns; `None` when
/// it lists no columns.
fn model_index_name(model: &Model, attr: &prax_schema::ast::Attribute) -> Option<String> {
    let keys = attr.index_key_list()?.index_keys()?;
    let custom = attr
        .get_arg("map")
        .or_else(|| attr.get_arg("name"))
        .and_then(|v| v.as_string());
    Some(match custom {
        Some(name) => name.to_string(),
        None => {
            let prefix = if attr.name() == "unique" { "uq" } else { "idx" };
            format!(
                "{prefix}_{}_{}",
                model.table_name(),
                index_key_names(model, &keys)
            )
        }
    })
}

/// The keys of an index as its derived name has them: columns, and the
/// words of expressions (`lower(email)` is `lower_email`).
pub(crate) fn index_key_names(model: &Model, keys: &[IndexKey]) -> String {
    let name = |key: &IndexKey| match key {
        IndexKey::Field(field) => index_column_name(model, &field.name),
        IndexKey::Expr(expr) => {
            let mut expr = expr.clone();
            expr.rename(&|field| Some(index_column_name(model, field)));
            let text = expr.to_string();
            let words = text.split(|c: char| !(c.is_alphanumeric() || c == '_'));
            words
                .filter(|w| !w.is_empty())
                .collect::<Vec<_>>()
                .join("_")
        }
    };
    keys.iter().map(name).collect::<Vec<_>>().join("_")
}

/// PostgreSQL's longest identifier, in bytes (`NAMEDATALEN - 1`).
const PG_MAX_IDENTIFIER_BYTES: usize = 63;

/// `name` as PostgreSQL keeps it: cut to 63 bytes, never inside a
/// character (as `pg_mbcliplen` cuts it).
pub(crate) fn pg_identifier(name: &str) -> String {
    clip_to_bytes(name, PG_MAX_IDENTIFIER_BYTES).to_string()
}

/// The longest prefix of `text` of at most `bytes` bytes that ends on a
/// character boundary.
fn clip_to_bytes(text: &str, bytes: usize) -> &str {
    if text.len() <= bytes {
        return text;
    }
    let mut end = bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The name PostgreSQL gives an object it names itself (`makeObjectName`):
/// `<name1>_<name2>_<label>`, with `name1` and `name2` shortened (the
/// longer first) so the whole fits in 63 bytes and the label survives. An
/// inline `UNIQUE` on column `c` of table `t` is `t_c_key`, a primary key
/// `t_pkey`.
pub(crate) fn pg_object_name(name1: &str, name2: Option<&str>, label: &str) -> String {
    let overhead = label.len() + 1 + usize::from(name2.is_some());
    let available = PG_MAX_IDENTIFIER_BYTES.saturating_sub(overhead);
    let mut len1 = name1.len();
    let mut len2 = name2.map_or(0, str::len);
    while len1 + len2 > available {
        if len1 > len2 {
            len1 -= 1;
        } else {
            len2 -= 1;
        }
    }
    let mut name = clip_to_bytes(name1, len1).to_string();
    if let Some(name2) = name2 {
        name.push('_');
        name.push_str(clip_to_bytes(name2, len2));
    }
    name.push('_');
    name.push_str(label);
    name
}

/// Whether the database cuts names to 63 bytes (PostgreSQL; also assumed
/// when the schema names no provider).
fn names_are_truncated(schema: &Schema) -> bool {
    use prax_schema::ast::DatabaseProvider;
    matches!(
        schema.datasource.as_ref().map(|d| &d.provider),
        None | Some(&DatabaseProvider::PostgreSQL)
    )
}

/// One name a schema gives the database: what declares it (`model Tag`,
/// `view Stats`), the name as written or derived, and the declaration as
/// written.
struct DeclaredName {
    model: String,
    name: String,
    declaration: String,
    kind: NameKind,
}

/// What a [`DeclaredName`] names, which says what it can clash with.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NameKind {
    /// A table: two of those never clash here (a duplicate table is
    /// another error); a table and an index (a primary key's or a
    /// unique's included) do, as on PostgreSQL both are relations.
    Table,
    /// A view (materialized or not): a relation, as a table is.
    View,
    /// A serial column's sequence (PostgreSQL): a relation too.
    Sequence,
    /// A primary key: a constraint of its table, and an index.
    PrimaryKey,
    /// A UNIQUE constraint: a constraint of its table, and an index.
    Unique,
    /// An index that is no constraint's.
    Index,
    /// A foreign key: a constraint of its table, and no index.
    ForeignKey,
}

impl NameKind {
    /// Whether the name is a relation's (a table or an index), in the
    /// namespace shared by the database schema (PostgreSQL, SQLite) or
    /// by the table (MySQL).
    fn is_relation(self) -> bool {
        self != Self::ForeignKey
    }

    /// Whether the name is a table's, a view's or a sequence's.
    fn is_object(self) -> bool {
        matches!(self, Self::Table | Self::View | Self::Sequence)
    }

    /// Whether the name is a constraint's, which its table's other
    /// constraints cannot share.
    fn is_constraint(self) -> bool {
        matches!(self, Self::PrimaryKey | Self::Unique | Self::ForeignKey)
    }

    /// Whether two names of these kinds clash when equal: two relations
    /// (in the namespace `shared` says: PostgreSQL's tables, indexes and
    /// index-backed constraints share one per database schema), or two
    /// constraints of one table (a foreign key's name need only be unique
    /// among its table's constraints).
    fn clash(self, other: Self, same_model: bool, shared: bool) -> bool {
        // Tables, views and sequences among themselves are
        // [`namespace_conflicts`]'s.
        if self.is_object() && other.is_object() {
            return false;
        }
        (self.is_relation() && other.is_relation() && (shared || same_model))
            || (self.is_constraint() && other.is_constraint() && same_model)
    }
}

/// Every index name two declarations share, as a message naming both
/// declarations: two `@@index([name])` with different options (both
/// `idx_<Model>_name`), an `@@unique` and an explicit `map:`, a field's
/// `@unique` (`<table>_<column>_key`) and another index's `map:`. The
/// database would have only one of them; `map:` gives each its own name.
/// Empty when every name is distinct.
///
/// On PostgreSQL (and when the schema names no provider) names are compared
/// as the database keeps them, cut to 63 bytes, and across every model:
/// indexes, UNIQUE constraints, primary keys (`<table>_pkey`) and tables
/// share one namespace per database schema. SQLite shares the namespace
/// too; MySQL names indexes per table.
///
/// [`SchemaDiffer::diff`] fails with these, so `prax migrate dev` and
/// `diff` write nothing; `prax validate` reports them too.
#[must_use]
pub fn index_name_conflicts(schema: &Schema) -> Vec<String> {
    index_conflicts(schema, NameRules::of(schema, None))
}

/// Whose naming rules a schema's names follow: the backend's when it is
/// known, else the schema's provider's (PostgreSQL's when it names none).
#[derive(Clone, Copy, PartialEq, Eq)]
enum NameRules {
    /// Names cut to 63 bytes; tables, views, sequences, composite types,
    /// indexes and index-backed constraints share a namespace per
    /// database schema, and enums, composite types and row types another.
    Postgres,
    /// Tables, views and indexes share a namespace; a primary key has no
    /// name of its own there.
    Sqlite,
    /// Indexes are named per table; tables and views share a namespace.
    MySql,
    /// Indexes are named per table; tables and views share a namespace.
    Mssql,
    /// DuckDB: tables, views and indexes share a namespace.
    DuckDb,
    /// MongoDB: indexes are named per collection, and nothing else here.
    MongoDb,
}

impl NameRules {
    fn of(schema: &Schema, backend: Option<SqlBackend>) -> Self {
        use prax_schema::ast::DatabaseProvider;
        match backend {
            Some(SqlBackend::Postgres) => Self::Postgres,
            Some(SqlBackend::MySql) => Self::MySql,
            Some(SqlBackend::Sqlite) => Self::Sqlite,
            Some(SqlBackend::Mssql) => Self::Mssql,
            Some(SqlBackend::DuckDb) => Self::DuckDb,
            None => match schema.datasource.as_ref().map(|d| &d.provider) {
                None | Some(DatabaseProvider::PostgreSQL) => Self::Postgres,
                Some(DatabaseProvider::MySQL | DatabaseProvider::MariaDB) => Self::MySql,
                Some(DatabaseProvider::SQLite) => Self::Sqlite,
                Some(DatabaseProvider::SqlServer) => Self::Mssql,
                Some(DatabaseProvider::DuckDB) => Self::DuckDb,
                Some(DatabaseProvider::MongoDB) => Self::MongoDb,
            },
        }
    }

    /// The backend with these rules (none for MongoDB, which has no SQL).
    fn backend(self) -> Option<SqlBackend> {
        match self {
            Self::Postgres => Some(SqlBackend::Postgres),
            Self::Sqlite => Some(SqlBackend::Sqlite),
            Self::MySql => Some(SqlBackend::MySql),
            Self::Mssql => Some(SqlBackend::Mssql),
            Self::DuckDb => Some(SqlBackend::DuckDb),
            Self::MongoDb => None,
        }
    }

    /// Whether indexes (and index-backed constraints) share the database
    /// schema's namespace with tables, rather than being named per table.
    fn indexes_shared(self) -> bool {
        matches!(self, Self::Postgres | Self::Sqlite | Self::DuckDb)
    }
}

/// [`index_name_conflicts`] under `rules`.
fn index_conflicts(schema: &Schema, rules: NameRules) -> Vec<String> {
    index_checks(schema, rules, false)
}

/// [`index_conflicts`], or with `sequences` the clashes of a sequence with
/// an index or index-backed constraint, as [`sequence_name_warnings`]
/// reports them.
fn index_checks(schema: &Schema, rules: NameRules, sequences: bool) -> Vec<String> {
    let truncate = rules == NameRules::Postgres;
    let shared = rules.indexes_shared();
    let mut models: Vec<&Model> = schema.models.values().collect();
    models.sort_by_key(|m| m.name());
    let mut declared: Vec<DeclaredName> = Vec::new();
    for model in models {
        let mut push = |name: String, declaration: String, kind: NameKind| {
            declared.push(DeclaredName {
                model: format!("model {}", model.name()),
                name,
                declaration,
                kind,
            });
        };
        if shared {
            push(
                model.table_name().to_string(),
                format!("the table of model {}", model.name()),
                NameKind::Table,
            );
        }
        // A named primary key is PostgreSQL's (SQLite's has no name in the
        // namespace; SQL Server names its own).
        if truncate {
            push(
                primary_key_name(model),
                format!("the primary key of model {}", model.name()),
                NameKind::PrimaryKey,
            );
            for (name, declaration) in sequences_of(model) {
                push(name, declaration, NameKind::Sequence);
            }
        }
        for attr in &model.attributes {
            if attr.name() != "index" && attr.name() != "unique" {
                continue;
            }
            // A `@@unique` with no method, operator class or predicate is
            // a UNIQUE constraint.
            let expressions = matches!(
                attr.index_key_list(),
                Some(prax_schema::ast::AttributeValue::IndexKeyList(_))
            );
            let constraint = attr.is("unique")
                && !expressions
                && ["where", "type", "ops", "m", "ef_construction", "lists"]
                    .iter()
                    .all(|a| attr.get_arg(a).is_none());
            let kind = if constraint {
                NameKind::Unique
            } else {
                NameKind::Index
            };
            if let Some(name) = model_index_name(model, attr) {
                push(name, render_model_attribute(attr), kind);
            }
        }
        for field in model.fields.values() {
            if field.is_relation() {
                continue;
            }
            let Some(unique) = field.get_attribute("unique") else {
                continue;
            };
            let name = match unique.get_arg("map").and_then(|v| v.as_string()) {
                Some(name) => name.to_string(),
                None if truncate => {
                    pg_object_name(model.table_name(), Some(field_column_name(field)), "key")
                }
                None => format!("{}_{}_key", model.table_name(), field_column_name(field)),
            };
            push(
                name,
                format!("@unique on {}", field.name()),
                NameKind::Unique,
            );
        }
        for field in model.fields.values().filter(|f| f.is_relation()) {
            let Some(relation) = field.extract_attributes().relation else {
                continue;
            };
            if relation.fields.is_empty() || relation.references.is_empty() {
                continue;
            }
            let name = relation.map.clone().unwrap_or_else(|| {
                let columns: Vec<String> = relation
                    .fields
                    .iter()
                    .map(|f| index_column_name(model, f))
                    .collect();
                format!("fk_{}_{}", model.table_name(), columns.join("_"))
            });
            push(
                name,
                format!("@relation on {}", field.name()),
                NameKind::ForeignKey,
            );
        }
    }

    if shared {
        let mut views: Vec<_> = schema.views.values().collect();
        views.sort_by_key(|v| v.name());
        for view in views {
            declared.push(DeclaredName {
                model: format!("view {}", view.name()),
                name: view.view_name().to_string(),
                declaration: format!("the view {}", view.name()),
                kind: NameKind::View,
            });
        }
    }

    if truncate {
        for sequence in schema.sequences.values() {
            declared.push(DeclaredName {
                model: format!("sequence {}", sequence.name()),
                name: sequence.database_name().to_string(),
                declaration: "the sequence".to_string(),
                kind: NameKind::Table,
            });
        }
    }

    let kept = |name: &str| {
        if truncate {
            pg_identifier(name)
        } else {
            name.to_string()
        }
    };
    let mut conflicts = Vec::new();
    let is_sequence = |kind: NameKind| kind == NameKind::Sequence;
    for (i, first) in declared.iter().enumerate() {
        let Some(second) = declared[i + 1..].iter().find(|other| {
            (is_sequence(first.kind) || is_sequence(other.kind)) == sequences
                && first
                    .kind
                    .clash(other.kind, other.model == first.model, shared)
                && kept(&other.name) == kept(&first.name)
        }) else {
            continue;
        };
        let name = kept(&first.name);
        if sequences {
            let (sequence, other) = if is_sequence(first.kind) {
                (first, second)
            } else {
                (second, first)
            };
            conflicts.push(sequence_name_warning(
                &format!("{}: {}", sequence.model, sequence.declaration),
                &format!("{}: {}", other.model, other.declaration),
                &name,
            ));
            continue;
        }
        let truncated = if first.name != second.name {
            format!(
                " (PostgreSQL cuts names to 63 bytes: \"{}\" and \"{}\" are both \"{name}\")",
                first.name, second.name
            )
        } else {
            String::new()
        };
        conflicts.push(if first.model == second.model {
            format!(
                "{}: {} and {} are both named \"{name}\"{truncated}, but a table's \
                 indexes and constraints need names of their own; give one of them its own \
                 name with `map:` (e.g. `map: \"{}_2\"`)",
                first.model,
                first.declaration,
                second.declaration,
                clip_to_bytes(&name, PG_MAX_IDENTIFIER_BYTES - 2)
            )
        } else {
            format!(
                "{}: {} and {}: {} are both named \"{name}\"{truncated}, but index, \
                 constraint, table and view names share one namespace per database schema; \
                 give one of them its own name with `map:` (e.g. `map: \"{}_2\"`)",
                first.model,
                first.declaration,
                second.model,
                second.declaration,
                clip_to_bytes(&name, PG_MAX_IDENTIFIER_BYTES - 2)
            )
        });
    }
    conflicts
}

/// The sequences a model's serial columns (`@auto`,
/// `@default(autoincrement())`) get on PostgreSQL: `<table>_<column>_seq`
/// (cut as PostgreSQL cuts it), with the declaration making each.
fn sequences_of(model: &Model) -> Vec<(String, String)> {
    model
        .fields
        .values()
        .filter(|f| !f.is_relation() && is_auto_increment(f))
        .map(|f| {
            (
                pg_object_name(model.table_name(), Some(field_column_name(f)), "seq"),
                format!("the sequence of {}", f.name()),
            )
        })
        .collect()
}

/// Every name two of `schema`'s database objects share in one namespace,
/// as a message naming both declarations. Empty when every name is
/// distinct.
///
/// - Tables and views (materialized or not) share one namespace per
///   database schema on every SQL database. On PostgreSQL (and when the
///   schema names no provider) so do serial columns' sequences and
///   composite types (the relation namespace), and enums, composite types
///   and the row type every table and view has share the type namespace.
/// - A table's columns need names of their own (two fields `@map`ped to
///   one column, or a field named as another's `@map`).
///
/// On PostgreSQL names are compared as the database keeps them, cut to 63
/// bytes. MongoDB has none of these. [`index_name_conflicts`] covers
/// indexes and constraints.
///
/// [`SchemaDiffer::diff`] fails with these, so `prax migrate dev` and
/// `diff` write nothing; `prax validate` reports them too.
///
/// `backend` says whose rules apply; `None` takes them from the schema's
/// provider (PostgreSQL's when it names none).
///
/// A serial column's sequence sharing a relation's name is no conflict:
/// PostgreSQL picks another name for the sequence when the name is taken.
/// [`sequence_name_warnings`] reports those.
#[must_use]
pub fn namespace_conflicts(schema: &Schema, backend: Option<SqlBackend>) -> Vec<String> {
    namespace_checks(schema, backend, false)
}

/// Every name a serial column's sequence (PostgreSQL's
/// `<table>_<column>_seq`) shares with another relation (a table, view,
/// composite type, index or index-backed constraint), as a warning naming
/// both. PostgreSQL picks another name for the sequence when a relation
/// already has its name as the column is created (`ChooseRelationName`),
/// so that order works; creating the other relation after the sequence
/// fails, as its name is taken. Empty unless PostgreSQL's rules apply
/// (`backend`, else the schema's provider).
#[must_use]
pub fn sequence_name_warnings(schema: &Schema, backend: Option<SqlBackend>) -> Vec<String> {
    let mut warnings = namespace_checks(schema, backend, true);
    warnings.extend(index_checks(schema, NameRules::of(schema, backend), true));
    warnings
}

/// The warning for a sequence (`sequence`) and another relation (`other`)
/// both named `name`.
fn sequence_name_warning(sequence: &str, other: &str, name: &str) -> String {
    format!(
        "{sequence} and {other} are both named \"{name}\": PostgreSQL picks another name for \
         the sequence when the name is taken as the column is created, but the other relation \
         created after the sequence fails, as its name is taken; give one of them its own name \
         (`@@map`, or `map:` for an index)"
    )
}

/// [`namespace_conflicts`], or with `sequences` the clashes of a sequence
/// with another relation, as [`sequence_name_warnings`] reports them.
fn namespace_checks(schema: &Schema, backend: Option<SqlBackend>, sequences: bool) -> Vec<String> {
    let rules = NameRules::of(schema, backend);
    if rules == NameRules::MongoDb {
        return Vec::new();
    }
    let postgres = rules == NameRules::Postgres;
    let kept = |name: &str| {
        if postgres {
            pg_identifier(name)
        } else {
            name.to_string()
        }
    };
    let truncated = |a: &str, b: &str, name: &str| {
        if a != b {
            format!(" (PostgreSQL cuts names to 63 bytes: \"{a}\" and \"{b}\" are both \"{name}\")")
        } else {
            String::new()
        }
    };
    let mut conflicts = Vec::new();

    // Database objects: what declares each, its name, whether it is in
    // the relation and the type namespace, and whether it is a sequence
    // (PostgreSQL picks another name for a serial column's sequence when
    // another sequence has its name).
    struct Object {
        owner: String,
        name: String,
        relation: bool,
        is_type: bool,
        sequence: bool,
    }
    let mut objects: Vec<Object> = Vec::new();
    let mut models: Vec<&Model> = schema.models.values().collect();
    models.sort_by_key(|m| m.name());
    for model in &models {
        objects.push(Object {
            owner: format!("model {} (table \"{}\")", model.name(), model.table_name()),
            name: model.table_name().to_string(),
            relation: true,
            is_type: postgres,
            sequence: false,
        });
        if postgres {
            for (name, declaration) in sequences_of(model) {
                objects.push(Object {
                    owner: format!("model {}: {declaration} (\"{name}\")", model.name()),
                    name,
                    relation: true,
                    is_type: false,
                    sequence: true,
                });
            }
        }
    }
    let mut views: Vec<&View> = schema.views.values().collect();
    views.sort_by_key(|v| v.name());
    for view in views {
        let kind = if view.is_materialized() || view.declares_timescale() {
            "materialized view"
        } else {
            "view"
        };
        objects.push(Object {
            owner: format!("{kind} {} (\"{}\")", view.name(), view.view_name()),
            name: view.view_name().to_string(),
            relation: true,
            is_type: postgres,
            sequence: false,
        });
    }
    if postgres {
        for sequence in schema.sequences.values() {
            objects.push(Object {
                owner: format!(
                    "sequence {} (\"{}\")",
                    sequence.name(),
                    sequence.database_name()
                ),
                name: sequence.database_name().to_string(),
                relation: true,
                is_type: false,
                sequence: false,
            });
        }
        let mut enums: Vec<_> = schema.enums.values().collect();
        enums.sort_by_key(|e| e.name());
        for enum_def in enums {
            objects.push(Object {
                owner: format!(
                    "enum {} (type \"{}\")",
                    enum_def.name(),
                    enum_def.database_name()
                ),
                name: enum_def.database_name().to_string(),
                relation: false,
                is_type: true,
                sequence: false,
            });
        }
        let mut types: Vec<_> = schema.types.values().collect();
        types.sort_by_key(|t| t.name.as_str().to_string());
        for composite in types {
            objects.push(Object {
                owner: format!(
                    "type {} (composite type \"{}\")",
                    composite.name, composite.name
                ),
                name: composite.name.to_string(),
                relation: true,
                is_type: true,
                sequence: false,
            });
        }
    }
    for (i, first) in objects.iter().enumerate() {
        let Some(second) = objects[i + 1..].iter().find(|other| {
            // Two sequences never clash (PostgreSQL picks another name),
            // and a sequence and another relation are only a warning.
            (first.sequence || other.sequence) == sequences
                && !(first.sequence && other.sequence)
                && kept(&other.name) == kept(&first.name)
                && ((first.relation && other.relation) || (first.is_type && other.is_type))
        }) else {
            continue;
        };
        let name = kept(&first.name);
        if sequences {
            let (sequence, other) = if first.sequence {
                (first, second)
            } else {
                (second, first)
            };
            conflicts.push(sequence_name_warning(&sequence.owner, &other.owner, &name));
            continue;
        }
        let namespace = if first.relation && second.relation {
            if postgres {
                "tables, views, materialized views, sequences and composite types share one \
                 namespace per database schema"
            } else {
                "tables and views share one namespace"
            }
        } else {
            "enums, composite types and the row type of each table and view share one type \
             namespace per database schema"
        };
        conflicts.push(format!(
            "{} and {} are both named \"{name}\"{}, but {namespace}; give one of them its own \
             name with `@@map`",
            first.owner,
            second.owner,
            truncated(&first.name, &second.name, &name)
        ));
    }

    if sequences {
        return conflicts;
    }

    // Each table's columns.
    for model in &models {
        let fields: Vec<&Field> = model.fields.values().filter(|f| !f.is_relation()).collect();
        for (i, first) in fields.iter().enumerate() {
            let column = field_column_name(first);
            let Some(second) = fields[i + 1..]
                .iter()
                .find(|other| kept(field_column_name(other)) == kept(column))
            else {
                continue;
            };
            let name = kept(column);
            conflicts.push(format!(
                "model {}: fields {} and {} are both column \"{name}\"{}, but a table's columns \
                 need names of their own; give one of them its own column name with `@map`",
                model.name(),
                first.name(),
                second.name(),
                truncated(column, field_column_name(second), &name)
            ));
        }
    }
    conflicts
}

/// Every name clash in `schema` under `backend`'s rules (`None`: the
/// schema's provider's): [`namespace_conflicts`], then
/// [`index_name_conflicts`]. `prax validate`, `prax migrate dev` and
/// [`SchemaDiffer::diff`] report these.
#[must_use]
pub fn name_conflicts(schema: &Schema, backend: Option<SqlBackend>) -> Vec<String> {
    let mut conflicts = namespace_conflicts(schema, backend);
    conflicts.extend(index_conflicts(schema, NameRules::of(schema, backend)));
    conflicts
}

/// Each `@@check` of `model` with the name of another constraint of it, a
/// key or a unique, as a message.
fn check_name_clashes(model: &Model) -> Vec<String> {
    let name = |attr: &prax_schema::ast::Attribute| {
        let given = attr.get_arg("map").or_else(|| attr.get_arg("name"));
        given.and_then(|v| v.as_string()).map(str::to_string)
    };
    let mut others: HashSet<String> = model
        .attributes
        .iter()
        // One with `where:` is an index, not a constraint.
        .filter(|a| a.is("id") || (a.is("unique") && a.get_arg("where").is_none()))
        .filter_map(name)
        .collect();
    for field in model.fields.values() {
        let named = field.attributes.iter();
        others.extend(
            named
                .filter(|a| a.is("id") || a.is("unique") || a.is("relation"))
                .filter_map(name),
        );
    }
    model
        .attributes
        .iter()
        .filter(|a| a.is("check"))
        .filter_map(name)
        .filter(|name| others.contains(name))
        .map(|name| {
            format!(
                "model {}: a @@check and another constraint are both named \"{name}\"; a \
                 table's constraints need different names",
                model.name()
            )
        })
        .collect()
}

/// Every name `schema` gives explicitly that PostgreSQL would cut (over
/// 63 bytes), as a message naming it, where it is given and its length: a
/// table's or enum's `@@map`, a column's `@map`, the `map:` (or `name:`) of
/// an `@@index`, `@@unique`, `@unique`, `@relation`, `@id` or `@@id`. A
/// derived name over 63 bytes is not one: it is compared and emitted as
/// PostgreSQL keeps it. Empty unless the schema is PostgreSQL's (or names
/// no provider).
///
/// [`SchemaDiffer::diff`] fails with these, and `prax validate` and `prax
/// migrate dev` report them as schema errors.
#[must_use]
pub fn identifier_length_problems(schema: &Schema) -> Vec<String> {
    if !names_are_truncated(schema) {
        return Vec::new();
    }
    let mut problems = Vec::new();
    let mut check = |owner: String, given: String, name: &str| {
        if name.len() > PG_MAX_IDENTIFIER_BYTES {
            problems.push(format!(
                "{owner}: {given} names \"{name}\", which is {} bytes, but PostgreSQL names are \
                 at most {PG_MAX_IDENTIFIER_BYTES} bytes (it would cut it to \"{}\"); give it a \
                 shorter name",
                name.len(),
                pg_identifier(name)
            ));
        }
    };
    let named = |attr: &prax_schema::ast::Attribute, args: &[&str]| -> Option<String> {
        args.iter()
            .find_map(|a| attr.get_arg(a))
            .and_then(|v| v.as_string())
            .map(str::to_string)
    };
    let mut clashes = Vec::new();
    let mut models: Vec<&Model> = schema.models.values().collect();
    models.sort_by_key(|m| m.name());
    for model in models {
        let owner = format!("model {}", model.name());
        for attr in &model.attributes {
            let name = match attr.name() {
                "map" => attr
                    .first_arg()
                    .and_then(|v| v.as_string())
                    .map(str::to_string),
                "index" | "unique" => named(attr, &["map", "name"]),
                "id" | "check" => named(attr, &["map"]),
                _ => None,
            };
            if let Some(name) = name {
                check(owner.clone(), render_model_attribute(attr), &name);
            }
        }
        clashes.extend(check_name_clashes(model));
        for field in model.fields.values() {
            for attr in &field.attributes {
                let name = match attr.name() {
                    "map" => attr
                        .first_arg()
                        .and_then(|v| v.as_string())
                        .map(str::to_string),
                    "unique" | "id" | "relation" => named(attr, &["map"]),
                    _ => None,
                };
                if let Some(name) = name {
                    check(
                        owner.clone(),
                        format!("@{} on {}", attr.name(), field.name()),
                        &name,
                    );
                }
            }
        }
    }
    let mut enums: Vec<_> = schema.enums.values().collect();
    enums.sort_by_key(|e| e.name());
    for enum_def in enums {
        if let Some(name) = enum_def
            .attributes
            .iter()
            .find(|a| a.is("map"))
            .and_then(|a| a.first_arg())
            .and_then(|v| v.as_string())
        {
            check(
                format!("enum {}", enum_def.name()),
                "@@map".to_string(),
                name,
            );
        }
    }
    for sequence in schema.sequences.values() {
        check(
            format!("sequence {}", sequence.name()),
            "its name".to_string(),
            sequence.database_name(),
        );
    }
    problems.extend(clashes);
    problems
}

/// `schema` with every name it leaves to be derived that is over 63 bytes
/// pinned to the name PostgreSQL keeps for it (cut to 63 bytes, see
/// [`pg_identifier`]): a model's table (`@@map`), a field's column
/// (`@map`), an enum's type (`@@map`), and a relation's foreign key
/// (`fk_<table>_<columns>`, `map:`). `None` when no name needs it. Index
/// names are cut where they are derived (see [`names_as_kept`]).
/// `schema` with each enum field's default written as the value the
/// database stores: `@default(read_only)` on a value declared `read_only
/// @map("read only")` is `'read only'`, not `'read_only'` (which the enum
/// does not have). `None` when no default names a mapped value.
fn enum_defaults_as_stored(schema: &Schema) -> Option<Schema> {
    use prax_schema::ast::AttributeValue;
    let stored = |enum_def: &prax_schema::ast::Enum, value: &AttributeValue| match value {
        AttributeValue::Ident(name) => enum_def
            .variants
            .iter()
            .find(|v| v.name() == name.as_str() && v.db_value() != v.name())
            .map(|v| AttributeValue::String(v.db_value().to_string())),
        _ => None,
    };
    let mut kept = schema.clone();
    let mut changed = false;
    for model in kept.models.values_mut() {
        for field in model.fields.values_mut() {
            let (FieldType::Enum(name) | FieldType::Model(name)) = &field.field_type else {
                continue;
            };
            let Some(enum_def) = schema.enums.get(name.as_str()) else {
                continue;
            };
            let Some(default) = field.attributes.iter_mut().find(|a| a.is("default")) else {
                continue;
            };
            let Some(arg) = default.args.first_mut() else {
                continue;
            };
            // `[a, b]` reads as a list of field references.
            if let AttributeValue::FieldRefList(names) = &arg.value {
                arg.value = AttributeValue::Array(
                    names
                        .iter()
                        .map(|n| AttributeValue::Ident(n.as_str().into()))
                        .collect(),
                );
            }
            match &mut arg.value {
                AttributeValue::Array(items) => {
                    for item in items.iter_mut() {
                        if let Some(value) = stored(enum_def, item) {
                            *item = value;
                            changed = true;
                        }
                    }
                }
                value => {
                    if let Some(new) = stored(enum_def, value) {
                        *value = new;
                        changed = true;
                    }
                }
            }
        }
    }
    changed.then_some(kept)
}

fn names_as_postgres_keeps_them(schema: &Schema) -> Option<Schema> {
    use prax_schema::ast::{Attribute, AttributeArg, AttributeValue, Ident, Span};
    let long = |name: &str| name.len() > PG_MAX_IDENTIFIER_BYTES;
    let map = |name: &str| {
        let span = Span::new(0, 0);
        Attribute::new(
            Ident::new("map", span),
            vec![AttributeArg::positional(
                AttributeValue::String(pg_identifier(name)),
                span,
            )],
            span,
        )
    };
    let mut kept = schema.clone();
    let mut changed = false;
    for model in kept.models.values_mut() {
        if !model.attributes.iter().any(|a| a.is("map")) && long(model.name()) {
            let attr = map(model.name());
            model.attributes.push(attr);
            changed = true;
        }
        for field in model.fields.values_mut() {
            if !field.is_relation() && !field.has_attribute("map") && long(field.name()) {
                let attr = map(field.name());
                field.attributes.push(attr);
                changed = true;
            }
        }
    }
    for model in kept.models.values_mut() {
        let table = model.table_name().to_string();
        let derived: Vec<(String, String)> = model
            .fields
            .values()
            .filter_map(|field| {
                let relation = field.extract_attributes().relation?;
                if relation.fields.is_empty() || relation.map.is_some() {
                    return None;
                }
                let columns: Vec<String> = relation
                    .fields
                    .iter()
                    .map(|f| index_column_name(model, f))
                    .collect();
                let name = format!("fk_{table}_{}", columns.join("_"));
                long(&name).then(|| (field.name().to_string(), pg_identifier(&name)))
            })
            .collect();
        for (field_name, name) in derived {
            if let Some(attr) = model
                .fields
                .get_mut(field_name.as_str())
                .and_then(|f| f.attributes.iter_mut().find(|a| a.is("relation")))
            {
                let span = attr.span;
                attr.args.push(AttributeArg::named(
                    Ident::new("map", span),
                    AttributeValue::String(name),
                    span,
                ));
                changed = true;
            }
        }
    }
    for enum_def in kept.enums.values_mut() {
        if !enum_def.attributes.iter().any(|a| a.is("map")) && long(enum_def.name()) {
            let attr = map(enum_def.name());
            enum_def.attributes.push(attr);
            changed = true;
        }
    }
    changed.then_some(kept)
}

/// Cut each derived name of `indexes` (of `schema`) to the name the
/// database keeps for it (PostgreSQL: 63 bytes); an explicit one is never
/// over (see [`identifier_length_problems`]).
fn names_as_kept(indexes: &mut [IndexDiff], schema: &Schema) {
    if names_are_truncated(schema) {
        for index in indexes.iter_mut().filter(|i| !i.explicit_name) {
            index.name = pg_identifier(&index.name);
        }
    }
}

/// Every relation of `schema` whose `references:` is neither its model's
/// primary key nor one of its unique keys (`@unique`, `@@unique` without
/// `where:`, in any column order), as a message naming the relation and
/// the referenced fields: a foreign key can only reference such a key, so
/// removing the `@unique` a relation references (and keeping the
/// relation) is an error. That holds on PostgreSQL, SQLite and SQL Server
/// (and when the schema names no provider). MySQL (InnoDB) only needs the
/// referenced columns indexed, unique or not: an index (the primary key,
/// a unique or a plain one) whose first columns are the referenced ones,
/// in order. Empty for a MongoDB schema (no foreign keys).
///
/// [`SchemaDiffer::diff`] fails with these, and `prax validate` and `prax
/// migrate dev` report them as schema errors.
#[must_use]
pub fn relation_reference_problems(schema: &Schema) -> Vec<String> {
    if matches!(
        schema.datasource.as_ref().map(|d| &d.provider),
        Some(&prax_schema::ast::DatabaseProvider::MongoDB)
    ) {
        return Vec::new();
    }
    let sorted = |mut names: Vec<String>| {
        names.sort();
        names
    };
    // The unique keys of `model`, each as its sorted field names.
    let keys = |model: &Model| -> Vec<Vec<String>> {
        let mut keys: Vec<Vec<String>> = model
            .fields
            .values()
            .filter(|f| !f.is_relation() && (f.has_attribute("id") || f.has_attribute("unique")))
            .map(|f| vec![f.name().to_string()])
            .collect();
        for attr in &model.attributes {
            let partial = attr.get_arg("where").is_some();
            if !(attr.is("id") || (attr.is("unique") && !partial)) {
                continue;
            }
            if let Some(names) = attr.index_key_list().and_then(|v| v.as_field_names()) {
                keys.push(sorted(names.into_iter().map(str::to_string).collect()));
            }
        }
        keys
    };
    let mysql = schema
        .datasource
        .as_ref()
        .is_some_and(|d| d.provider.is_mysql());
    // The indexes of `model` (MySQL), each as its field names in order:
    // the primary key, each `@unique`, each `@@unique` and `@@index`.
    let indexes = |model: &Model| -> Vec<Vec<String>> {
        let mut indexes: Vec<Vec<String>> = Vec::new();
        let ids: Vec<String> = model
            .fields
            .values()
            .filter(|f| !f.is_relation() && f.has_attribute("id"))
            .map(|f| f.name().to_string())
            .collect();
        if !ids.is_empty() {
            indexes.push(ids);
        }
        indexes.extend(
            model
                .fields
                .values()
                .filter(|f| !f.is_relation() && f.has_attribute("unique"))
                .map(|f| vec![f.name().to_string()]),
        );
        for attr in &model.attributes {
            if !(attr.is("id") || attr.is("unique") || attr.is("index")) {
                continue;
            }
            if let Some(names) = attr.index_key_list().and_then(|v| v.as_field_names()) {
                indexes.push(names.into_iter().map(str::to_string).collect());
            }
        }
        indexes
    };
    let mut models: Vec<&Model> = schema.models.values().collect();
    models.sort_by_key(|m| m.name());
    let mut problems = Vec::new();
    for model in models {
        for field in model.fields.values().filter(|f| f.is_relation()) {
            let attrs = field.extract_attributes();
            let Some(relation) = &attrs.relation else {
                continue;
            };
            if relation.fields.is_empty() || relation.references.is_empty() {
                continue;
            }
            let FieldType::Model(target_name) = &field.field_type else {
                continue;
            };
            let Some(target) = schema.models.get(target_name.as_str()) else {
                continue;
            };
            let references: Vec<String> =
                relation.references.iter().map(|r| r.to_string()).collect();
            let referenced: Vec<String> = references
                .iter()
                .map(|r| format!("{}.{r}", target.name()))
                .collect();
            if mysql {
                if indexes(target)
                    .iter()
                    .any(|index| index.starts_with(&references))
                {
                    continue;
                }
                problems.push(format!(
                    "relation {}.{} references {}, which no index of model {} covers: MySQL \
                     needs an index whose first columns are the referenced ones; add \
                     `@@unique([{}])` to {}, or reference its primary key",
                    model.name(),
                    field.name(),
                    referenced.join(", "),
                    target.name(),
                    references.join(", "),
                    target.name(),
                ));
                continue;
            }
            if keys(target).contains(&sorted(references.clone())) {
                continue;
            }
            let suggestion = if references.len() == 1 {
                format!("add `@unique` to {}", referenced[0])
            } else {
                format!(
                    "add `@@unique([{}])` to {}",
                    references.join(", "),
                    target.name()
                )
            };
            problems.push(format!(
                "relation {}.{} references {}, which is neither the primary key nor a unique \
                 key of model {}: a foreign key can only reference one; {suggestion}, or \
                 reference its primary key",
                model.name(),
                field.name(),
                referenced.join(", "),
                target.name(),
            ));
        }
    }
    problems
}

/// Schema differ for comparing schemas.
pub struct SchemaDiffer {
    /// Source schema (current database state).
    source: Option<Schema>,
    /// Target schema (desired state).
    target: Schema,
    /// Extensions known to be installed in the database, if introspected.
    installed_extensions: Option<Vec<String>>,
    /// Extensions the project's existing migration files create, if read.
    migrated_extensions: Option<Vec<String>>,
    /// The database's TimescaleDB state, if introspected.
    timescale_catalog: Option<TimescaleCatalog>,
    /// The backend the diff is generated for, if known.
    backend: Option<SqlBackend>,
    /// PostgreSQL's form of the target's expressions, when read.
    canonical: CanonicalForms,
    /// What the database's existing views read, when introspected.
    view_dependencies: Option<Vec<ViewDependency>>,
    /// The database's definitions of its existing views (by name), when
    /// read.
    view_definitions: HashMap<String, String>,
}

impl SchemaDiffer {
    /// Create a new differ with only the target schema.
    pub fn new(target: Schema) -> Self {
        Self {
            source: None,
            target,
            installed_extensions: None,
            migrated_extensions: None,
            timescale_catalog: None,
            backend: None,
            canonical: CanonicalForms::new(),
            view_dependencies: None,
            view_definitions: HashMap::new(),
        }
    }

    /// Set the database's definitions of its existing views (PostgreSQL:
    /// `pg_get_viewdef`).
    /// [`diff`](Self::diff) then decides whether a view changed on
    /// PostgreSQL's definitions: one whose SQL differs, as written, from
    /// the database's is recreated only when PostgreSQL's form of the
    /// schema's SQL ([`CanonicalKind::View`], see
    /// [`with_canonical_forms`](Self::with_canonical_forms)) is not its
    /// definition; when it is, only prax's record of its SQL is written
    /// again ([`SchemaDiff::record_views`]). A view
    /// without PostgreSQL's form of its SQL is compared as written.
    #[must_use]
    pub fn with_view_definitions(mut self, definitions: Vec<ViewDefinition>) -> Self {
        self.view_definitions = definitions
            .into_iter()
            .map(|d| (d.view, d.viewdef))
            .collect();
        self
    }

    /// Set what the database's existing views read (PostgreSQL: from
    /// `pg_depend`). [`diff`](Self::diff) then recreates every existing
    /// view a change reaches: one reading a column retyped or dropped, or
    /// a table dropped, and every view reading one of those (or a view
    /// altered or dropped), directly or not, materialized ones too. One the
    /// schema declares is recreated from its SQL; one it does not is
    /// dropped (as every view it does not declare). A declared view whose
    /// SQL is unchanged but reads a column or table the schema drops is an
    /// error. Without them, only views whose SQL names an altered view are
    /// recreated.
    #[must_use]
    pub fn with_view_dependencies(mut self, dependencies: Vec<ViewDependency>) -> Self {
        self.view_dependencies = Some(dependencies);
        self
    }

    /// Compare the target's SQL expressions (column defaults) in
    /// PostgreSQL's form: `forms` holds PostgreSQL's rendering of the
    /// expressions [`crate::canonical_requests`] listed (see
    /// [`crate::canonical`]). An expression without one is compared as
    /// written. The generated DDL still uses the schema's text.
    #[must_use]
    pub fn with_canonical_forms(mut self, forms: CanonicalForms) -> Self {
        self.canonical = forms;
        self
    }

    /// Set the backend the diff will be generated for. Columns to create
    /// are then also checked against it: on PostgreSQL a `@db.*` type
    /// PostgreSQL does not have (`@db.TinyText`, `@db.NVarChar`, ...) is an
    /// error naming the field, as is `@db.Citext` without the `citext`
    /// extension declared or installed.
    #[must_use]
    pub fn with_backend(mut self, backend: SqlBackend) -> Self {
        self.backend = Some(backend);
        self
    }

    /// Set the source schema.
    pub fn with_source(mut self, source: Schema) -> Self {
        self.source = Some(source);
        self
    }

    /// Set the extensions installed in the database (names or aliases).
    ///
    /// When set, this takes precedence over the source schema's datasource
    /// extensions when deciding which extensions to create.
    ///
    /// [`diff`](Self::diff) adds a `create_extensions` entry (rendered as
    /// `CREATE EXTENSION IF NOT EXISTS`) for every extension the target's
    /// datasource declares that is not installed. A source schema built by
    /// introspecting tables carries no `extensions`, so callers diffing
    /// against an introspected database should pass the database's installed
    /// extensions here; otherwise every migration repeats the
    /// `CREATE EXTENSION IF NOT EXISTS` statements.
    #[must_use]
    pub fn with_installed_extensions(mut self, names: Vec<String>) -> Self {
        self.installed_extensions = Some(names);
        self
    }

    /// Set the extensions the project's existing migration files create
    /// (see [`extensions_created_by`]): the files, not the database, are
    /// then the source of truth for extensions.
    ///
    /// When set, [`diff`](Self::diff) adds a `create_extensions` entry for
    /// every extension the target's datasource declares that none of
    /// `names` is, whether or not the database has it installed, so a
    /// database built from the migration files alone (a fresh one, or one
    /// `migrate reset` emptied) gets it too. The installed extensions still
    /// count as available to the columns being created.
    #[must_use]
    pub fn with_migrated_extensions(mut self, names: Vec<String>) -> Self {
        self.migrated_extensions = Some(names);
        self
    }

    /// Set the database's TimescaleDB state.
    ///
    /// The catalog, not the source schema, is the source of Timescale state;
    /// without one the database is treated as having none. [`diff`](Self::diff)
    /// ignores it unless the target opts in
    /// ([`crate::timescale::opts_into_timescale`]); when it does, every
    /// hypertable the target models must declare `@@timescale.hypertable`.
    #[must_use]
    pub fn with_timescale_catalog(mut self, catalog: TimescaleCatalog) -> Self {
        self.timescale_catalog = Some(catalog);
        self
    }

    /// Compute the diff between schemas.
    ///
    /// Extensions are create-only: every extension the target's datasource
    /// declares that is not present becomes a `create_extensions` entry.
    /// "Present" means created by the migration files, when
    /// [`with_migrated_extensions`](Self::with_migrated_extensions) was
    /// given; else installed: the list passed to
    /// [`with_installed_extensions`](Self::with_installed_extensions), or else
    /// the source schema's datasource `extensions`, or else nothing. Pass the
    /// installed extensions when the source is introspected, or each
    /// migration re-emits `CREATE EXTENSION IF NOT EXISTS` for them.
    ///
    /// # Errors
    ///
    /// Returns [`crate::MigrationError::InvalidMigration`] when the target
    /// opts into TimescaleDB but the installed version is older than
    /// [`crate::timescale::TIMESCALE_MIN_VERSION`], when the target's
    /// `@@timescale.*` attributes are invalid, or when a TimescaleDB change
    /// cannot be made (see [`crate::timescale::diff_timescale`]).
    pub fn diff(&self) -> MigrateResult<SchemaDiff> {
        // An explicit name PostgreSQL would cut is an error; the derived
        // ones are compared and emitted as PostgreSQL keeps them.
        let problems = identifier_length_problems(&self.target);
        if !problems.is_empty() {
            return Err(MigrationError::InvalidMigration(problems.join("; ")));
        }
        let stored = enum_defaults_as_stored(&self.target);
        let target = stored.as_ref().unwrap_or(&self.target);
        let unordered = self
            .source
            .as_ref()
            .and_then(|source| crate::column_types::as_unordered(source, target));
        let target = unordered.as_ref().unwrap_or(target);
        if names_are_truncated(target)
            && self.backend.is_none_or(|b| b == SqlBackend::Postgres)
            && let Some(target) = names_as_postgres_keeps_them(target)
        {
            return self.diff_against(&target);
        }
        self.diff_against(target)
    }

    /// Whether existing view `name`, defined by `sql`, gets other columns
    /// than it has: PostgreSQL's columns of `sql` over the tables as the
    /// migration leaves them ([`CanonicalForms::view_columns_of`]) differ
    /// from the ones the view has in the database
    /// ([`CanonicalForms::current_view_columns_of`]), or they are not known
    /// for a `sql` with a select-list `*` reading a changed table by a
    /// schema-qualified name (it is recreated, to be sure). Only with the
    /// database's definitions (the view introspected); never offline.
    fn view_columns_change(&self, name: &str, sql: &str) -> bool {
        if !self.view_definitions.contains_key(name) {
            return false;
        }
        let Some(current) = self.canonical.current_view_columns_of(name, sql) else {
            return false;
        };
        if self.view_columns_unknown(name, sql) {
            return true;
        }
        self.canonical
            .view_columns_of(name, sql)
            .is_some_and(|columns| columns != current)
    }

    /// Whether the columns view `name` defined by `sql` has after the
    /// migration are not known: it reads a changed table by a
    /// schema-qualified name, not through its copy, and has a select-list
    /// `*` (without one, its columns do not follow its tables': a
    /// `count(*)` or a multiplication does not count).
    fn view_columns_unknown(&self, name: &str, sql: &str) -> bool {
        self.canonical.view_columns_unknown(name, sql) && crate::sql::sql_has_star(sql)
    }

    /// Check each declared view's fields against the columns its SQL
    /// produces: PostgreSQL's (the temporary view [`CanonicalKind::View`]
    /// rendered, reading the tables as the migration leaves them), else,
    /// for an existing view kept as it is, the columns introspection read.
    /// A declared field the view does not produce is an error naming the
    /// view and the field (the generated client would fail reading it); a
    /// column it produces that no field declares is a warning, for a view
    /// this migration creates or recreates (but a column of that name it
    /// drops from a table the view reads: the view no longer has it once
    /// the column is dropped). A view
    /// reading another view this migration creates or recreates is not
    /// checked (that one's columns may change with it), nor one whose
    /// columns are not known (offline, without `TEMP`, a `*` reading a
    /// changed table by a schema-qualified name). A view over tables this
    /// migration creates is checked, whether it names their schema or not:
    /// it is rendered over the tables, created with their columns in a
    /// batch that rolls back ([`TableChange::created`]; over temporary
    /// tables, found by an unqualified name only, without `CREATE` on the
    /// schema).
    fn check_view_columns(
        &self,
        result: &mut SchemaDiff,
        target_views: &[&View],
        source_views: &HashMap<&str, &View>,
        target: &Schema,
    ) -> MigrateResult<()> {
        let changed: HashSet<&str> = result
            .create_views
            .iter()
            .chain(&result.alter_views)
            .map(|v| v.view_name.as_str())
            .collect();
        let mut problems = Vec::new();
        for view in target_views {
            let name = view.view_name();
            let Some(sql) = view.resolved_sql(target) else {
                continue;
            };
            if self.view_columns_unknown(name, sql) {
                continue;
            }
            let produced: Vec<String> = match self.canonical.view_columns_of(name, sql) {
                Some(columns) => columns.to_vec(),
                None => match source_views.get(name) {
                    Some(existing)
                        if !changed.contains(name) && self.view_definitions.contains_key(name) =>
                    {
                        existing
                            .fields
                            .values()
                            .map(|f| field_column_name(f).to_string())
                            .collect()
                    }
                    _ => continue,
                },
            };
            let reads_changed = changed.iter().any(|other| {
                *other != name
                    && (crate::sql::sql_references(sql, other)
                        || self.view_dependencies.as_ref().is_some_and(|deps| {
                            deps.iter().any(|d| d.view == name && d.relation == *other)
                        }))
            });
            if reads_changed {
                continue;
            }
            let declared: Vec<(&str, &str)> = view
                .fields
                .values()
                .filter(|f| !f.is_relation())
                .map(|f| (f.name(), field_column_name(f)))
                .collect();
            for (field, column) in &declared {
                if produced.iter().any(|c| c == column) {
                    continue;
                }
                let field = if field == column {
                    format!("\"{field}\"")
                } else {
                    format!("\"{field}\" (column \"{column}\")")
                };
                problems.push(format!(
                    "view \"{name}\" declares field {field}, which its SQL does not produce \
                     (it produces {})",
                    produced.join(", ")
                ));
            }
            // Reported when the view is created or recreated (when its
            // columns are set), not on every diff.
            if !changed.contains(name) {
                continue;
            }
            // A column the migration drops from a table the view reads
            // (columns dropped are not simulated: the drop may be held
            // back).
            let dropped = |column: &str| {
                result.alter_models.iter().any(|alter| {
                    alter.drop_fields.iter().any(|c| c == column)
                        && (crate::sql::sql_references(sql, &alter.table_name)
                            || self.view_dependencies.as_ref().is_some_and(|deps| {
                                deps.iter()
                                    .any(|d| d.view == name && d.relation == alter.table_name)
                            }))
                })
            };
            for column in &produced {
                if !declared.iter().any(|(_, c)| c == column) && !dropped(column) {
                    result.warnings.push(format!(
                        "view \"{name}\" produces column \"{column}\", which the schema does not \
                         declare (the generated client does not read it)"
                    ));
                }
            }
        }
        if problems.is_empty() {
            return Ok(());
        }
        Err(MigrationError::InvalidMigration(format!(
            "{}; change the view's SQL (`@@sql`) or its fields",
            problems.join("; ")
        )))
    }

    /// The indexes of the materialized views: a view created or recreated
    /// gets the ones the target declares (and, recreated, loses the ones
    /// the database has that it does not declare); on one kept as it is,
    /// those the target adds are created and those it no longer declares
    /// dropped (an index whose definition changes is both).
    fn diff_view_indexes(
        &self,
        result: &mut SchemaDiff,
        source_views: &HashMap<&str, &View>,
        target_views: &HashMap<&str, &View>,
    ) -> MigrateResult<()> {
        let renamed = renamed_enum_values(self.source_schema(), &self.target);
        for view in result
            .create_views
            .iter_mut()
            .chain(&mut result.alter_views)
        {
            let Some(target_view) = target_views.get(view.view_name.as_str()) else {
                continue;
            };
            if !target_view.is_materialized() {
                continue;
            }
            view.indexes = view_indexes(target_view, &self.target, &RenamedValues::new())?;
            view.indexes.retain(|i| !i.unmanaged);
            if let (Some(previous), Some(source_view)) = (
                view.previous.as_mut(),
                source_views.get(view.view_name.as_str()),
            ) && source_view.is_materialized()
            {
                previous.indexes = view_indexes(source_view, self.source_schema(), &renamed)?;
                previous.indexes.retain(|i| !i.unmanaged);
                let (mut drops, creates) = self.view_index_changes(source_view, target_view)?;
                view.index_changes = creates
                    .into_iter()
                    .map(|index| {
                        let replaced = drops.iter().position(|d| d.name == index.name);
                        (replaced.map(|i| drops.swap_remove(i)), index)
                    })
                    .collect();
            }
            if let Some(source_view) = source_views.get(view.view_name.as_str()) {
                view.lost_indexes = view_indexes(source_view, self.source_schema(), &renamed)?
                    .into_iter()
                    .filter(|i| i.unmanaged || !view.indexes.iter().any(|d| d.name == i.name))
                    .map(|i| i.name)
                    .collect();
            }
        }
        let recreated: HashSet<&str> = result
            .create_views
            .iter()
            .chain(&result.alter_views)
            .map(|v| v.view_name.as_str())
            .collect();
        let mut kept: Vec<&&str> = target_views
            .keys()
            .filter(|name| !recreated.contains(**name))
            .collect();
        kept.sort_unstable();
        for name in kept {
            let (Some(target_view), Some(source_view)) =
                (target_views.get(*name), source_views.get(*name))
            else {
                continue;
            };
            if !source_view.is_materialized() || !target_view.is_materialized() {
                continue;
            }
            let (drops, creates) = self.view_index_changes(source_view, target_view)?;
            let existing = view_indexes(source_view, self.source_schema(), &renamed)?;
            let declared = view_indexes(target_view, &self.target, &RenamedValues::new())?;
            for index in existing.iter().filter(|e| e.unmanaged) {
                if declared.iter().any(|d| d.name == index.name) {
                    result
                        .warnings
                        .push(declared_unmanaged_warning(&index.name, name));
                }
            }
            result.drop_view_indexes.extend(drops);
            result.create_indexes.extend(creates);
        }
        Ok(())
    }

    /// The schema the source's views are in (only asked for one of them).
    fn source_schema(&self) -> &Schema {
        self.source.as_ref().unwrap_or(&self.target)
    }

    /// The indexes to drop from and create on existing materialized view
    /// `source`, kept as it is, to have `target`'s (one whose definition
    /// changes is both).
    fn view_index_changes(
        &self,
        source: &View,
        target: &View,
    ) -> MigrateResult<(Vec<IndexDiff>, Vec<IndexDiff>)> {
        let renamed = renamed_enum_values(self.source_schema(), &self.target);
        let mut creates = view_indexes(target, &self.target, &RenamedValues::new())?;
        let mut drops = view_indexes(source, self.source_schema(), &renamed)?;
        let existing = drops.clone();
        drops.retain(|index| {
            !index.unmanaged
                && !creates
                    .iter()
                    .any(|d| d.name == index.name && index_matches(index, d, &self.canonical))
        });
        // One the schema cannot declare keeps its name.
        creates.retain(|index| {
            !index.unmanaged
                && !existing.iter().any(|e| {
                    e.name == index.name
                        && (e.unmanaged || index_matches(e, index, &self.canonical))
                })
        });
        Ok((drops, creates))
    }

    /// Whether `dep` is a view reading a column of enum type `name` (or an
    /// array of it) of a table: that column, or the table's whole row.
    fn reads_enum_column(&self, dep: &ViewDependency, name: &str) -> bool {
        let Some(source) = &self.source else {
            return false;
        };
        let Some(model) = source
            .models
            .values()
            .find(|m| m.table_name() == dep.relation)
        else {
            return false;
        };
        model.fields.values().any(|field| {
            let (FieldType::Enum(type_name) | FieldType::Model(type_name)) = &field.field_type
            else {
                return false;
            };
            source
                .enums
                .get(type_name.as_str())
                .is_some_and(|e| e.database_name() == name)
                && dep
                    .column
                    .as_deref()
                    .is_none_or(|column| column == field_column_name(field))
        })
    }

    /// Recreate (into `result.alter_views`) every existing view a change
    /// in `result` reaches, by the database's `dependencies`: a view
    /// reading a column retyped or dropped or a table dropped, and every
    /// view reading one of those or a view altered or dropped, directly or
    /// not. A view the target does not declare is already dropped. One it
    /// declares with the SQL the database has, reading a column or table
    /// the target drops, cannot be recreated: an error naming both. But a
    /// `SELECT *` view reading columns the target drops, its SQL not
    /// naming them nor its fields declaring them (the `*` expanded to
    /// them), is recreated without them: dropped before the columns and
    /// created again after (`migrate dev` holds it back with the drop,
    /// without `--allow-destructive`).
    fn recreate_reached_views(
        &self,
        result: &mut SchemaDiff,
        dependencies: &[ViewDependency],
        source_views: &HashMap<&str, &View>,
        target_views: &HashMap<&str, &View>,
        target: &Schema,
    ) -> MigrateResult<()> {
        // The view a change reaches directly -> what it reads that the
        // target drops, if anything (else a column retyped), and the
        // changes reaching it.
        let mut reached: BTreeMap<&str, Option<String>> = BTreeMap::new();
        let mut reaches: BTreeMap<&str, Vec<ViewReach>> = BTreeMap::new();
        // The columns each view reads that the target drops, and the views
        // reading a table it drops.
        let mut dropped_columns: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        let mut reads_dropped_table: HashSet<&str> = HashSet::new();
        for dep in dependencies {
            // What it reads that the target drops, and the columns it
            // reads that change: the one it reads (`column`), or, reading
            // the table's whole row (no column recorded: `row_to_json(p)`,
            // `SELECT p FROM people p`), every one retyped or dropped,
            // none of which it reads by name.
            let mut dropped: Option<String> = None;
            let mut columns: Vec<&str> = Vec::new();
            // The enums recreated without the values removed it uses, or
            // whose columns it reads: recreating the type changes the type
            // of every column of it, and PostgreSQL records a view reading
            // one (`role IS NOT NULL`) as using the column alone.
            let enums: Vec<&str> = result
                .alter_enums
                .iter()
                .filter(|a| !a.remove_values.is_empty())
                .map(|a| a.name.as_str())
                .filter(|name| {
                    (dep.column.is_none() && *name == dep.relation)
                        || self.reads_enum_column(dep, name)
                })
                .collect();
            if result.drop_models.contains(&dep.relation) {
                dropped = Some(format!("table \"{}\"", dep.relation));
                reads_dropped_table.insert(dep.view.as_str());
            } else if let Some(alter) = result
                .alter_models
                .iter()
                .find(|a| a.table_name == dep.relation)
            {
                let mut retyped = alter.replaced_columns();
                match dep.column.as_deref() {
                    Some(column) if alter.drop_fields.iter().any(|c| c == column) => {
                        dropped =
                            Some(format!("column \"{column}\" of table \"{}\"", dep.relation));
                        dropped_columns
                            .entry(dep.view.as_str())
                            .or_default()
                            .push(column);
                        columns.push(column);
                    }
                    Some(column) => columns.extend(retyped.find(|c| *c == column)),
                    None => {
                        columns.extend(retyped);
                        columns.extend(alter.drop_fields.iter().map(String::as_str));
                    }
                }
            }
            if dropped.is_none() && columns.is_empty() && enums.is_empty() {
                continue;
            }
            let entry = reached.entry(dep.view.as_str()).or_default();
            if entry.is_none() {
                *entry = dropped;
            }
            let list = reaches.entry(dep.view.as_str()).or_default();
            for name in enums {
                let reach = ViewReach::Enum(name.to_string());
                if !list.contains(&reach) {
                    list.push(reach);
                }
            }
            for column in columns {
                let reach = ViewReach::Column {
                    table: dep.relation.clone(),
                    column: column.to_string(),
                };
                if !list.contains(&reach) {
                    list.push(reach);
                }
            }
        }
        // Then every view reading a view reached, altered or dropped.
        let mut changed: HashSet<&str> = reached.keys().copied().collect();
        changed.extend(result.alter_views.iter().map(|v| v.view_name.as_str()));
        changed.extend(result.drop_views.iter().map(String::as_str));
        loop {
            let next = dependencies.iter().find(|d| {
                changed.contains(d.relation.as_str()) && !changed.contains(d.view.as_str())
            });
            let Some(dep) = next else {
                break;
            };
            changed.insert(dep.view.as_str());
            reached.entry(dep.view.as_str()).or_default();
        }
        // A view reached also through the views it reads that change.
        for name in reached.keys() {
            for dep in dependencies.iter().filter(|d| d.view == *name) {
                let reach = ViewReach::View(dep.relation.clone());
                let list = reaches.entry(name).or_default();
                if changed.contains(dep.relation.as_str()) && !list.contains(&reach) {
                    list.push(reach);
                }
            }
        }
        for (name, dropped) in reached {
            if !source_views.contains_key(name)
                || result.alter_views.iter().any(|a| a.view_name == name)
            {
                continue;
            }
            let Some(view) = target_views.get(name) else {
                continue;
            };
            // Only a `*` reads the columns dropped: recreated without them.
            let star_only = !reads_dropped_table.contains(name)
                && view.resolved_sql(target).is_some_and(|sql| {
                    crate::sql::sql_has_star(sql)
                        && dropped_columns.get(name).is_some_and(|columns| {
                            columns.iter().all(|column| {
                                !crate::sql::sql_names(sql, column)
                                    && !view
                                        .fields
                                        .values()
                                        .any(|f| field_column_name(f) == *column)
                            })
                        })
                });
            if let Some(dropped) = dropped.filter(|_| !star_only) {
                return Err(MigrationError::InvalidMigration(format!(
                    "view \"{name}\" reads {dropped}, which the schema drops; change the \
                     view's SQL (`@@sql`) so it no longer reads it, or remove the view"
                )));
            }
            if let Some(mut view_diff) = view_to_diff(view, target) {
                view_diff.reached_by = reaches.remove(name).unwrap_or_default();
                // Its definition is the database's: the down recreates it,
                // from the schema's SQL (the database's may be PostgreSQL's
                // definition, which names the schema of this database).
                view_diff.previous = self
                    .source
                    .as_ref()
                    .zip(source_views.get(name))
                    .and_then(|(source, existing)| view_to_diff(existing, source))
                    .map(|mut previous| {
                        previous.sql_query.clone_from(&view_diff.sql_query);
                        Box::new(previous)
                    });
                result.alter_views.push(view_diff);
            }
        }
        Ok(())
    }

    /// The sequences to create, alter and drop.
    fn diff_sequences(&self, result: &mut SchemaDiff, target: &Schema) -> MigrateResult<()> {
        let is_postgres = matches!(self.backend, None | Some(SqlBackend::Postgres));
        if !is_postgres && let Some(sequence) = target.sequences.values().next() {
            return Err(MigrationError::InvalidMigration(format!(
                "sequence {} is declared, but sequences are supported only on PostgreSQL",
                sequence.name()
            )));
        }
        let read = |sequence: &prax_schema::ast::Sequence| {
            let options = sequence.options().map_err(|reason| {
                MigrationError::InvalidMigration(format!("sequence {}: {reason}", sequence.name()))
            })?;
            Ok::<_, MigrationError>(SequenceDiff {
                name: sequence.database_name().to_string(),
                options,
            })
        };
        let existing: Vec<_> = match &self.source {
            Some(source) => source.sequences.values().collect(),
            None => Vec::new(),
        };
        for sequence in target.sequences.values() {
            let wanted = read(sequence)?;
            match existing.iter().find(|s| s.database_name() == wanted.name) {
                None => result.create_sequences.push(wanted),
                Some(have) => {
                    let have = read(have)?;
                    if have != wanted {
                        result
                            .warnings
                            .extend(sequence_change_warning(&have, &wanted));
                        result.alter_sequences.push((have, wanted));
                    }
                }
            }
        }
        for sequence in existing {
            let name = sequence.database_name();
            let is_declared = target.sequences.values().any(|s| s.database_name() == name);
            if is_declared || sequence.attributes.iter().any(|a| a.is("unmanaged")) {
                continue;
            }
            // A default that takes its values needs it.
            let user = target.models.values().find_map(|model| {
                let field = model.fields.values().find(|field| {
                    field_default_sql(field).is_some_and(|sql| takes_values_of(&sql, name))
                })?;
                Some(format!("{}.{}", model.name(), field.name()))
            });
            // An `@auto` column is what it was, whatever fills it.
            let fills_auto = || {
                let models = self.source.iter().flat_map(|s| s.models.values());
                models.into_iter().any(|model| {
                    let of_table = |m: &&Model| m.table_name() == model.table_name();
                    let Some(wanted) = target.models.values().find(of_table) else {
                        return false;
                    };
                    let is_auto = |column: &str| {
                        let mut fields = wanted.fields.values();
                        fields.any(|f| field_column_name(f) == column && is_auto_increment(f))
                    };
                    model.fields.values().any(|f| {
                        field_default_sql(f).is_some_and(|sql| takes_values_of(&sql, name))
                            && is_auto(field_column_name(f))
                    })
                })
            };
            let is_kept = sequence.attributes.iter().any(|a| a.is("kept"));
            match user {
                None if is_kept || fills_auto() => {}
                Some(user) => result.warnings.push(format!(
                    "sequence \"{name}\" is not declared, but the default of {user} uses it: it is \
                     left as it is. Declare it (`sequence`), or a new database has none"
                )),
                None => result.drop_sequences.push(name.to_string()),
            }
        }
        result.drop_sequences.sort();
        Ok(())
    }

    /// [`Self::diff`] against `target` (the target schema, its derived
    /// names as the database keeps them).
    fn diff_against(&self, target: &Schema) -> MigrateResult<SchemaDiff> {
        // The Timescale catalog only applies to a target that opts in.
        let timescale_catalog = match &self.timescale_catalog {
            Some(catalog) if opts_into_timescale(target) => {
                if let Some(message) = catalog.version_error() {
                    return Err(MigrationError::InvalidMigration(message));
                }
                Some(catalog)
            }
            _ => None,
        };
        let mut result = SchemaDiff::default();

        // Extensions are create-only: databases carry undeclared extensions,
        // so `drop_extensions` is never populated. Names are normalized so
        // aliases (`pgvector`) match installed names (`vector`); versions are
        // ignored to avoid churn.
        let installed: HashSet<String> = match (&self.installed_extensions, &self.source) {
            (Some(names), _) => names
                .iter()
                .map(|n| prax_schema::ast::canonical_extension_name(n))
                .collect(),
            (None, Some(source)) => source
                .datasource
                .iter()
                .flat_map(|d| d.extensions.iter())
                .map(|e| prax_schema::ast::canonical_extension_name(&e.name))
                .collect(),
            (None, None) => HashSet::new(),
        };
        // With the migration files read, they decide: an extension no file
        // creates is created, installed or not.
        let created_by_files: Option<HashSet<String>> =
            self.migrated_extensions.as_ref().map(|names| {
                names
                    .iter()
                    .map(|n| prax_schema::ast::canonical_extension_name(n).to_ascii_lowercase())
                    .collect()
            });
        if let Some(ds) = &target.datasource {
            for ext in &ds.extensions {
                let name = prax_schema::ast::canonical_extension_name(&ext.name);
                let present = match &created_by_files {
                    Some(files) => files.contains(&name.to_ascii_lowercase()),
                    None => installed.contains(&name),
                };
                if !present {
                    result.create_extensions.push(ExtensionDiff {
                        name,
                        schema: ext.schema.as_ref().map(|s| s.to_string()),
                        version: ext.version.as_ref().map(|v| v.to_string()),
                    });
                }
            }
        }

        // Models are keyed by their database table name (`@@map` or model
        // name), not the Prax model name: the table is the stable database
        // identity. This lets a `.prax` model `User @@map("users")` diff
        // cleanly against an introspected schema whose model is named `Users`
        // (PascalCase of the table) — same table, no spurious create/drop.
        let source_models: HashMap<&str, &Model> = self
            .source
            .as_ref()
            .map(|s| s.models.values().map(|m| (m.table_name(), m)).collect())
            .unwrap_or_default();

        let target_models: HashMap<&str, &Model> = target
            .models
            .values()
            .map(|m| (m.table_name(), m))
            .collect();

        let mut available_extensions = installed.clone();
        available_extensions.extend(
            result
                .create_extensions
                .iter()
                .map(|e| prax_schema::ast::canonical_extension_name(&e.name)),
        );
        let checks = CreateChecks {
            backend: self.backend,
            extensions: &available_extensions,
        };

        // Two objects (tables, views, types, indexes, columns of a table)
        // cannot share a name, and a relation must reference a unique key.
        let mut problems = name_conflicts(target, self.backend);
        problems.extend(relation_reference_problems(target));
        if !problems.is_empty() {
            return Err(MigrationError::InvalidMigration(problems.join("; ")));
        }

        // Every index option must be one the backend can honour.
        if let Some(backend) = self.backend {
            let mut models: Vec<&Model> = target.models.values().collect();
            models.sort_by_key(|m| m.name());
            for model in models {
                for index in extract_index_diffs(model, target)? {
                    check_index_support(backend, model.name(), &index)?;
                }
                if backend != SqlBackend::Postgres && model.has_attribute("check") {
                    return Err(MigrationError::InvalidMigration(format!(
                        "model {}: @@check is not supported on {backend:?}",
                        model.name()
                    )));
                }
                if backend != SqlBackend::Postgres {
                    problems.extend(crate::comments::unsupported(model, backend));
                }
                if backend == SqlBackend::MySql {
                    problems.extend(mysql_text_key_problems(model, target)?);
                }
            }
        }
        if !problems.is_empty() {
            return Err(MigrationError::InvalidMigration(problems.join("; ")));
        }

        // Find models to create, in the schema's order (never a map's: the
        // migration must come out the same every run).
        for model in target.models.values() {
            if !source_models.contains_key(model.table_name()) {
                for field in model.fields.values().filter(|f| !f.is_relation()) {
                    checks.check(model.name(), field)?;
                }
                let model_diff = model_to_diff(model, target, NameRules::of(target, self.backend))?;
                // Populate create_indexes from the model's indexes
                result.create_indexes.extend(model_diff.indexes.clone());
                result.create_models.push(model_diff);
            }
        }

        // Find models to drop, by table name.
        let mut dropped: Vec<&str> = source_models
            .keys()
            .filter(|name| !target_models.contains_key(*name))
            .copied()
            .collect();
        dropped.sort_unstable();
        result
            .drop_models
            .extend(dropped.into_iter().map(str::to_string));

        // Find models to alter
        //
        // The source model's foreign keys must resolve against the source
        // schema (its relation targets are named after PascalCased table
        // names), so pass it explicitly. `source_models` is only non-empty
        // when `self.source` is `Some`, so the fallback to target is never
        // taken in the alter path — it only keeps the call total.
        let source_schema = self.source.as_ref().unwrap_or(target);
        // By table name, so the alters (and the warnings they raise) come
        // out in the same order every run.
        let mut sorted_targets: Vec<(&&str, &&Model)> = target_models.iter().collect();
        sorted_targets.sort_by_key(|(name, _)| **name);
        let mut undeclared = Vec::new();
        for (name, target_model) in sorted_targets {
            if let Some(source_model) = source_models.get(name) {
                undeclared.extend(crate::comments::undeclared(source_model, target_model));
            }
            if let Some(source_model) = source_models.get(name)
                && let Some(alter) = diff_models(
                    source_model,
                    target_model,
                    source_schema,
                    target,
                    &checks,
                    &self.canonical,
                    &mut result.warnings,
                )?
            {
                result.alter_models.push(alter);
            }
        }
        if !undeclared.is_empty() {
            result.warnings.push(format!(
                "the database has comments the schema does not declare, which are left as they \
                 are: {}. `prax db pull --comments` writes them; `@comment(\"\")` removes one",
                undeclared.join(", ")
            ));
        }

        // A primary key that changes (not only its name) cannot be dropped
        // while a foreign key references it: each foreign key of the
        // database referencing the old key's columns, which the migration
        // keeps, is dropped first and added again after (its definition
        // unchanged; the schema must still give those columns a unique
        // key, see `relation_reference_problems`). One renamed is dropped
        // and added under its new name instead. A table dropped takes its
        // foreign keys with it.
        if let Some(source) = &self.source {
            let sorted = |columns: &[String]| {
                let mut columns = columns.to_vec();
                columns.sort();
                columns
            };
            let changed_keys: Vec<(String, Vec<String>)> = result
                .alter_models
                .iter()
                .filter_map(|a| {
                    let change = a.primary_key.as_ref().filter(|c| !c.is_rename())?;
                    let old = change.old.as_ref()?;
                    Some((a.table_name.clone(), sorted(&old.columns)))
                })
                .collect();
            let mut referencing: Vec<&Model> = source.models.values().collect();
            referencing.sort_by_key(|m| m.table_name());
            for (table, columns) in &changed_keys {
                for model in &referencing {
                    let model_table = model.table_name();
                    if result.drop_models.iter().any(|t| t == model_table) {
                        continue;
                    }
                    for fk in extract_foreign_keys(model, source) {
                        if fk.referenced_table != *table
                            || sorted(&fk.referenced_columns) != *columns
                        {
                            continue;
                        }
                        let position = match result
                            .alter_models
                            .iter()
                            .position(|a| a.table_name == model_table)
                        {
                            Some(i) => i,
                            None => {
                                let name = target_models
                                    .get(model_table)
                                    .map_or_else(|| model.name(), |m| m.name());
                                let at = result
                                    .alter_models
                                    .partition_point(|a| a.table_name.as_str() < model_table);
                                result.alter_models.insert(
                                    at,
                                    ModelAlterDiff {
                                        name: name.to_string(),
                                        table_name: model_table.to_string(),
                                        ..Default::default()
                                    },
                                );
                                at
                            }
                        };
                        let alter = &mut result.alter_models[position];
                        if alter
                            .drop_foreign_keys
                            .iter()
                            .any(|d| d.constraint_name == fk.constraint_name)
                        {
                            continue;
                        }
                        if let Some(i) = alter
                            .rename_foreign_keys
                            .iter()
                            .position(|r| r.old.constraint_name == fk.constraint_name)
                        {
                            let rename = alter.rename_foreign_keys.remove(i);
                            alter.drop_foreign_keys.push(rename.old);
                            alter.add_foreign_keys.push(rename.new);
                            continue;
                        }
                        if let Some(i) = alter
                            .alter_foreign_keys
                            .iter()
                            .position(|r| r.old.constraint_name == fk.constraint_name)
                        {
                            let altered = alter.alter_foreign_keys.remove(i);
                            alter.drop_foreign_keys.push(altered.old);
                            alter.add_foreign_keys.push(altered.new);
                            continue;
                        }
                        alter.drop_foreign_keys.push(fk.clone());
                        alter.add_foreign_keys.push(fk);
                    }
                }
            }
        }

        let rules = NameRules::of(target, self.backend);
        if rules == NameRules::Mssql
            && let Some(source) = &self.source
        {
            make_way_for_alters(&mut result, source);
        }
        let server = self
            .source
            .as_ref()
            .filter(|_| rules == NameRules::MySql)
            .and_then(crate::column_types::MySqlServer::of);
        if let Some(server) = server {
            if server.sets_explicit_timestamps()
                && let Some(source) = &self.source
            {
                result.explicit_timestamps = tables_with_bare_timestamps(&result, source, target);
            }
            let mut problems = refused_default_problems(&result, &server);
            if let Some(source) = &self.source {
                problems.extend(settle_foreign_key_indexes(&mut result, source, target)?);
            }
            if !problems.is_empty() {
                return Err(MigrationError::InvalidMigration(problems.join("; ")));
            }
        }

        // Diff enums by the database type they map to (`@@map`, else the
        // name): introspection names a type `user_role` `UserRole`, while
        // the schema may call it `Role @@map("user_role")`; both are the
        // `user_role` type. Every name below is the database name.
        let source_enums: HashMap<&str, _> = self
            .source
            .as_ref()
            .map(|s| s.enums.values().map(|e| (e.database_name(), e)).collect())
            .unwrap_or_default();

        let target_enums: HashMap<&str, _> = target
            .enums
            .values()
            .map(|e| (e.database_name(), e))
            .collect();

        // In the schema's order.
        for enum_def in target.enums.values() {
            if !source_enums.contains_key(enum_def.database_name()) {
                result.create_enums.push(EnumDiff {
                    // Emit the enum's database name (`@@map`), so a schema enum
                    // `TeamRole @@map("team_role")` creates the `team_role`
                    // Postgres type — matching how columns reference it and how
                    // introspection reads it back.
                    name: enum_def.database_name().to_string(),
                    // The values the database stores (a variant's `@map`),
                    // as defaults and the generated client write them.
                    values: enum_def
                        .variants
                        .iter()
                        .map(|v| v.db_value().to_string())
                        .collect(),
                });
            }
        }

        // Find enums to alter: the stored values of enums present in both
        // (introspection reads the database's labels as the source's
        // stored values).
        for (name, target_enum) in &target_enums {
            if let Some(source_enum) = source_enums.get(name)
                && let Some(alter) = enum_alter(name, source_enum, target_enum)
            {
                result.alter_enums.push(alter);
            }
        }

        // HashMap iteration order is nondeterministic; sort by enum name so
        // generated migration SQL (and its checksum) is stable run-to-run.
        result.alter_enums.sort_by(|a, b| a.name.cmp(&b.name));

        let mut dropped: Vec<&str> = source_enums
            .keys()
            .filter(|name| !target_enums.contains_key(*name))
            .copied()
            .collect();
        dropped.sort_unstable();
        result
            .drop_enums
            .extend(dropped.into_iter().map(str::to_string));

        self.diff_sequences(&mut result, target)?;

        // Diff views. Continuous aggregates are left to `diff_timescale`: the
        // target's (views declaring `@@timescale.*`) on both sides, and the
        // catalog's on the source side. An aggregate the target turns into a
        // plain or materialized view (a hand-off, dropped by the Timescale
        // pre-phase) is then a target view missing from the source, so it is
        // created below.
        let target_aggregates: HashSet<&str> = target
            .views
            .values()
            .filter(|v| v.declares_timescale())
            .map(View::view_name)
            .collect();
        let source_views: HashMap<&str, &View> = self
            .source
            .as_ref()
            .map(|s| {
                s.views
                    .values()
                    .filter(|v| {
                        let name = v.view_name();
                        !target_aggregates.contains(name)
                            && !timescale_catalog.is_some_and(|c| c.aggregates.contains_key(name))
                    })
                    .map(|v| (v.view_name(), v))
                    .collect()
            })
            .unwrap_or_default();

        // Views are matched by their database name.
        let target_views: HashMap<&str, &View> = target
            .views
            .values()
            .filter(|v| !v.declares_timescale())
            .map(|v| (v.view_name(), v))
            .collect();

        // The target's views in the schema's order.
        let ordered_target_views: Vec<&View> = target
            .views
            .values()
            .filter(|v| target_views.contains_key(v.view_name()))
            .collect();

        // Find views to create
        for view in &ordered_target_views {
            if !source_views.contains_key(view.view_name())
                && let Some(view_diff) = view_to_diff(view, target)
            {
                result.create_views.push(view_diff);
            }
        }

        // Find views to drop, by their database name: a view before the
        // ones it reads (reverse dependency order), ties by name.
        let mut dropped: Vec<&View> = source_views
            .iter()
            .filter(|(name, _)| !target_views.contains_key(*name))
            .map(|(_, v)| *v)
            .collect();
        dropped.sort_unstable_by(|a, b| a.view_name().cmp(b.view_name()));
        let named: Vec<(&str, &str)> = dropped
            .iter()
            .map(|v| {
                let sql = self
                    .source
                    .as_ref()
                    .and_then(|s| v.resolved_sql(s))
                    .unwrap_or_default();
                (v.view_name(), sql)
            })
            .collect();
        let mut order = crate::sql::view_dependency_order(&named);
        order.reverse();
        result
            .drop_views
            .extend(order.into_iter().map(|i| named[i].0.to_string()));

        // Find views to alter (if SQL changed)
        for target_view in &ordered_target_views {
            if let Some(source_view) = source_views.get(target_view.view_name()) {
                // Views are altered by dropping and recreating
                let source_sql = self
                    .source
                    .as_ref()
                    .and_then(|s| source_view.resolved_sql(s));
                let target_sql = target_view.resolved_sql(target);

                // Check if SQL (whitespace aside) or materialized status
                // changed
                let sql_changed = source_sql.map(crate::timescale::normalize_sql)
                    != target_sql.map(crate::timescale::normalize_sql);
                let materialized_changed =
                    source_view.is_materialized() != target_view.is_materialized();

                // With PostgreSQL's form of the schema's SQL (over the
                // tables as they are) and the database's definition, the
                // view changed when they differ, whatever the SQL as
                // written. When they are the same but the SQL differs as
                // written, only its record (a cache of that SQL) is
                // written again. Without them, the SQL is compared as
                // written.
                let definitions = self.view_definitions.get(target_view.view_name()).zip(
                    target_sql.and_then(|sql| self.canonical.view_of(target_view.view_name(), sql)),
                );
                let (definition_changed, same_definition) = match definitions {
                    Some((viewdef, canonical)) => {
                        let same = viewdef == canonical;
                        (!same, same && sql_changed)
                    }
                    None => (sql_changed, false),
                };
                // Its columns change too (a `SELECT *` the database
                // expanded when it created the view reads the columns its
                // table has now, and the ones this migration adds).
                let columns_changed = target_sql
                    .is_some_and(|sql| self.view_columns_change(target_view.view_name(), sql));
                let Some(mut view_diff) = view_to_diff(target_view, target) else {
                    continue;
                };
                if materialized_changed || definition_changed || columns_changed {
                    // Its previous SQL known (prax's record, or a source
                    // schema read without PostgreSQL's definitions; not
                    // PostgreSQL's definition, which names the schema of
                    // this one database), the down recreates its previous
                    // form. Not across a change of kind.
                    let known = source_sql.is_some_and(|sql| {
                        self.view_definitions
                            .get(target_view.view_name())
                            .is_none_or(|viewdef| viewdef != sql)
                    });
                    if known && !materialized_changed {
                        view_diff.previous = self
                            .source
                            .as_ref()
                            .and_then(|source| view_to_diff(source_view, source))
                            .map(Box::new);
                    }
                    result.alter_views.push(view_diff);
                } else if same_definition {
                    result.record_views.push(view_diff);
                }
            }
        }
        match &self.view_dependencies {
            Some(dependencies) => {
                // Dropped as the database records them reading, a reader
                // first (their SQL is only what was recorded, if that).
                let names: Vec<&str> = result.drop_views.iter().map(String::as_str).collect();
                result.drop_views = crate::sql::view_drop_order(&names, dependencies)
                    .into_iter()
                    .map(str::to_string)
                    .collect();
                self.recreate_reached_views(
                    &mut result,
                    dependencies,
                    &source_views,
                    &target_views,
                    target,
                )?;
                result.view_dependencies = dependencies.clone();
            }
            // Not known: a kept view whose SQL names an altered one,
            // directly or not, is recreated too.
            None => loop {
                let dependant = ordered_target_views.iter().find(|v| {
                    source_views.contains_key(v.view_name())
                        && !result
                            .alter_views
                            .iter()
                            .any(|a| a.view_name == v.view_name())
                        && v.resolved_sql(target).is_some_and(|sql| {
                            result
                                .alter_views
                                .iter()
                                .any(|a| crate::sql::sql_references(sql, &a.view_name))
                        })
                });
                let Some(view_diff) = dependant.and_then(|v| view_to_diff(v, target)) else {
                    break;
                };
                result.alter_views.push(view_diff);
            },
        }
        // A view recreated is recorded with it.
        let recreated: HashSet<String> = result
            .alter_views
            .iter()
            .map(|v| v.view_name.clone())
            .collect();
        result
            .record_views
            .retain(|v| !recreated.contains(&v.view_name));
        self.check_view_columns(&mut result, &ordered_target_views, &source_views, target)?;
        self.diff_view_indexes(&mut result, &source_views, &target_views)?;

        // Diff procedures
        let source_procedures: Vec<ProcedureDefinition> = self
            .source
            .as_ref()
            .map(|s| {
                s.procedures
                    .values()
                    .map(ast_procedure_to_definition)
                    .collect()
            })
            .unwrap_or_default();

        let target_procedures: Vec<ProcedureDefinition> = target
            .procedures
            .values()
            .map(ast_procedure_to_definition)
            .collect();

        let proc_diff = ProcedureDiffer::diff(&source_procedures, &target_procedures);
        if !proc_diff.is_empty() {
            result.procedures = Some(proc_diff);
        }

        // Normalize enum type names to their database names (`@@map`).
        //
        // Field diffs are built with the enum's *schema* name (e.g.
        // `RepoRole`), but the emitted SQL must reference the real Postgres
        // type — `repo_role` when the enum carries `@@map("repo_role")`.
        // Resolve once here so every column's `enum_name` uses the database
        // name.
        {
            use std::collections::HashMap as Map;
            let enum_db: Map<String, String> = target
                .enums
                .values()
                .map(|e| (e.name().to_string(), e.database_name().to_string()))
                .collect();
            let resolve =
                |n: &str| -> String { enum_db.get(n).cloned().unwrap_or_else(|| n.to_string()) };
            // Created, altered and dropped enums already carry their
            // database names (the enums are diffed by them); leave them.
            let fix_field = |f: &mut FieldDiff| {
                if let Some(en) = &f.enum_name {
                    f.enum_name = Some(resolve(en));
                }
            };
            for m in &mut result.create_models {
                for f in &mut m.fields {
                    fix_field(f);
                }
            }
            for m in &mut result.alter_models {
                for f in &mut m.add_fields {
                    fix_field(f);
                }
            }
        }

        result.timescale =
            diff_timescale(target, self.source.as_ref(), timescale_catalog, &result)?;

        Ok(result)
    }
}

/// How enum `name` changes from the database's (`source`) to the schema's
/// (`target`), compared by stored value ([`EnumVariant::db_value`]):
/// `None` when the values are the same (in any order: a reorder needs no
/// DDL).
///
/// A value the schema drops and one it adds are a rename only when they
/// stand for one variant whose stored value (its `@map`) changed: the
/// variant's name identifies the database's variant, compared by
/// [`variant_identity`] (introspection names a label after the label, so
/// `ACTIVE` read back from the database is the schema's `ACTIVE
/// @map("active")`, and `active` is `Active @map("act")`), and no other
/// removed or added value shares it. Never by place: a variant replaced by
/// a different one (`ADMIN` by `OWNER`) is a value removed (destructive)
/// and one added, as a rename would relabel the old value's rows.
///
/// [`EnumVariant::db_value`]: prax_schema::ast::EnumVariant::db_value
fn enum_alter(
    name: &str,
    source: &prax_schema::ast::Enum,
    target: &prax_schema::ast::Enum,
) -> Option<EnumAlterDiff> {
    let source_values: Vec<&str> = source.variants.iter().map(|v| v.db_value()).collect();
    let target_values: Vec<&str> = target.variants.iter().map(|v| v.db_value()).collect();
    if source_values == target_values {
        return None;
    }
    let source_set: HashSet<&str> = source_values.iter().copied().collect();
    let target_set: HashSet<&str> = target_values.iter().copied().collect();
    // Positions (in their own enum) of the values only one side has.
    let mut removed: Vec<usize> = (0..source_values.len())
        .filter(|&i| !target_set.contains(source_values[i]))
        .collect();
    let mut added: Vec<usize> = (0..target_values.len())
        .filter(|&i| !source_set.contains(target_values[i]))
        .collect();

    let mut renames: Vec<(usize, usize)> = Vec::new();
    // Paired by the variant's identity, and only when exactly one removed
    // and one added value carry it.
    let mut a = 0;
    while a < added.len() {
        let t = added[a];
        let identity = variant_identity(target.variants[t].name());
        let sources: Vec<usize> = removed
            .iter()
            .enumerate()
            .filter(|&(_, &s)| variant_identity(source.variants[s].name()) == identity)
            .map(|(r, _)| r)
            .collect();
        let targets = added
            .iter()
            .filter(|&&o| variant_identity(target.variants[o].name()) == identity)
            .count();
        if sources.len() == 1 && targets == 1 {
            renames.push((removed.remove(sources[0]), added.remove(a)));
        } else {
            a += 1;
        }
    }
    renames.sort_by_key(|&(_, t)| t);
    // A pure reorder produces empty add/remove lists and needs no DDL.
    if renames.is_empty() && added.is_empty() && removed.is_empty() {
        return None;
    }
    Some(EnumAlterDiff {
        name: name.to_string(),
        add_values: added
            .iter()
            .map(|&t| target_values[t].to_string())
            .collect(),
        rename_values: renames
            .iter()
            .map(|&(s, t)| (source_values[s].to_string(), target_values[t].to_string()))
            .collect(),
        remove_values: removed
            .iter()
            .map(|&s| source_values[s].to_string())
            .collect(),
    })
}

/// The identity of an enum variant's name for pairing a changed stored
/// value: its ASCII letters and digits, lowercased. Introspection names a
/// label after the label (non-identifier characters become `_`), so the
/// name it gives a variant whose `@map` was `active` matches the schema's
/// `Active`, while a different variant (`ADMIN`, `OWNER`) never matches.
fn variant_identity(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Convert a model to a diff for creation.
fn model_to_diff(model: &Model, schema: &Schema, rules: NameRules) -> MigrateResult<ModelDiff> {
    let fields: Vec<FieldDiff> = model
        .fields
        .values()
        .filter(|f| !f.is_relation())
        .map(|f| field_to_diff(f, model, rules))
        .collect();

    let primary_key = primary_key_columns(model);

    let foreign_keys = extract_foreign_keys(model, schema);

    // Extract indexes from @@index/@@unique attributes; a @@unique that
    // fits a constraint ([`IndexDiff::fits_a_constraint`]) becomes a unique
    // constraint in CREATE TABLE rather than a separate index, as it is
    // added to an existing table (one with options, e.g. a predicate,
    // stays an index).
    let mut indexes = Vec::new();
    let mut unique_constraints = Vec::new();

    // A field's `@unique` that its column does not carry inline (one named
    // with `map:`, or on an `@id` field) is a named table constraint.
    let inline: Vec<String> = fields
        .iter()
        .filter(|f| f.is_unique)
        .map(|f| f.column_name.clone())
        .collect();
    let mut model_indexes = field_unique_indexes(model, &inline);
    let mut declared = extract_index_diffs(model, schema)?;
    names_as_kept(&mut declared, schema);
    model_indexes.extend(declared);
    for index in model_indexes {
        if index.fits_a_constraint() {
            unique_constraints.push(UniqueConstraint {
                name: Some(index.name),
                columns: index.columns,
                nulls_not_distinct: index.nulls_not_distinct,
            });
        } else {
            indexes.push(index);
        }
    }

    Ok(ModelDiff {
        name: model.name().to_string(),
        table_name: model.table_name().to_string(),
        fields,
        primary_key,
        primary_key_name: explicit_primary_key_name(model),
        indexes,
        unique_constraints,
        foreign_keys,
        checks: declared_checks(model, schema, &Unread::default())?.checks,
        comments: crate::comments::of_new_table(model),
    })
}

/// Resolve a model's primary-key **column** names.
///
/// Prefers a model-level `@@id([a, b, …])` (composite key), falling back to
/// the field(s) carrying a field-level `@id`. Each referenced field is mapped
/// to its database column name via `@map` (so a PK on a mapped field emits the
/// real column). `@@id` argument order is preserved; field-level `@id` uses
/// the model's field declaration order.
pub(crate) fn primary_key_columns(model: &Model) -> Vec<String> {
    // Model-level @@id wins when present.
    if let Some(attr) = model.get_attribute("id")
        && let Some(first) = attr.first_arg()
    {
        let field_names: Vec<String> = match first {
            prax_schema::ast::AttributeValue::FieldRef(col) => vec![col.to_string()],
            prax_schema::ast::AttributeValue::FieldRefList(cols) => {
                cols.iter().map(|c| c.to_string()).collect()
            }
            _ => Vec::new(),
        };
        if !field_names.is_empty() {
            return field_names
                .iter()
                .map(|f| index_column_name(model, f))
                .collect();
        }
    }

    // Fall back to field-level @id, in declaration order.
    model
        .fields
        .values()
        .filter(|f| f.has_attribute("id"))
        .map(|f| {
            f.get_attribute("map")
                .and_then(|a| a.first_arg())
                .and_then(|v| v.as_string())
                .map(|s| s.to_string())
                .unwrap_or_else(|| f.name().to_string())
        })
        .collect()
}

/// The name the schema gives `model`'s primary key constraint itself:
/// `map:` on `@@id([...], map: "...")`, else on a field's `@id(map:
/// "...")`; `None` when it leaves the name to the database.
pub(crate) fn explicit_primary_key_name(model: &Model) -> Option<String> {
    let mapped = |attr: &prax_schema::ast::Attribute| {
        attr.get_arg("map")
            .and_then(|v| v.as_string())
            .map(str::to_string)
    };
    if let Some(attr) = model.get_attribute("id") {
        return mapped(attr);
    }
    model
        .fields
        .values()
        .filter_map(|f| f.get_attribute("id"))
        .find_map(mapped)
}

/// The name of `model`'s primary key constraint: the schema's own
/// ([`explicit_primary_key_name`]), else PostgreSQL's `<table>_pkey`
/// (shortened as PostgreSQL shortens it to fit 63 bytes).
pub(crate) fn primary_key_name(model: &Model) -> String {
    explicit_primary_key_name(model)
        .unwrap_or_else(|| pg_object_name(model.table_name(), None, "pkey"))
}

/// Map an `@@index`/`@@unique` field reference to its column name,
/// respecting the field's `@map` attribute. Shared with the shadow-drift
/// index signatures so both generate identical fallback index names.
pub(crate) fn index_column_name(model: &Model, field_name: &str) -> String {
    model
        .fields
        .get(field_name)
        .and_then(|f| {
            f.get_attribute("map")
                .and_then(|a| a.first_arg())
                .and_then(|v| v.as_string())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| field_name.to_string())
}

/// Extract `@@index`/`@@unique` model-level attributes as index diffs.
///
/// `@@unique` attributes are returned as `IndexDiff` with `unique: true`;
/// callers that need constraint form (e.g. CREATE TABLE) split on that flag.
/// The index options are read too (see [`read_index_options`]); one that is
/// malformed or does not apply is an error naming the model and the index.
fn extract_index_diffs(model: &Model, schema: &Schema) -> MigrateResult<Vec<IndexDiff>> {
    let mut indexes = extract_renamed_index_diffs(model, schema, &RenamedValues::new())?;
    // One a schema cannot declare has no definition to create it by.
    indexes.retain(|i| !i.unmanaged);
    Ok(indexes)
}

/// [`extract_index_diffs`] of the database's `model`, its predicates as
/// they are once the enum values are `renamed`.
fn extract_renamed_index_diffs(
    model: &Model,
    schema: &Schema,
    renamed: &RenamedValues,
) -> MigrateResult<Vec<IndexDiff>> {
    let mut indexes = Vec::new();

    for attr in &model.attributes {
        let attr_name = attr.name();
        if attr_name != "index" && attr_name != "unique" {
            continue;
        }

        // Extract the key list
        let columns = if let Some(first_arg) = attr.index_key_list() {
            match (first_arg.index_keys(), first_arg) {
                (Some(keys), _) => keys,
                // `[]`, as an unmanaged index is written.
                (None, prax_schema::ast::AttributeValue::Array(items))
                    if items.is_empty()
                        && matches!(
                            attr.get_arg("unmanaged"),
                            Some(prax_schema::ast::AttributeValue::Boolean(true))
                        ) =>
                {
                    Vec::new()
                }
                _ => {
                    eprintln!(
                        "Warning: unexpected @@{} argument type - skipping",
                        attr_name
                    );
                    continue;
                }
            }
        } else {
            eprintln!("Warning: @@{} without column list - skipping", attr_name);
            continue;
        };

        // Map field names to column names (respecting @map)
        let mut column_names = Vec::new();
        let mut orders = Vec::new();
        let mut expressions = Vec::new();
        for key in &columns {
            let (column, order, expression) = match key {
                IndexKey::Field(field) => {
                    (index_column_name(model, &field.name), field.order(), None)
                }
                IndexKey::Expr(expr) => {
                    let (sql, expression) = index_expression(expr, model, schema, renamed)
                        .map_err(|problem| {
                            MigrationError::InvalidMigration(format!(
                                "@@{attr_name} key `{expr}` on model {}: {problem}",
                                model.name()
                            ))
                        })?;
                    (sql, IndexOrder::default(), Some(expression))
                }
            };
            column_names.push(column);
            orders.push(order);
            expressions.push(expression);
        }

        // Look for custom index name via `map` or `name` named arg
        let custom_name = attr
            .get_arg("map")
            .or_else(|| attr.get_arg("name"))
            .and_then(|v: &prax_schema::ast::AttributeValue| v.as_string());

        let index_name = custom_name.map(|s: &str| s.to_string()).unwrap_or_else(|| {
            let prefix = if attr_name == "unique" { "uq" } else { "idx" };
            format!(
                "{}_{}_{}",
                prefix,
                model.table_name(),
                index_key_names(model, &columns)
            )
        });

        let mut index = IndexDiff::new(index_name, model.table_name(), column_names);
        index.unique = attr_name == "unique";
        index.explicit_name = custom_name.is_some();
        if orders.iter().any(|order| *order != IndexOrder::default()) {
            index.orders = orders;
        }
        if expressions.iter().any(Option::is_some) {
            index.expressions = expressions;
        }
        read_index_options(attr, &mut index)
            .and_then(|()| {
                let condition = match attr.condition() {
                    Some(condition) => {
                        let condition = condition.resolve(&model.fields, schema)?;
                        index.predicate = Some(SqlBackend::Postgres.render_condition(&condition)?);
                        Some(condition)
                    }
                    None => index.predicate.as_deref().and_then(parse_catalog),
                };
                if let Some(condition) = condition {
                    let now = with_renamed_values(&condition, model, schema, renamed);
                    if now != condition {
                        index.predicate = Some(SqlBackend::Postgres.render_condition(&now)?);
                    }
                    index.condition = Some(IndexCondition {
                        expr: compared(&now, model, schema),
                        retyped: false,
                    });
                } else if let Some(sql) = &index.predicate {
                    let new = |name: &str, value: &str| {
                        let values = renamed.get(name)?;
                        let (_, new) = values.iter().find(|(old, _)| old == value)?;
                        Some(new.clone())
                    };
                    index.predicate = Some(with_renamed_literals(sql, new));
                    index.condition = Some(IndexCondition {
                        expr: None,
                        retyped: false,
                    });
                }
                check_opclass_types(model, &index)
            })
            .map_err(|problem| {
                MigrationError::InvalidMigration(format!(
                    "@@{attr_name} \"{}\" on model {}: {problem}",
                    index.name,
                    model.name()
                ))
            })?;
        indexes.push(index);
    }

    Ok(indexes)
}

/// Key `expr` of an index on `model` (of `schema`): its SQL, and what it is
/// compared as, once the values of enums are `renamed`.
pub(crate) fn index_expression(
    expr: &prax_schema::expr::SchemaExpr,
    model: &Model,
    schema: &Schema,
    renamed: &RenamedValues,
) -> Result<(String, IndexExpression), String> {
    let expr = expr.resolve_key(&model.fields, schema)?;
    let expr = with_renamed_values(&expr, model, schema, renamed);
    let sql = SqlBackend::Postgres.render_condition(&expr)?;
    let compared = compared(&expr, model, schema).unwrap_or_else(|| normalized(&expr));
    let expression = IndexExpression {
        expr,
        compared,
        retyped: false,
    };
    Ok((sql, expression))
}

/// Read the options of an `@@index`/`@@unique` attribute into `index`:
///
/// - `type:` the method (`BTree`, `Hash`, `Gin`, `Gist`, `SpGist`, `Brin`,
///   `Hnsw`, `IvfFlat`; `FullText` for MySQL);
/// - `ops:` the operator classes: one for every column, or a list of one
///   per column (`ops: [int4_ops, gin_trgm_ops]`); a pgvector distance
///   (`Cosine`, `L2`, `InnerProduct`) for an HNSW or IVFFlat index, or any
///   operator class name (`jsonb_path_ops`, `gin_trgm_ops`); a vector index
///   without one uses `Cosine`, as the generator does. A well-known
///   operator class on a column of another type is an error (see
///   [`check_opclass_types`]);
/// - `where:` a partial index's predicate (SQL, a string);
/// - `nulls:` `NotDistinct` (or `Distinct`, the default), `@@unique` only;
/// - `m:` and `ef_construction:` (HNSW) and `lists:` (IVFFlat);
/// - `defaultOps:` the default operator classes an introspected index uses,
///   one or one per column (written by introspection, not by schemas);
/// - `constraint: true` on `@@unique`: the index is a UNIQUE constraint's
///   (written by introspection, not by schemas);
/// - `unmanaged: true`: an index a schema cannot declare (written by
///   introspection, not by schemas; see [`IndexDiff::unmanaged`]).
fn read_index_options(
    attr: &prax_schema::ast::Attribute,
    index: &mut IndexDiff,
) -> Result<(), String> {
    use prax_schema::ast::AttributeValue;
    let word = |name: &str| -> Result<Option<String>, String> {
        match attr.get_arg(name) {
            None => Ok(None),
            Some(AttributeValue::Ident(s)) => Ok(Some(s.to_string())),
            Some(AttributeValue::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("`{name}:` must be a name")),
        }
    };
    let number = |name: &str| -> Result<Option<u32>, String> {
        match attr.get_arg(name) {
            None => Ok(None),
            Some(AttributeValue::Int(n)) if *n > 0 => u32::try_from(*n)
                .map(Some)
                .map_err(|_| format!("`{name}:` is too large")),
            Some(_) => Err(format!("`{name}:` must be a positive integer")),
        }
    };

    if let Some(method) = word("type")? {
        index.index_type = Some(IndexType::from_str(&method).ok_or_else(|| {
            format!(
                "unknown index type `{method}` (expected BTree, Hash, Gin, Gist, SpGist, Brin, \
                 Hnsw, IvfFlat or FullText)"
            )
        })?);
    }
    if index.has_order() && !matches!(index.index_type, None | Some(IndexType::BTree)) {
        return Err(
            "only a B-tree index sorts its columns: `sort:` and `nulls:` on a column do not \
             apply to this `type:`"
                .to_string(),
        );
    }
    // `ops:` and `defaultOps:`: one name, or a list of one per column.
    let names = |name: &str| -> Result<Vec<String>, String> {
        let items: Vec<String> = match attr.get_arg(name) {
            None => return Ok(Vec::new()),
            Some(AttributeValue::Ident(s)) => vec![s.to_string()],
            Some(AttributeValue::String(s)) => vec![s.clone()],
            Some(AttributeValue::FieldRefList(items)) => {
                items.iter().map(|i| i.to_string()).collect()
            }
            Some(AttributeValue::Array(items)) => items
                .iter()
                .map(|item| match item {
                    AttributeValue::Ident(s) | AttributeValue::FieldRef(s) => Ok(s.to_string()),
                    AttributeValue::String(s) => Ok(s.clone()),
                    _ => Err(format!("`{name}:` lists operator class names")),
                })
                .collect::<Result<_, _>>()?,
            Some(_) => {
                return Err(format!(
                    "`{name}:` must be an operator class name, or a list of one per column"
                ));
            }
        };
        if items.len() > 1 && items.len() != index.columns.len() {
            return Err(format!(
                "`{name}:` lists {} operator classes for {} columns: give one for every column, \
                 or one per column",
                items.len(),
                index.columns.len()
            ));
        }
        if items.iter().any(|i| i.trim().is_empty()) {
            return Err(format!("`{name}:` has an empty operator class name"));
        }
        Ok(items)
    };
    let ops = names("ops")?;
    if let [one] = ops.as_slice()
        && let Some(distance) = VectorOps::from_str(one)
        && !one.ends_with("_ops")
    {
        if !index.is_vector_index() {
            return Err(format!(
                "`ops: {one}` is a vector distance: it needs `type: Hnsw` or `type: IvfFlat`"
            ));
        }
        index.vector_ops = Some(distance);
    } else {
        index.opclasses = ops
            .into_iter()
            .map(|op| match VectorOps::from_str(&op) {
                Some(distance) if !op.ends_with("_ops") => distance.as_ops_class().to_string(),
                _ => op,
            })
            .collect();
    }
    index.default_opclasses = names("defaultOps")?;
    match attr.get_arg("where") {
        None => {}
        Some(AttributeValue::String(predicate)) if !predicate.trim().is_empty() => {
            let mut predicate = predicate.trim().to_string();
            // A comment at its end is not to go on into what follows.
            if predicate.contains("--") {
                predicate.push('\n');
            }
            index.predicate = Some(predicate);
        }
        // An expression, which names the model's fields: the caller's.
        Some(_) if attr.condition().is_some() => {}
        Some(_) => return Err("`where:` must be a condition or a non-empty SQL string".to_string()),
    }
    if let Some(nulls) = word("nulls")? {
        index.nulls_not_distinct = match nulls.to_ascii_lowercase().as_str() {
            "notdistinct" => true,
            "distinct" => false,
            _ => {
                return Err(format!(
                    "unknown `nulls: {nulls}` (expected NotDistinct or Distinct)"
                ));
            }
        };
        if index.nulls_not_distinct && !index.unique {
            return Err("`nulls: NotDistinct` applies to @@unique only".to_string());
        }
    }
    match attr.get_arg("constraint") {
        None | Some(AttributeValue::Boolean(false)) => {}
        Some(AttributeValue::Boolean(true)) if index.unique => index.constraint = true,
        Some(AttributeValue::Boolean(true)) => {
            return Err("`constraint: true` applies to @@unique only".to_string());
        }
        Some(_) => return Err("`constraint:` must be true or false".to_string()),
    }
    match attr.get_arg("unmanaged") {
        None => {}
        Some(AttributeValue::Boolean(b)) => index.unmanaged = *b,
        Some(_) => return Err("`unmanaged:` must be true or false".to_string()),
    }
    let hnsw = index.index_type == Some(IndexType::Hnsw);
    let ivfflat = index.index_type == Some(IndexType::IvfFlat);
    for (name, applies, slot) in [
        ("m", hnsw, &mut index.hnsw_m),
        ("ef_construction", hnsw, &mut index.hnsw_ef_construction),
        ("lists", ivfflat, &mut index.ivfflat_lists),
    ] {
        if let Some(value) = number(name)? {
            if !applies {
                let method = if name == "lists" { "IvfFlat" } else { "Hnsw" };
                return Err(format!("`{name}:` needs `type: {method}`"));
            }
            *slot = Some(value);
        }
    }
    // A vector index without an operator class is created with
    // `vector_cosine_ops`; say so, so it compares as created. (An
    // introspected one names its operator class, default or not.)
    if index.is_vector_index()
        && index.opclasses.is_empty()
        && index.vector_ops.is_none()
        && index.default_opclasses.is_empty()
    {
        index.vector_ops = Some(VectorOps::Cosine);
    }
    Ok(())
}

/// The column types (lowercased, without arguments) a well-known operator
/// class indexes: `None` for one prax does not know, which PostgreSQL
/// checks when the index is created.
fn opclass_column_types(opclass: &str) -> Option<&'static [&'static str]> {
    const TEXT: &[&str] = &[
        "text",
        "varchar",
        "character varying",
        "char",
        "character",
        "bpchar",
        "citext",
    ];
    Some(match opclass {
        "gin_trgm_ops"
        | "gist_trgm_ops"
        | "text_pattern_ops"
        | "varchar_pattern_ops"
        | "bpchar_pattern_ops" => TEXT,
        "jsonb_ops" | "jsonb_path_ops" => &["jsonb"],
        "tsvector_ops" => &["tsvector"],
        "vector_l2_ops" | "vector_ip_ops" | "vector_cosine_ops" | "vector_l1_ops" => &["vector"],
        _ => return None,
    })
}

/// Check that each well-known operator class of `index` (see
/// [`opclass_column_types`]) applies to its column's type, so `ops:
/// gin_trgm_ops` on `[tenant, title]` (an `Int` and a `String`) is an
/// error here, naming the column, rather than when the migration runs.
fn check_opclass_types(model: &Model, index: &IndexDiff) -> Result<(), String> {
    let opclasses = index.column_opclasses();
    for (column, opclass) in index.columns.iter().zip(&opclasses) {
        let Some(opclass) = opclass else {
            continue;
        };
        let Some(accepted) = opclass_column_types(opclass) else {
            continue;
        };
        let Some(field) = model
            .fields
            .values()
            .find(|f| !f.is_relation() && field_column_name(f) == column)
        else {
            continue;
        };
        let ColumnType::Sql(sql_type) = column_type(field) else {
            continue;
        };
        let base = sql_type
            .split('(')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if !sql_type.ends_with("[]") && accepted.contains(&base.as_str()) {
            continue;
        }
        let hint = if index.opclasses.len() == 1 && index.columns.len() > 1 {
            format!(
                ": `ops: {opclass}` applies to every column; give one per column instead, \
                 e.g. `ops: [{}]`",
                index
                    .columns
                    .iter()
                    .zip(&opclasses)
                    .map(|(c, o)| match o {
                        Some(o) if c != column => o.clone(),
                        _ => format!("<{c}'s>"),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        } else {
            String::new()
        };
        return Err(format!(
            "operator class `{opclass}` does not apply to column \"{column}\" of type \
             `{sql_type}`{hint}"
        ));
    }
    Ok(())
}

/// Check that `backend` can create `index` of model `model` as declared:
/// PostgreSQL honours every option but `type: FullText` (a MySQL index);
/// MySQL only `type: FullText` (and B-tree); the other backends none. A
/// column's `sort: Desc` is every backend's but DuckDB's (whose indexes have
/// no order), its `nulls:` PostgreSQL's alone. An option a backend cannot honour is an error naming the model and the
/// index, never a silent fallback.
fn check_index_support(backend: SqlBackend, model: &str, index: &IndexDiff) -> MigrateResult<()> {
    let method = index.index_type.unwrap_or(IndexType::BTree);
    let unsupported: Option<String> = match backend {
        SqlBackend::Postgres => (method == IndexType::FullText).then(|| {
            "`type: FullText` (PostgreSQL full-text search indexes a tsvector: use `type: Gin` \
             on a `@db.TsVector` column, or `type: Gin, ops: gin_trgm_ops` with pg_trgm)"
                .to_string()
        }),
        _ => {
            let plain = IndexDiff {
                index_type: None,
                orders: Vec::new(),
                ..index.clone()
            };
            let method_ok = match backend {
                SqlBackend::MySql => matches!(method, IndexType::BTree | IndexType::FullText),
                _ => method == IndexType::BTree,
            };
            if index.has_expressions() {
                Some("a key that is an expression".to_string())
            } else if !method_ok {
                Some(format!("`type: {method:?}`"))
            } else if index.orders.iter().any(|order| order.nulls.is_some()) {
                Some("`nulls:` on an index column".to_string())
            } else if backend == SqlBackend::DuckDb && index.has_order() {
                Some("`sort: Desc` on an index column".to_string())
            } else if plain.has_options() {
                Some(
                    "index options other than `type:` (`ops:`, `where:`, `nulls:`, `m:`, \
                     `ef_construction:`, `lists:`)"
                        .to_string(),
                )
            } else {
                None
            }
        }
    };
    match unsupported {
        None => Ok(()),
        Some(what) => Err(MigrationError::InvalidMigration(format!(
            "index \"{}\" on model {model}: {what} is not supported on {backend:?}",
            index.name
        ))),
    }
}

/// A warning for each index with a sort order or an expression `diff` drops
/// because `target` (the schema) does not declare it, or creates again
/// without its order because `target` declares it without one, with the
/// attribute that keeps it.
/// Before they could be declared, migrations left these indexes alone.
#[must_use]
pub fn lost_index_order_warnings(diff: &SchemaDiff, target: &Schema) -> Vec<String> {
    let mut warnings = Vec::new();
    for alter in &diff.alter_models {
        let model = target
            .models
            .values()
            .find(|m| m.table_name() == alter.table_name);
        let dropped = alter
            .drop_indexes
            .iter()
            .map(|index| (index, "is dropped: the schema does not declare it"));
        let reordered = alter
            .change_indexes
            .iter()
            .filter(|change| !change.new.has_order())
            .map(|change| {
                (
                    &change.old,
                    "is created again without its sort order: the schema declares it without one",
                )
            });
        let dropped_columns: HashSet<&str> = alter.drop_fields.iter().map(String::as_str).collect();
        let lost = |sql: &str| mentions(sql, &dropped_columns) || uses_enum(sql, &diff.drop_enums);
        let was_left_alone = |i: &IndexDiff| i.has_order() || i.has_expressions();
        let reordered = reordered.filter(|(i, _)| i.has_order());
        for (index, what) in dropped.filter(|(i, _)| was_left_alone(i)).chain(reordered) {
            let mut warning = format!(
                "index \"{}\" on \"{}\" {what}",
                index.name, index.table_name
            );
            if let Some(declaration) = index_declaration(index, model, target, &lost) {
                warning.push_str(&format!(
                    ". To keep it, declare `{declaration}` on model {}",
                    alter.name
                ));
            }
            warnings.push(warning);
        }
    }
    let of_views = diff.drop_view_indexes.iter().filter(|index| {
        let same = |c: &&IndexDiff| c.name == index.name && c.table_name == index.table_name;
        (index.has_order() || index.has_expressions())
            && !diff.create_indexes.iter().any(|c| same(&c))
    });
    for index in of_views {
        let keep = view_index_declaration(index, target)
            .map(|keep| format!(". To keep it, {keep}"))
            .unwrap_or_default();
        warnings.push(format!(
            "index \"{}\" on \"{}\" is dropped: the schema does not declare it{keep}",
            index.name, index.table_name
        ));
    }
    warnings
}

/// How the schema `target` keeps `index`, a materialized view's: ``declare
/// `@@index(...)` on view V``. `None` when it cannot, or has no such view.
#[must_use]
pub fn view_index_declaration(index: &IndexDiff, target: &Schema) -> Option<String> {
    let view = target
        .views
        .values()
        .find(|v| v.view_name() == index.table_name)?;
    let declaration = index_declaration(index, Some(&view_model(view)), target, &|_| false)?;
    Some(format!("declare `{declaration}` on view {}", view.name()))
}

/// Index `index` of the database as `model` (its table's, when the schema
/// has one) declares it: `@@index([userId, createdAt(sort: Desc)], map:
/// "...")`. Only the options such an index can have. `None` when `model` (of
/// `schema`) has not all of its columns, or cannot declare a key.
/// `lost` tells whether a condition that is not read uses something else
/// the schema loses.
fn index_declaration(
    index: &IndexDiff,
    model: Option<&Model>,
    schema: &Schema,
    lost: &dyn Fn(&str) -> bool,
) -> Option<String> {
    use prax_schema::ast::{Attribute, AttributeArg, AttributeValue, Ident, IndexField, Span};

    let span = Span::new(0, 0);
    let named = |name: &str, value| AttributeArg::named(Ident::new(name, span), value, span);
    let declarable = index.key_columns().iter().all(|column| {
        model.is_none_or(|m| {
            m.fields
                .values()
                .any(|f| !f.is_relation() && field_column_name(f) == column)
        })
    });
    if !declarable {
        return None;
    }
    // Nor can its condition be declared with a value an enum has lost.
    let declared = match index.condition.as_ref().and_then(|c| c.expr.as_ref()) {
        Some(condition) => Some(condition_declaration(condition, model?, schema)?),
        None => None,
    };
    // Declared as SQL, it is the database's.
    let loses_value = !matches!(declared, Some(Ok(_)))
        && index
            .predicate
            .as_deref()
            .is_some_and(|sql| uses_lost_value(sql, schema) || lost(sql));
    if loses_value {
        return None;
    }
    let field_of = |column: &String| {
        model
            .and_then(|m| {
                m.fields
                    .values()
                    .find(|f| !f.is_relation() && field_column_name(f) == column)
            })
            .map_or_else(|| column.clone(), |f| f.name().to_string())
    };
    let keys = index
        .columns
        .iter()
        .zip(index.column_orders())
        .enumerate()
        .map(|(i, (column, order))| match index.expression(i) {
            Some(key) => key_declaration(&key.expr, model?, schema)?
                .ok()
                .map(IndexKey::Expr),
            None => Some(IndexKey::Field(IndexField::with_order(
                field_of(column),
                order,
            ))),
        })
        .collect::<Option<_>>()?;
    let mut args = vec![AttributeArg::positional(
        AttributeValue::from_index_keys(keys),
        span,
    )];
    match index.opclasses.as_slice() {
        [] => {}
        [one] => args.push(named("ops", AttributeValue::Ident(one.as_str().into()))),
        many => args.push(named(
            "ops",
            AttributeValue::FieldRefList(many.iter().map(|o| o.as_str().into()).collect()),
        )),
    }
    match (declared, &index.predicate) {
        (Some(Ok(condition)), _) => args.push(named("where", condition.into())),
        (_, Some(sql)) => args.push(named("where", AttributeValue::String(sql.clone()))),
        (_, None) => {}
    }
    if index.nulls_not_distinct {
        args.push(named("nulls", AttributeValue::Ident("NotDistinct".into())));
    }
    args.push(named("map", AttributeValue::String(index.name.clone())));
    let name = if index.unique { "unique" } else { "index" };
    let attribute = Attribute::new(Ident::new(name, span), args, span);
    Some(render_model_attribute(&attribute))
}

/// Whether `index` is a SQLite UNIQUE constraint's, read from the database:
/// SQLite names those itself (`sqlite_autoindex_<table>_<n>`), and reserves
/// the prefix.
fn is_sqlite_constraint(index: &IndexDiff) -> bool {
    index.name.starts_with("sqlite_autoindex_")
}

/// Fail when a SQLite UNIQUE constraint is dropped or changed: SQLite can
/// do neither to an existing table's (`DROP INDEX` on its index fails), and
/// prax does not rebuild tables.
fn check_no_sqlite_constraint_changes<'a>(
    drops: impl Iterator<Item = &'a IndexDiff>,
    changes: &'a [IndexChange],
) -> MigrateResult<()> {
    let dropped = drops
        .chain(changes.iter().map(|c| &c.old))
        .find(|i| is_sqlite_constraint(i));
    match dropped {
        None => Ok(()),
        Some(index) => Err(MigrationError::InvalidMigration(format!(
            "the unique constraint on \"{}\" ({}) was created with the table, and SQLite cannot \
             drop or change it: rebuild the table in a migration written by hand (create a new \
             table without it, copy the rows, drop the old table, rename the new one), or keep \
             the `@unique` or `@@unique` as it was. An index to add beside it needs another \
             `map:` name",
            index.table_name,
            index.columns.join(", ")
        ))),
    }
}

/// Whether `index` is on one column alone, one of `dropped`.
fn of_dropped_column(index: &IndexDiff, dropped: &[String]) -> bool {
    matches!(index.columns.as_slice(), [column] if dropped.contains(column))
}

/// Fail when `diff` drops a SQLite column that was created `UNIQUE` with its
/// table, which SQLite refuses ("cannot drop UNIQUE column").
///
/// Not part of [`SchemaDiffer::diff`]: a column the schema no longer has is
/// only dropped when the caller allows destructive changes, and one kept is
/// no error. Call it on the diff that is to be applied.
///
/// # Errors
///
/// [`MigrationError::InvalidMigration`], naming the table and the column.
pub fn check_sqlite_column_drops(diff: &SchemaDiff) -> MigrateResult<()> {
    for alter in &diff.alter_models {
        let unique = alter
            .drop_indexes
            .iter()
            .find(|i| is_sqlite_constraint(i) && of_dropped_column(i, &alter.drop_fields));
        if let Some(index) = unique {
            return Err(MigrationError::InvalidMigration(format!(
                "column \"{}\" of \"{}\" was created UNIQUE with the table, and SQLite cannot \
                 drop it: rebuild the table in a migration written by hand (create a new table \
                 without it, copy the rows, drop the old table, rename the new one), or keep \
                 the field and its `@unique`",
                index.columns.join(", "),
                alter.table_name,
            )));
        }
    }
    Ok(())
}

/// The first column of `index` (on `model`'s table) whose type prax cannot
/// manage, with that type.
fn unmanaged_index_column(model: &Model, index: &IndexDiff) -> Option<(String, String)> {
    index.key_columns().iter().find_map(|column| {
        let field = model
            .fields
            .values()
            .find(|f| !f.is_relation() && field_column_name(f) == column)?;
        match column_type(field) {
            ColumnType::Unsupported(sql_type) => Some((column.clone(), sql_type)),
            ColumnType::Sql(_) => None,
        }
    })
}

/// Whether `sql`, a condition of the database that is not read, has a value
/// its enum does not have in `schema`.
fn uses_lost_value(sql: &str, schema: &Schema) -> bool {
    let lost = std::cell::Cell::new(false);
    with_renamed_literals(sql, |name, value| {
        let own = schema.enums.values().find(|e| e.database_name() == name);
        if own.is_some_and(|e| e.variants.iter().all(|v| v.db_value() != value)) {
            lost.set(true);
        }
        None
    });
    lost.get()
}

/// Whether `sql`, a condition of the database that is not read, has a value
/// of one of `enums`.
fn uses_enum(sql: &str, enums: &[String]) -> bool {
    let found = std::cell::Cell::new(false);
    with_renamed_literals(sql, |name, _| {
        if enums.iter().any(|e| e == name) {
            found.set(true);
        }
        None
    });
    found.get()
}

/// Whether the predicates of two indexes, both read, mean the same.
fn same_index_condition(source: &IndexDiff, target: &IndexDiff) -> bool {
    let read = |i: &IndexDiff| Some(normalized(i.condition.as_ref()?.expr.as_ref()?));
    read(source).is_some_and(|have| read(target) == Some(have))
}

/// The enum values each enum of `source` has under another name in
/// `target` (see [`enum_alter`]).
fn renamed_enum_values(source: &Schema, target: &Schema) -> RenamedValues {
    let mut renamed = RenamedValues::new();
    for old in source.enums.values() {
        let name = old.database_name();
        if let Some(new) = target.enums.values().find(|e| e.database_name() == name)
            && let Some(alter) = enum_alter(name, old, new)
            && !alter.rename_values.is_empty()
        {
            renamed.insert(name.to_string(), alter.rename_values);
        }
    }
    renamed
}

/// The type a condition on `field` (of a model of `schema`) sees.
pub(crate) fn condition_type(field: &Field, schema: &Schema) -> Option<Type> {
    let column = enum_column_type(field, schema).unwrap_or_else(|| column_type(field));
    Some(Type::named(column_type_display(&column)))
}

/// Whether database index `source` is target index `target` (same shape)
/// as declared: same method (none is B-tree), operator class (an explicit
/// one matches the database's default one it names), order of each column
/// (one that spells out the default matches none), predicate (compared in
/// PostgreSQL's form when it was read, see [`crate::canonical`]),
/// `NULLS NOT DISTINCT` and storage parameters (a pgvector parameter left
/// out is pgvector's default, so `m: 16` matches none).
fn index_matches(source: &IndexDiff, target: &IndexDiff, canonical: &CanonicalForms) -> bool {
    let method = |i: &IndexDiff| i.index_type.unwrap_or(IndexType::BTree);
    // Column by column: none wanted matches none set (a default one, as
    // introspection reads it, is none); one wanted matches the same one,
    // set or default.
    let have = source.column_opclasses();
    let defaults = source.column_default_opclasses();
    let opclass = target.columns.len() == source.columns.len()
        && target
            .column_opclasses()
            .iter()
            .enumerate()
            .all(|(i, wanted)| match wanted {
                None => have.get(i).is_some_and(Option::is_none),
                Some(wanted) => {
                    have.get(i)
                        .is_some_and(|h| h.as_deref() == Some(wanted.as_str()))
                        || defaults
                            .get(i)
                            .is_some_and(|d| d.as_deref() == Some(wanted.as_str()))
                }
            });
    let predicate = match (&source.predicate, &target.predicate) {
        (None, None) => true,
        (Some(have), Some(wanted)) => {
            let canonical = canonical
                .predicate_of(&target.table_name, wanted)
                .unwrap_or(wanted);
            let read = source.condition.as_ref();
            !read.is_some_and(|c| c.retyped)
                && (have.trim() == canonical.trim() || same_index_condition(source, target))
        }
        _ => false,
    };
    source.table_name == target.table_name
        && source.has_keys_of(target)
        && !source.expressions.iter().flatten().any(|key| key.retyped)
        && source.column_orders() == target.column_orders()
        && source.unique == target.unique
        && method(source) == method(target)
        && opclass
        && predicate
        && source.nulls_not_distinct == target.nulls_not_distinct
        && source.effective_hnsw_m() == target.effective_hnsw_m()
        && source.effective_hnsw_ef_construction() == target.effective_hnsw_ef_construction()
        && source.effective_ivfflat_lists() == target.effective_ivfflat_lists()
}

/// Whether `field`'s `@unique` is written into its column definition
/// (`email TEXT UNIQUE`, which the database names `<table>_<column>_key`):
/// one with no `map:`, on a field that is not `@id`. A named one, or one on
/// an `@id` field (which a column's `PRIMARY KEY UNIQUE` would not create:
/// PostgreSQL folds a unique that repeats the key into the key), is a
/// table constraint of its own ([`field_unique_indexes`]).
fn unique_is_inline(field: &Field) -> bool {
    field
        .get_attribute("unique")
        .is_some_and(|u| u.get_arg("map").is_none())
        && !field.has_attribute("id")
}

/// The UNIQUE constraint of each field-level `@unique` of `model` (not a
/// relation, not of a type prax cannot manage, not on a column in `skip`),
/// as a single-column unique index named `@unique(map: ...)` or, by
/// default, as PostgreSQL names an inline one: `<table>_<column>_key`
/// (shortened as PostgreSQL shortens it to fit 63 bytes). An `@id` field's
/// `@unique` is one too, on both sides of a diff alike: introspection reads
/// a unique on a primary key column as the column's `@unique`.
fn field_unique_indexes(model: &Model, skip: &[String]) -> Vec<IndexDiff> {
    let mut indexes: Vec<IndexDiff> = model
        .fields
        .values()
        .filter(|f| !f.is_relation() && f.has_attribute("unique"))
        .filter(|f| matches!(column_type(f), ColumnType::Sql(_)))
        .map(|f| (f, field_column_name(f).to_string()))
        .filter(|(_, column)| !skip.contains(column))
        .map(|(f, column)| {
            let explicit = f
                .get_attribute("unique")
                .and_then(|a| a.get_arg("map"))
                .and_then(|v| v.as_string())
                .map(str::to_string);
            let name = explicit
                .clone()
                .unwrap_or_else(|| pg_object_name(model.table_name(), Some(&column), "key"));
            let mut index = IndexDiff::new(name, model.table_name(), vec![column]).as_constraint();
            index.explicit_name = explicit.is_some();
            index
        })
        .collect();
    indexes.sort_by(|a, b| a.name.cmp(&b.name));
    indexes
}

/// Pair the database's indexes (`source`) with the schema's (`target`), one
/// to one: an index is never paired twice, so two indexes on the same
/// columns (a B-tree and a partial one, two HNSW indexes with different
/// distances) stay two. In order:
///
/// 1. identical definitions ([`index_matches`]: columns, uniqueness, method,
///    operator classes, column orders, predicate, `NULLS NOT DISTINCT`,
///    parameters),
///    same-named ones first: nothing to do, unless the schema names the
///    index explicitly (`map:`) and the database calls it something else:
///    then it is renamed;
/// 2. the same name: a changed definition, recreated;
/// 3. the same columns and uniqueness: a changed definition, recreated;
/// 4. the rest: the schema's are created, the database's dropped.
///
/// Returns `(add, drop, change, rename)`, each sorted by name.
fn pair_indexes(
    source: &[IndexDiff],
    target: &[IndexDiff],
    canonical: &CanonicalForms,
) -> (
    Vec<IndexDiff>,
    Vec<IndexDiff>,
    Vec<IndexChange>,
    Vec<IndexChange>,
) {
    let by_name = |a: &&IndexDiff, b: &&IndexDiff| {
        a.name.cmp(&b.name).then_with(|| a.columns.cmp(&b.columns))
    };
    let mut sources: Vec<Option<&IndexDiff>> = {
        let mut v: Vec<&IndexDiff> = source.iter().collect();
        v.sort_by(by_name);
        v.into_iter().map(Some).collect()
    };
    let mut targets: Vec<Option<&IndexDiff>> = {
        let mut v: Vec<&IndexDiff> = target.iter().collect();
        v.sort_by(by_name);
        v.into_iter().map(Some).collect()
    };

    // Pair each remaining target with the first remaining source `pairs`
    // accepts, and return the pairs.
    fn take<'a>(
        sources: &mut [Option<&'a IndexDiff>],
        targets: &mut [Option<&'a IndexDiff>],
        pairs: impl Fn(&IndexDiff, &IndexDiff) -> bool,
    ) -> Vec<(&'a IndexDiff, &'a IndexDiff)> {
        let mut paired = Vec::new();
        for slot in targets.iter_mut() {
            let Some(target) = *slot else {
                continue;
            };
            let found = sources
                .iter_mut()
                .find(|s| s.is_some_and(|source| pairs(source, target)));
            if let Some(source_slot) = found
                && let Some(source) = source_slot.take()
            {
                paired.push((source, target));
                *slot = None;
            }
        }
        paired
    }

    let same = |s: &IndexDiff, t: &IndexDiff| index_matches(s, t, canonical);
    take(&mut sources, &mut targets, |s, t| {
        s.name == t.name && same(s, t)
    });
    // Identical under another name: renamed when the schema names it,
    // else kept under the database's name.
    let (explicit, mut kept): (Vec<_>, Vec<_>) = take(&mut sources, &mut targets, same)
        .into_iter()
        .filter(|(old, new)| old.name != new.name)
        .partition(|(_, new)| new.explicit_name);
    let mut renames: Vec<IndexChange> = explicit
        .into_iter()
        .map(|(old, new)| IndexChange {
            old: old.clone(),
            new: new.clone(),
        })
        .collect();
    let mut changes: Vec<IndexChange> = take(&mut sources, &mut targets, |s, t| s.name == t.name)
        .into_iter()
        .chain(take(&mut sources, &mut targets, |s, t| {
            s.unique == t.unique && s.has_keys_of(t)
        }))
        .map(|(old, new)| IndexChange {
            old: old.clone(),
            new: new.clone(),
        })
        .collect();
    changes.sort_by(|a, b| a.new.name.cmp(&b.new.name));

    let adds: Vec<IndexDiff> = targets.into_iter().flatten().cloned().collect();
    let drops: Vec<IndexDiff> = sources.into_iter().flatten().cloned().collect();

    // A kept index holding a name another index takes (a rename's, a new
    // or recreated one's) is renamed to the schema's name for it first,
    // which may free a name in turn.
    let mut wanted: HashSet<String> = renames
        .iter()
        .map(|r| r.new.name.clone())
        .chain(adds.iter().map(|a| a.name.clone()))
        .chain(
            changes
                .iter()
                .filter(|c| c.old.name != c.new.name)
                .map(|c| c.new.name.clone()),
        )
        .collect();
    while let Some(i) = kept.iter().position(|(old, _)| wanted.contains(&old.name)) {
        let (old, new) = kept.remove(i);
        wanted.insert(new.name.clone());
        renames.push(IndexChange {
            old: old.clone(),
            new: new.clone(),
        });
    }
    renames.sort_by(|a, b| a.new.name.cmp(&b.new.name));
    (adds, drops, changes, renames)
}

/// Fail when a unique index `changes` recreates is one a foreign key of
/// `source` (the database) references: PostgreSQL cannot drop it while
/// the foreign key depends on it, and dropping and re-adding the foreign
/// key (revalidating every row, under a lock on the referencing table) is
/// not something to do implicitly. The error names the foreign key.
fn check_no_foreign_key_depends(changes: &[IndexChange], source: &Schema) -> MigrateResult<()> {
    let referenced = |old: &IndexDiff| -> Option<(String, String)> {
        if !old.unique || old.predicate.is_some() {
            return None;
        }
        let mut columns = old.columns.clone();
        columns.sort();
        source.models.values().find_map(|model| {
            extract_foreign_keys(model, source)
                .into_iter()
                .find_map(|fk| {
                    let mut referenced = fk.referenced_columns.clone();
                    referenced.sort();
                    (fk.referenced_table == old.table_name && referenced == columns)
                        .then(|| (fk.constraint_name, model.table_name().to_string()))
                })
        })
    };
    for change in changes {
        if let Some((fk, table)) = referenced(&change.old) {
            return Err(MigrationError::InvalidMigration(format!(
                "unique index \"{}\" on \"{}\" changes, but foreign key \"{fk}\" on \"{table}\" \
                 references it, so it cannot be dropped and created again: write this migration \
                 by hand (drop \"{fk}\", recreate the index, add \"{fk}\" back), or change the \
                 index and the relation in separate migrations",
                change.old.name, change.old.table_name
            )));
        }
    }
    Ok(())
}

/// The foreign keys of `model` (of `schema`): one per relation field that
/// holds the foreign key columns (`@relation(fields: ..., references:
/// ...)`), with the database's column names.
#[must_use]
pub fn foreign_keys_of(model: &Model, schema: &Schema) -> Vec<ForeignKeyDiff> {
    extract_foreign_keys(model, schema)
}

/// Extract foreign key constraints from a model's relation fields.
fn extract_foreign_keys(model: &Model, schema: &Schema) -> Vec<ForeignKeyDiff> {
    let mut fks = Vec::new();

    for field in model.fields.values() {
        if !field.is_relation() {
            continue;
        }

        let attrs = field.extract_attributes();
        let Some(rel) = &attrs.relation else {
            continue;
        };

        // Only the side that holds the FK columns generates a constraint
        if rel.fields.is_empty() || rel.references.is_empty() {
            continue;
        }

        // Resolve the referenced table name from the field's model type
        // Use @@map-aware table name lookup
        let referenced_table = match &field.field_type {
            FieldType::Model(name) => {
                schema
                    .models
                    .get(name.as_str())
                    .map(|m| m.table_name().to_string())
                    .unwrap_or_else(|| {
                        eprintln!(
                            "Warning: referenced model '{}' not found in schema; using model name as table name",
                            name
                        );
                        name.to_string()
                    })
            }
            _ => continue,
        };

        // FK columns must be the *database column* names, resolving each
        // field reference through `@map` — otherwise a `@map`'d field like
        // `organizationId @map("organization_id")` would emit
        // `FOREIGN KEY ("organizationId")`, referencing a column that does
        // not exist. `index_column_name` resolves a field ref against a
        // model's `@map`.
        let columns: Vec<String> = rel
            .fields
            .iter()
            .map(|f| index_column_name(model, f))
            .collect();
        // Referenced columns resolve against the *referenced* model's `@map`
        // when it is in the schema; otherwise fall back to the raw ref.
        let referenced_model = match &field.field_type {
            FieldType::Model(name) => schema.models.get(name.as_str()),
            _ => None,
        };
        let referenced_columns: Vec<String> = rel
            .references
            .iter()
            .map(|r| match referenced_model {
                Some(m) => index_column_name(m, r),
                None => r.to_string(),
            })
            .collect();

        let constraint_name = rel
            .map
            .clone()
            .unwrap_or_else(|| format!("fk_{}_{}", model.table_name(), columns.join("_")));

        fks.push(ForeignKeyDiff {
            constraint_name,
            columns,
            referenced_table,
            referenced_columns,
            on_delete: rel.on_delete.map(|a| a.as_str().to_string()),
            on_update: rel.on_update.map(|a| a.as_str().to_string()),
            deferrability: Deferrability::of_relation(field),
        });
    }

    fks
}

/// Render an AttributeValue to SQL literal syntax (ANSI SQL with TRUE/FALSE/CURRENT_TIMESTAMP).
/// SQLite generators can post-process TRUE→1, FALSE→0.
///
/// DIALECT CONTRACT: the differ is dialect-agnostic (`SchemaDiffer` never
/// learns the target backend), so function defaults render in their Postgres
/// form and each vendor generator MUST remap them before emitting DDL:
/// - `uuid()` → `gen_random_uuid()` here (Postgres/DuckDB-valid). MySQL:
///   `(UUID())`; MSSQL: `NEWID()`; SQLite: no built-in — use
///   `lower(hex(randomblob(16)))` or generate app-side and surface a warning.
/// - `now()` → `CURRENT_TIMESTAMP` is ANSI-valid on every supported dialect.
fn render_default_sql_ansi(value: &prax_schema::ast::AttributeValue) -> Option<String> {
    use prax_schema::ast::AttributeValue;

    match value {
        AttributeValue::Int(i) => Some(i.to_string()),
        AttributeValue::Float(f) => Some(f.to_string()),
        AttributeValue::Boolean(true) => Some("TRUE".to_string()),
        AttributeValue::Boolean(false) => Some("FALSE".to_string()),
        AttributeValue::String(s) => {
            // SQL single-quoted literal with doubled quotes for escaping
            Some(format!("'{}'", s.replace('\'', "''")))
        }
        AttributeValue::Ident(name) => {
            // Treat as enum variant or constant - quote it
            Some(format!("'{}'", name))
        }
        AttributeValue::Function(name, args) => {
            // Map common functions to SQL builtins
            if CLIENT_SIDE_DEFAULTS.contains(&name.as_str()) {
                // Generated by the client (or, for `autoincrement()`, by the
                // column's sequence): no SQL default.
                None
            } else if name == "dbgenerated" {
                // The expression itself, verbatim.
                match args.first() {
                    Some(AttributeValue::String(expr)) => Some(expr.clone()),
                    _ => None,
                }
            } else if name == "now" && args.is_empty() {
                Some("CURRENT_TIMESTAMP".to_string())
            } else if name == "uuid" && args.is_empty() {
                // UUID generation - Postgres form; non-Postgres generators
                // must remap (see fn doc).
                Some("gen_random_uuid()".to_string())
            } else {
                // Other functions - attempt to render recursively
                let arg_strs: Vec<String> =
                    args.iter().filter_map(render_default_sql_ansi).collect();
                Some(format!("{}({})", name, arg_strs.join(", ")))
            }
        }
        // A list default: a PostgreSQL array literal (`'{a,"b c"}'`), in the
        // form PostgreSQL reports it back in.
        AttributeValue::Array(items) => {
            let literal = postgres_array_literal(items)?;
            Some(format!("'{}'", literal.replace('\'', "''")))
        }
        AttributeValue::FieldRef(_)
        | AttributeValue::FieldRefList(_)
        | AttributeValue::IndexFieldList(_)
        | AttributeValue::IndexKeyList(_)
        | AttributeValue::SearchVector(_)
        | AttributeValue::Expr(_) => {
            // Not valid in DEFAULT clauses
            eprintln!(
                "Warning: unsupported default value type {:?} - skipping default",
                value
            );
            None
        }
    }
}

/// `@default` functions with no SQL default: `cuid()`, `cuid2()`,
/// `ulid()` and `nanoid()` values are generated by the client, and
/// `autoincrement()` (and MongoDB's `auto()`) make the column
/// auto-incrementing instead.
const CLIENT_SIDE_DEFAULTS: &[&str] = &["cuid", "cuid2", "ulid", "nanoid", "autoincrement", "auto"];

/// Whether default `sql` takes a value of sequence `name`:
/// `nextval('name'::regclass)`, `nextval('app."Name"')`.
///
/// As PostgreSQL reads it: in any case, and with a name in any case unless
/// it is quoted.
fn takes_values_of(sql: &str, name: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    lower.match_indices("nextval").any(|(at, call)| {
        let argument = sql[at + call.len()..].trim_start().strip_prefix('(');
        let Some(text) = argument.and_then(|a| a.trim_start().strip_prefix('\'')) else {
            return false;
        };
        let text = text.split('\'').next().unwrap_or_default();
        let mut quoted = false;
        let mut parts = text.rsplit(|c| {
            quoted ^= c == '"';
            c == '.' && !quoted
        });
        let last = parts.next().unwrap_or_default().trim();
        match last.strip_prefix('"').and_then(|l| l.strip_suffix('"')) {
            Some(last) => last.replace("\"\"", "\"") == name,
            None => last.to_ascii_lowercase() == name,
        }
    })
}

/// What changing sequence `have` to `wanted` does to its value, or needs of
/// it, when it is not one of the new ones for certain.
fn sequence_change_warning(have: &SequenceDiff, wanted: &SequenceDiff) -> Option<String> {
    let (old, new) = (&have.options, &wanted.options);
    if wanted.starts_again_after(have) {
        return Some(format!(
            "sequence \"{}\" starts again at {}: none of its values is one of the new ones",
            wanted.name, new.start
        ));
    }
    (new.min > old.min || new.max < old.max).then(|| {
        format!(
            "changing sequence \"{}\" fails if its current value is not from {} to {}",
            wanted.name, new.min, new.max
        )
    })
}

/// Whether the field auto-increments: `@auto`, or `@default(autoincrement())`.
fn is_auto_increment(field: &Field) -> bool {
    field.has_attribute("auto")
        || field
            .get_attribute("default")
            .and_then(|attr| attr.first_arg())
            .is_some_and(|v| {
                matches!(v, prax_schema::ast::AttributeValue::Function(name, _)
                    if name == "autoincrement" || name == "auto")
            })
}

/// A rendered default in the form defaults are compared in: the casts
/// PostgreSQL adds to string literals when it stores an expression
/// (`nextval('s')` reads back as `nextval('s'::regclass)`, `lower('X')` as
/// `lower('X'::text)`) are dropped.
fn canonical_default(default: &str) -> String {
    const LITERAL_CASTS: &[&str] = &["::regclass", "::text", "::character varying"];
    let mut out = String::with_capacity(default.len());
    let mut rest = default;
    while let Some(start) = rest.find('\'') {
        out.push_str(&rest[..start]);
        // The literal, `''` escapes included.
        let mut end = start + 1;
        let bytes = rest.as_bytes();
        while end < bytes.len() {
            if bytes[end] == b'\'' {
                if bytes.get(end + 1) == Some(&b'\'') {
                    end += 2;
                    continue;
                }
                break;
            }
            end += 1;
        }
        let literal_end = (end + 1).min(rest.len());
        out.push_str(&rest[start..literal_end]);
        rest = &rest[literal_end..];
        if let Some(cast) = LITERAL_CASTS.iter().find(|c| rest.starts_with(*c)) {
            rest = &rest[cast.len()..];
        }
    }
    out.push_str(rest);
    out
}

/// The PostgreSQL array literal (without the SQL quotes) of `items`, as
/// PostgreSQL prints it: elements are quoted only when they must be, booleans
/// are `t`/`f`. `None` when an element cannot be a default.
fn postgres_array_literal(items: &[prax_schema::ast::AttributeValue]) -> Option<String> {
    use prax_schema::ast::AttributeValue;
    let element = |value: &AttributeValue| -> Option<String> {
        Some(match value {
            AttributeValue::Int(i) => i.to_string(),
            AttributeValue::Float(f) => f.to_string(),
            AttributeValue::Boolean(b) => if *b { "t" } else { "f" }.to_string(),
            AttributeValue::String(text) => quote_array_element(text),
            AttributeValue::Ident(name) => quote_array_element(name),
            AttributeValue::Array(inner) => postgres_array_literal(inner)?,
            _ => return None,
        })
    };
    let elements: Option<Vec<String>> = items.iter().map(element).collect();
    Some(format!("{{{}}}", elements?.join(",")))
}

/// An array element as PostgreSQL prints it: double-quoted (with `"` and
/// `\` escaped) when empty, `NULL`, or holding whitespace or `{}",\`.
pub(crate) fn quote_array_element(text: &str) -> String {
    let needs_quotes = text.is_empty()
        || text.eq_ignore_ascii_case("null")
        || text
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '{' | '}' | ',' | '"' | '\\'));
    if needs_quotes {
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        text.to_string()
    }
}

/// Render a field's `@default` attribute to its ANSI SQL form, if any.
///
/// A list's `[A, B]` (bare identifiers, parsed as a field reference list) is
/// an array of those values; a non-list `Json` field's array default is JSON
/// text (`'[1, 2]'`), not a PostgreSQL array.
fn field_default_sql(field: &Field) -> Option<String> {
    use prax_schema::ast::{AttributeValue, ScalarType};
    let value = field.get_attribute("default")?.first_arg()?;
    match value {
        // `[A, B]` / `[true, false]` (bare words) parse as a field reference
        // list: read them as values.
        AttributeValue::FieldRefList(_) if field.is_list() => {
            render_default_sql_ansi(&AttributeValue::Array(value.list_items()?))
        }
        AttributeValue::Array(_)
            if !field.is_list()
                && matches!(field.field_type, FieldType::Scalar(ScalarType::Json)) =>
        {
            let json = json_text(value)?;
            Some(format!("'{}'", json.replace('\'', "''")))
        }
        other => render_default_sql_ansi(other),
    }
}

/// `value` as JSON text, for a `Json` field's array default.
fn json_text(value: &prax_schema::ast::AttributeValue) -> Option<String> {
    use prax_schema::ast::AttributeValue;
    Some(match value {
        AttributeValue::Int(i) => i.to_string(),
        AttributeValue::Float(f) => serde_json::Number::from_f64(*f)?.to_string(),
        AttributeValue::Boolean(b) => b.to_string(),
        AttributeValue::String(s) => serde_json::Value::String(s.clone()).to_string(),
        AttributeValue::Array(items) => {
            let items: Option<Vec<String>> = items.iter().map(json_text).collect();
            // `jsonb`'s output spacing, which is how PostgreSQL reports it.
            format!("[{}]", items?.join(", "))
        }
        _ => return None,
    })
}

/// [`field_default_sql`] of a target's `field` on a database with `rules`:
/// one without arrays stores a list as JSON, and so its default.
fn target_default_sql(field: &Field, rules: NameRules) -> Option<String> {
    use prax_schema::ast::AttributeValue;
    let has_no_arrays = matches!(
        rules,
        NameRules::MySql | NameRules::Mssql | NameRules::Sqlite
    );
    if has_no_arrays
        && field.is_list()
        && let Some(items) = field
            .get_attribute("default")
            .and_then(|a| a.first_arg())
            .and_then(AttributeValue::list_items)
    {
        let items = items
            .iter()
            .map(|item| match item {
                AttributeValue::Ident(name) => AttributeValue::String(name.to_string()),
                other => other.clone(),
            })
            .collect();
        let json = json_text(&AttributeValue::Array(items))?;
        return Some(format!("'{}'", json.replace('\'', "''")));
    }
    field_default_sql(field)
}

/// Convert a field to a diff.
fn field_to_diff(field: &Field, model: &Model, rules: NameRules) -> FieldDiff {
    // A `@db.*` native type overrides the scalar's default SQL type — e.g.
    // `String @db.Uuid` is a `uuid` column, not `TEXT`. Without this, every
    // `@db.Uuid` column diffs as TEXT-vs-uuid against the real database and
    // churns on every migration.
    let sql_type = if is_mysql_text(field, rules) {
        crate::column_types::MYSQL_TEXT.to_string()
    } else {
        column_type_display(&column_type(field)).to_string()
    };
    let nullable = field.is_optional();
    let is_primary_key = field.has_attribute("id");
    let is_auto_increment = is_auto_increment(field);
    let is_unique = unique_is_inline(field);

    let default = target_default_sql(field, rules);

    // Column name resolves `@map`; shared with the diff field-keying so an
    // added column is named identically to how it is matched.
    let column_name = field_column_name(field).to_string();

    // Extract enum name if this is an enum type
    let enum_name = match &field.field_type {
        FieldType::Enum(name) => Some(name.to_string()),
        _ => None,
    };

    let generated = model.generated(field);

    let vector = extract_vector_info(field);

    FieldDiff {
        name: field.name().to_string(),
        column_name,
        sql_type,
        nullable,
        default,
        is_primary_key,
        is_auto_increment,
        is_unique,
        vector,
        enum_name,
        generated,
    }
}

/// Extract vector column metadata from a `Vector`/`HalfVector` field.
///
/// Reads the scalar type plus the `@dim(N)`, `@vectorType(...)`,
/// `@metric(...)`, and `@index(...)` field attributes. The dimension comes
/// from `@dim` when present, falling back to the type parameter
/// (`Vector(1536)`). Returns `None` for non-vector fields and for vector
/// fields with no usable dimension. `SparseVector`/`Bit` have no
/// sqlite-vec equivalent and stay pgvector-only, so they yield `None`.
fn extract_vector_info(field: &Field) -> Option<VectorColumnInfo> {
    use prax_schema::ast::ScalarType;

    let FieldType::Scalar(scalar) = &field.field_type else {
        return None;
    };

    let (type_dim, default_element) = match scalar {
        ScalarType::Vector(dim) => (*dim, VectorElementType::Float4),
        ScalarType::HalfVector(dim) => (*dim, VectorElementType::Float2),
        _ => return None,
    };

    let dimensions = field
        .get_attribute("dim")
        .and_then(|attr| attr.first_arg())
        .and_then(|v| v.as_int())
        .and_then(|i| u32::try_from(i).ok())
        .or(type_dim)?;

    let element_type = field
        .get_attribute("vectorType")
        .and_then(|attr| attr.first_ident_arg())
        .map_or(default_element, parse_vector_element_type);

    let metric = field
        .get_attribute("metric")
        .and_then(|attr| attr.first_ident_arg())
        .map_or(VectorDistanceMetric::Cosine, parse_vector_metric);

    let index = field
        .get_attribute("index")
        .and_then(|attr| attr.first_ident_arg())
        .and_then(parse_vector_index_kind);

    Some(VectorColumnInfo {
        dimensions,
        element_type,
        metric,
        index,
    })
}

/// Parse a `@vectorType` value; unknown values fall back to float4 with a warning.
fn parse_vector_element_type(value: &str) -> VectorElementType {
    match value {
        "float2" => VectorElementType::Float2,
        "float4" => VectorElementType::Float4,
        "float8" => VectorElementType::Float8,
        "int1" => VectorElementType::Int1,
        "int2" => VectorElementType::Int2,
        "int4" => VectorElementType::Int4,
        other => {
            eprintln!(
                "Warning: invalid vector element type '{}' - using float4",
                other
            );
            VectorElementType::Float4
        }
    }
}

/// Parse a `@metric` value; unknown values fall back to cosine with a warning.
fn parse_vector_metric(value: &str) -> VectorDistanceMetric {
    match value {
        "cosine" => VectorDistanceMetric::Cosine,
        "l2" => VectorDistanceMetric::L2,
        "ip" | "inner" => VectorDistanceMetric::InnerProduct,
        other => {
            eprintln!("Warning: invalid vector metric '{}' - using cosine", other);
            VectorDistanceMetric::Cosine
        }
    }
}

/// Parse a `@index` value into a vector index kind; unknown values warn and
/// yield no index.
fn parse_vector_index_kind(value: &str) -> Option<VectorIndexKind> {
    match value {
        "hnsw" => Some(VectorIndexKind::Hnsw),
        other => {
            eprintln!(
                "Warning: invalid vector index '{}' (expected: hnsw) - skipping index",
                other
            );
            None
        }
    }
}

/// A field's database column type, as the differ compares and creates it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ColumnType {
    /// A type prax creates as this SQL (PostgreSQL spelling).
    Sql(String),
    /// A type prax cannot create or alter: a column read from the database
    /// whose type it has no mapping for (`interval`, `point`, a range,
    /// PostGIS `geometry`, ...), or a `@db.*` native type it does not know.
    /// Such a column is never added, altered or dropped.
    Unsupported(String),
}

/// `@db.*` attributes that modify a column rather than name its type.
const NATIVE_MODIFIERS: &[&str] = &["Charset", "Collation", "Identity", "ObjectId"];

/// A `@db.*` native type: its SQL and whether PostgreSQL has it.
struct NativeType {
    sql: String,
    postgres: bool,
}

/// The field's `@db.*` native type attribute: its name and SQL, or `Err`
/// with the name when prax does not know it. `None` when the field has none.
///
/// The SQL matches what the PostgreSQL introspection source produces for the
/// same column, so an unchanged `@db`-typed column diffs to nothing.
fn native_type(field: &Field) -> Option<(String, Result<NativeType, ()>)> {
    // `@db.Uuid` / `@db.VarChar(255)` parse as an attribute whose *name* is
    // the dotted form `db.Uuid` (the grammar folds the namespace into the
    // name). Modifiers such as `@db.Charset("utf8mb4")` are skipped.
    let attr = field.attributes.iter().find(|a| {
        a.name()
            .strip_prefix("db.")
            .is_some_and(|n| !NATIVE_MODIFIERS.iter().any(|m| m.eq_ignore_ascii_case(n)))
    })?;
    let type_name = attr.name().strip_prefix("db.")?.to_string();
    let arg_i = |i: usize| -> Option<i64> {
        attr.args.get(i).and_then(|a| match &a.value {
            prax_schema::ast::AttributeValue::Int(n) => Some(*n),
            _ => None,
        })
    };
    let with_len = |name: &str| match arg_i(0) {
        Some(len) => format!("{name}({len})"),
        None => name.to_string(),
    };
    let pg = |sql: String| {
        Ok(NativeType {
            sql,
            postgres: true,
        })
    };
    let other = |sql: String| {
        Ok(NativeType {
            sql,
            postgres: false,
        })
    };
    let is = |n: &str| type_name.eq_ignore_ascii_case(n);
    let native = if is("Uuid") {
        pg("UUID".into())
    } else if is("Text") {
        pg("TEXT".into())
    } else if is("VarChar") || is("VarChar2") {
        pg(with_len("VARCHAR"))
    } else if is("Char") {
        pg(with_len("CHAR"))
    } else if is("Boolean") || is("Bool") {
        pg("BOOLEAN".into())
    } else if is("SmallInt") {
        pg("SMALLINT".into())
    } else if is("Integer") || is("Int") {
        pg("INTEGER".into())
    } else if is("BigInt") {
        pg("BIGINT".into())
    } else if is("Real") {
        pg("REAL".into())
    } else if is("DoublePrecision") {
        pg("DOUBLE PRECISION".into())
    } else if is("Decimal") || is("Numeric") {
        pg(match (arg_i(0), arg_i(1)) {
            (Some(p), Some(s)) => format!("DECIMAL({p}, {s})"),
            (Some(p), None) => format!("DECIMAL({p})"),
            _ => "DECIMAL".to_string(),
        })
    } else if is("Json") {
        pg("JSON".into())
    } else if is("JsonB") {
        pg("JSONB".into())
    } else if is("Date") {
        pg("DATE".into())
    } else if is("Time") {
        pg(with_len("TIME"))
    } else if is("Timetz") {
        pg(format!("{} WITH TIME ZONE", with_len("TIME")))
    } else if is("Timestamp") {
        pg(with_len("TIMESTAMP"))
    } else if is("Timestamptz") {
        pg(format!("{} WITH TIME ZONE", with_len("TIMESTAMP")))
    } else if is("Bytea") {
        pg("BYTEA".into())
    } else if is("Inet") {
        pg("INET".into())
    } else if is("Cidr") {
        pg("CIDR".into())
    } else if is("MacAddr") {
        pg("MACADDR".into())
    } else if is("MacAddr8") {
        pg("MACADDR8".into())
    } else if is("Xml") {
        pg("XML".into())
    } else if is("Money") {
        pg("MONEY".into())
    } else if is("TsVector") {
        pg("TSVECTOR".into())
    } else if is("Citext") {
        pg("CITEXT".into())
    } else if is("Bit") {
        pg(with_len("BIT"))
    // MySQL and SQL Server types, which PostgreSQL does not have.
    } else if is("TinyText") {
        other("TINYTEXT".into())
    } else if is("MediumText") {
        other("MEDIUMTEXT".into())
    } else if is("LongText") {
        other("LONGTEXT".into())
    } else if is("TinyInt") {
        other("TINYINT".into())
    } else if is("MediumInt") {
        other("MEDIUMINT".into())
    } else if is("Year") {
        other("YEAR".into())
    } else if is("Binary") {
        other(with_len("BINARY"))
    } else if is("VarBinary") {
        other(with_len("VARBINARY"))
    } else if is("NVarChar") {
        other(match arg_i(0) {
            Some(len) => format!("NVARCHAR({len})"),
            None => "NVARCHAR(MAX)".to_string(),
        })
    } else if is("DateTime2") {
        other(with_len("DATETIME2"))
    } else {
        Err(())
    };
    Some((type_name, native))
}

/// The column type of a field: its `@db.*` native type, else its scalar
/// type's; a list (`String[]`) is an array of it (`TEXT[]`).
pub(crate) fn column_type(field: &Field) -> ColumnType {
    let base = match native_type(field) {
        Some((_, Ok(native))) => ColumnType::Sql(native.sql),
        Some((name, Err(()))) => ColumnType::Unsupported(name),
        None => match &field.field_type {
            FieldType::Unsupported(name) => ColumnType::Unsupported(name.to_string()),
            // A vector type's dimensions: `Vector @dim(1536)` is `vector(1536)`.
            FieldType::Scalar(scalar) if scalar.requires_vector_extension() => {
                let dim = scalar.dimension().or_else(|| {
                    field
                        .get_attribute("dim")
                        .and_then(|attr| attr.first_arg())
                        .and_then(|v| v.as_int())
                        .and_then(|i| u32::try_from(i).ok())
                });
                let scalar = prax_schema::ast::ScalarType::parse_with_param(scalar.as_str(), dim)
                    .unwrap_or_else(|| scalar.clone());
                ColumnType::Sql(field_type_to_sql(&FieldType::Scalar(scalar)))
            }
            other => ColumnType::Sql(field_type_to_sql(other)),
        },
    };
    match base {
        ColumnType::Sql(sql) if field.is_list() => ColumnType::Sql(format!("{sql}[]")),
        // Introspection reads an array of a type prax cannot map as
        // `Unsupported("interval[]")`: keep the list marker so
        // `String[] @db.Interval` compares equal to it.
        ColumnType::Unsupported(name) if field.is_list() => {
            ColumnType::Unsupported(format!("{name}[]"))
        }
        other => other,
    }
}

/// The SQL type of a field for display: its SQL, or the unsupported type's
/// name.
fn column_type_display(column: &ColumnType) -> &str {
    match column {
        ColumnType::Sql(s) | ColumnType::Unsupported(s) => s,
    }
}

/// Fail unless prax can create the column of `field` (of model `model`):
/// its type must be one prax knows and, for `backend`, one that backend has
/// (and, for `@db.Citext` on PostgreSQL, the `citext` extension must be
/// declared or installed).
///
/// Bundles what [`check_creatable`] needs for the differ's passes.
struct CreateChecks<'a> {
    backend: Option<SqlBackend>,
    extensions: &'a HashSet<String>,
}

impl CreateChecks<'_> {
    fn check(&self, model: &str, field: &Field) -> MigrateResult<()> {
        check_creatable(model, field, self.backend, self.extensions)
    }
}

fn check_creatable(
    model: &str,
    field: &Field,
    backend: Option<SqlBackend>,
    extensions: &HashSet<String>,
) -> MigrateResult<()> {
    let column = column_type(field);
    if let ColumnType::Unsupported(name) = &column {
        return Err(MigrationError::Schema(format!(
            "{model}.{}: prax cannot create a column of type `{name}`; use a supported \
             type, or create the column outside prax (an existing column of that type is \
             left as is)",
            field.name()
        )));
    }
    if backend == Some(SqlBackend::Postgres) {
        match native_type(field) {
            Some((name, Ok(native))) if !native.postgres => {
                return Err(MigrationError::Schema(format!(
                    "{model}.{}: `@db.{name}` ({}) is not a PostgreSQL type",
                    field.name(),
                    native.sql
                )));
            }
            Some((name, Ok(_)))
                if name.eq_ignore_ascii_case("Citext") && !extensions.contains("citext") =>
            {
                return Err(MigrationError::Schema(format!(
                    "{model}.{}: `@db.Citext` needs the citext extension; add `citext` to \
                     the datasource's `extensions`",
                    field.name()
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

fn field_type_to_sql(field_type: &prax_schema::ast::FieldType) -> String {
    use prax_schema::ast::{FieldType, ScalarType};

    match field_type {
        FieldType::Scalar(scalar) => match scalar {
            ScalarType::Int => "INTEGER".to_string(),
            ScalarType::BigInt => "BIGINT".to_string(),
            ScalarType::Float => "DOUBLE PRECISION".to_string(),
            ScalarType::Decimal => "DECIMAL".to_string(),
            ScalarType::String => "TEXT".to_string(),
            ScalarType::Boolean => "BOOLEAN".to_string(),
            ScalarType::DateTime => "TIMESTAMP WITH TIME ZONE".to_string(),
            ScalarType::Date => "DATE".to_string(),
            ScalarType::Time => "TIME".to_string(),
            ScalarType::Json => "JSONB".to_string(),
            ScalarType::Bytes => "BYTEA".to_string(),
            ScalarType::Uuid => "UUID".to_string(),
            // String-based ID types stored as TEXT
            ScalarType::Cuid | ScalarType::Cuid2 | ScalarType::NanoId | ScalarType::Ulid => {
                "TEXT".to_string()
            }
            // PostgreSQL vector extension types
            ScalarType::Vector(dim) => match dim {
                Some(d) => format!("vector({})", d),
                None => "vector".to_string(),
            },
            ScalarType::HalfVector(dim) => match dim {
                Some(d) => format!("halfvec({})", d),
                None => "halfvec".to_string(),
            },
            ScalarType::SparseVector(dim) => match dim {
                Some(d) => format!("sparsevec({})", d),
                None => "sparsevec".to_string(),
            },
            ScalarType::Bit(dim) => match dim {
                Some(d) => format!("bit({})", d),
                None => "bit".to_string(),
            },
        },
        FieldType::Model(name) => name.to_string(),
        FieldType::Enum(_name) => "TEXT".to_string(), // Dialects override via enum_name field
        FieldType::Composite(name) => name.to_string(),
        FieldType::Unsupported(name) => name.to_string(),
    }
}

/// The database column a field maps to: its `@map("...")` argument when
/// present, otherwise the field name itself.
///
/// Field identity in a diff is the *column* name, not the Rust field name.
/// An introspected source schema names its fields after the real database
/// columns (snake_case), while a hand-written target may use a different
/// field name pinned to that column via `@map` (e.g. `familyId`
/// `@map("family_id")`). Keying the field comparison on the field name would
/// see `family_id` and `familyId` as unrelated — proposing a drop and an add
/// for a column that never changed. Keying on the mapped column name is what
/// makes a database that already matches its schema diff to empty.
///
/// Mirrors [`index_column_name`], which already resolves `@map` for
/// `@@index`/`@@unique` column references.
pub(crate) fn field_column_name(field: &Field) -> &str {
    field
        .get_attribute("map")
        .and_then(|a| a.first_arg())
        .and_then(|v| v.as_string())
        .unwrap_or_else(|| field.name())
}

/// Diff two models and return alterations if any.
///
/// `source_schema`/`target_schema` are the schemas each model belongs to.
/// Foreign keys must be resolved against their *own* schema: a source model
/// synthesized from introspection names its relation target by the
/// PascalCased table name (`Users`), which only resolves in the source
/// schema — resolving it against the target (where the model is `User
/// @@map("users")`) would fail, mis-name the referenced table, and churn
/// every foreign key.
fn diff_models(
    source: &Model,
    target: &Model,
    source_schema: &Schema,
    target_schema: &Schema,
    checks: &CreateChecks<'_>,
    canonical: &CanonicalForms,
    warnings: &mut Vec<String>,
) -> MigrateResult<Option<ModelAlterDiff>> {
    // Fields are keyed by their mapped *column* name (respecting `@map`), not
    // the Rust field name, so a `@map`'d field and its introspected
    // column-named counterpart are recognized as the same column rather than a
    // drop+add pair. See [`field_column_name`].
    let source_fields: HashMap<&str, &Field> = source
        .fields
        .values()
        .filter(|f| !f.is_relation())
        .map(|f| (field_column_name(f), f))
        .collect();

    let target_fields: HashMap<&str, &Field> = target
        .fields
        .values()
        .filter(|f| !f.is_relation())
        .map(|f| (field_column_name(f), f))
        .collect();

    let mut add_fields = Vec::new();
    let mut drop_fields = Vec::new();
    let mut alter_fields = Vec::new();

    // Each side's columns in its model's order (never a map's: the
    // migration must come out the same every run).
    fn ordered(model: &Model) -> Vec<(&str, &Field)> {
        model
            .fields
            .values()
            .filter(|f| !f.is_relation())
            .map(|f| (field_column_name(f), f))
            .collect()
    }
    let ordered_source = ordered(source);
    let ordered_target = ordered(target);

    // Find fields to add
    for (name, field) in &ordered_target {
        if !source_fields.contains_key(name) {
            checks.check(target.name(), field)?;
            add_fields.push(field_to_diff(
                field,
                target,
                NameRules::of(target_schema, checks.backend),
            ));
        }
    }

    // Find fields to drop. A column of a type prax cannot manage is never
    // dropped: the schema cannot declare it to keep it.
    for (name, field) in &ordered_source {
        if !target_fields.contains_key(name)
            && !matches!(column_type(field), ColumnType::Unsupported(_))
        {
            drop_fields.push((*name).to_string());
        }
    }
    // A generated column can read any other: it goes first, and comes last.
    add_fields.sort_by_key(|f| f.generated.is_some());
    let is_generated = |name: &String| {
        let field = source_fields.get(name.as_str());
        field.is_some_and(|f| source.generated(f).is_some())
    };
    drop_fields.sort_by_key(|name| !is_generated(name));
    // Nor does introspection say what a MySQL or SQL Server one is, but that
    // it cannot state it again. MySQL's may read those before it.
    if matches!(
        NameRules::of(target_schema, checks.backend),
        NameRules::MySql | NameRules::Mssql
    ) {
        let is_computed = |name: &String| {
            let field = source_fields.get(name.as_str());
            field.is_some_and(|f| is_generated(name) || crate::column_types::is_computed(f))
        };
        let (mut computed, plain): (Vec<_>, Vec<_>) =
            drop_fields.into_iter().partition(is_computed);
        computed.reverse();
        drop_fields = computed.into_iter().chain(plain).collect();
    }

    // Find fields to alter
    for (name, target_field) in &ordered_target {
        if let Some(source_field) = source_fields.get(name)
            && let Some(alter) = diff_fields(
                target.table_name(),
                (source_field, source_schema),
                (target_field, target_schema),
                NameRules::of(target_schema, checks.backend),
                canonical,
                warnings,
            )
        {
            alter_fields.push(alter);
        }
    }

    // What generates a column (PostgreSQL). One the database has as
    // another, or that reads a column whose type changes, is recreated.
    let mut recreate_fields = Vec::new();
    let mut drop_expressions = Vec::new();
    if names_are_truncated(target_schema)
        && checks.backend.is_none_or(|b| b == SqlBackend::Postgres)
    {
        let retyped: HashSet<&str> = alter_fields
            .iter()
            .filter(|f| f.new_type.is_some())
            .map(|f| f.column_name.as_str())
            .collect();
        for (name, target_field) in &ordered_target {
            let Some(source_field) = source_fields.get(name) else {
                continue;
            };
            // Reported, and left as it is.
            if [source_field, target_field]
                .iter()
                .any(|f| matches!(column_type(f), ColumnType::Unsupported(_)))
            {
                continue;
            }
            let have = source.generated(source_field);
            let Some(want) = target.generated(target_field) else {
                if have.is_some() {
                    drop_expressions.push((*name).to_string());
                }
                continue;
            };
            let kept = canonical.generated_of(target.table_name(), name, &want.expression);
            let is_unchanged = have.as_ref().is_some_and(|have| {
                (have.expression == want.expression || kept == Some(have.expression.as_str()))
                    // A virtual one is stored, before PostgreSQL 18.
                    && (have.stored || !want.stored)
                    && !retyped.contains(name)
            });
            let reads = |column: &&str| {
                let column = HashSet::from([*column]);
                (have.as_ref()).is_some_and(|have| mentions(&have.expression, &column))
            };
            let mut only_for = Vec::new();
            if is_unchanged {
                let read = retyped.iter().copied().filter(reads);
                only_for.extend(read.map(str::to_string));
                only_for.sort();
                if only_for.is_empty() {
                    continue;
                }
            }
            // Its own constraint is in `indexes`.
            let column = |field: &Field, model: &Model| FieldDiff {
                is_unique: false,
                ..field_to_diff(field, model, NameRules::of(target_schema, checks.backend))
            };
            recreate_fields.push(FieldRecreate {
                old: column(source_field, source),
                new: column(target_field, target),
                only_for,
                indexes: Vec::new(),
                checks: Vec::new(),
            });
        }
        let recreated: HashSet<&str> = recreate_fields
            .iter()
            .map(|f| f.new.column_name.as_str())
            .collect();
        alter_fields.retain(|f| !recreated.contains(f.column_name.as_str()));
    }

    // Diff model-level indexes (@@index / @@unique), paired one to one (see
    // [`pair_indexes`]); adds, drops and changes come out sorted by name so
    // the generated SQL (and its checksum) is deterministic.
    // An index covering a column of a type prax cannot manage is managed
    // on neither side, as the column is not: introspection leaves the
    // database's out, and the schema's is reported, not created.
    let renamed_values = renamed_enum_values(source_schema, target_schema);
    let retyped: HashSet<&str> = alter_fields
        .iter()
        .filter(|f| f.old_type != f.new_type)
        .map(|f| f.column_name.as_str())
        .collect();
    let mut source_indexes = extract_renamed_index_diffs(source, source_schema, &renamed_values)?;
    for index in &mut source_indexes {
        for key in index.expressions.iter_mut().flatten() {
            key.retyped = uses_column(&key.expr, &retyped);
        }
        if let Some(condition) = &mut index.condition {
            condition.retyped = match (&condition.expr, &index.predicate) {
                (Some(expr), _) => uses_column(expr, &retyped),
                (None, Some(sql)) => mentions(sql, &retyped),
                (None, None) => false,
            };
        }
    }
    names_as_kept(&mut source_indexes, source_schema);
    source_indexes.retain(|i| unmanaged_index_column(source, i).is_none());
    // An index the database has that a schema cannot declare (see
    // [`IndexDiff::unmanaged`]) is left alone, and a schema index of its
    // name is taken to be it: comparing would misread it.
    let unmanaged: HashSet<String> = source_indexes
        .iter()
        .filter(|i| i.unmanaged)
        .map(|i| i.name.clone())
        .collect();
    source_indexes.retain(|i| !i.unmanaged);
    if !recreate_fields.is_empty() {
        let mut names: Vec<&String> = unmanaged.iter().collect();
        names.sort();
        for name in names {
            warnings.push(format!(
                "index \"{name}\" on \"{}\" cannot be declared in a schema: if it is on a \
                 generated column that is rebuilt ({}), it is dropped with it (create it again by \
                 hand)",
                target.table_name(),
                column_list(&recreate_fields)
            ));
        }
    }
    let declared_unmanaged = |i: &IndexDiff, warnings: &mut Vec<String>| {
        if !unmanaged.contains(&i.name) {
            return false;
        }
        warnings.push(declared_unmanaged_warning(&i.name, target.table_name()));
        true
    };
    // A schema's `@@unique` that fits a constraint is created as one, as
    // CREATE TABLE creates it (the database's form is read, not assumed).
    let mut target_indexes = extract_index_diffs(target, target_schema)?;
    names_as_kept(&mut target_indexes, target_schema);
    let mut target_indexes: Vec<IndexDiff> = target_indexes
        .into_iter()
        .map(|i| {
            if i.fits_a_constraint() {
                i.as_constraint()
            } else {
                i
            }
        })
        .collect();
    target_indexes.retain(|i| match unmanaged_index_column(target, i) {
        None => true,
        // Reported as the database's.
        Some(_) if unmanaged.contains(&i.name) => false,
        Some((column, sql_type)) => {
            warnings.push(format!(
                "index \"{}\" on \"{}\" covers column \"{column}\" of type `{sql_type}`, \
                 which prax cannot manage: the index is not created or changed (create it by \
                 hand, in a migration of its own)",
                i.name,
                target.table_name(),
            ));
            false
        }
    });

    // A field-level `@unique` is an index too (a UNIQUE constraint): a
    // `@@unique([email])` in the schema is the database's `email @unique`
    // (introspection reads a single-column unique index as one), and adding
    // or removing `@unique` on an existing column changes the table. A
    // column added or dropped here carries its own (inline) constraint.
    let added: Vec<String> = add_fields
        .iter()
        .filter(|f| f.is_unique)
        .map(|f| f.column_name.clone())
        .collect();
    // SQLite and SQL Server do not drop a column's with the column: it is
    // dropped first.
    let with_column: &[String] = match NameRules::of(target_schema, checks.backend) {
        NameRules::Sqlite | NameRules::Mssql => &[],
        _ => &drop_fields,
    };
    source_indexes.extend(field_unique_indexes(source, with_column));
    target_indexes.extend(field_unique_indexes(target, &added));
    target_indexes.retain(|i| !declared_unmanaged(i, warnings));

    let (add_indexes, mut drop_indexes, mut change_indexes, mut rename_indexes) =
        pair_indexes(&source_indexes, &target_indexes, canonical);
    // One the schema has no words for, with the names its fields have, is
    // not one it leaves out.
    drop_indexes.retain(|index| {
        let columns = index.key_columns();
        let kept = columns
            .iter()
            .all(|c| target_fields.contains_key(c.as_str()))
            && index.expressions.iter().flatten().any(|key| {
                !key.retyped
                    && matches!(
                        key_declaration(&key.expr, target, target_schema),
                        Some(Err(Misread))
                    )
            });
        if kept {
            warnings.push(format!(
                "index \"{}\" on \"{}\" is left as it is: with the names the fields of model {} \
                 have, its key would mean something else",
                index.name,
                target.table_name(),
                target.name()
            ));
        }
        !kept
    });
    // SQLite does not report a UNIQUE constraint's own name, so it cannot
    // differ from the schema's.
    rename_indexes.retain(|r| !is_sqlite_constraint(&r.old));
    // A dropped column's own is checked once it is known to be dropped
    // ([`check_sqlite_column_drops`]).
    let drops = drop_indexes
        .iter()
        .filter(|i| !of_dropped_column(i, &drop_fields));
    check_no_sqlite_constraint_changes(drops, &change_indexes)?;
    for field in &mut recreate_fields {
        let column = field.new.column_name.as_str();
        let uses = |index: &IndexDiff| {
            index.key_columns().iter().any(|c| c == column)
                || (index.predicate.as_deref())
                    .is_some_and(|sql| mentions(sql, &HashSet::from([column])))
        };
        // Dropped with the column, so created under its new name.
        let (rebuilt, renamed) = std::mem::take(&mut rename_indexes)
            .into_iter()
            .partition(|r| uses(&r.old));
        change_indexes.extend::<Vec<_>>(rebuilt);
        rename_indexes = renamed;
        field.indexes = source_indexes
            .iter()
            .filter(|i| uses(i))
            .filter(|i| !drop_indexes.iter().any(|d| d.name == i.name))
            .filter(|i| !change_indexes.iter().any(|c| c.old.name == i.name))
            .cloned()
            .collect();
    }
    // On two of them: created once.
    let mut seen = HashSet::new();
    for field in &mut recreate_fields {
        field.indexes.retain(|i| seen.insert(i.name.clone()));
        let same = |index: &IndexDiff| IndexChange {
            old: index.clone(),
            new: index.clone(),
        };
        let rebuilt: Vec<IndexChange> = field.indexes.iter().map(same).collect();
        check_no_foreign_key_depends(&rebuilt, source_schema)?;
    }
    check_no_foreign_key_depends(&change_indexes, source_schema)?;

    // Diff foreign keys on their whole definition (see
    // [`pair_foreign_keys`]). Each side resolves against its own schema so
    // the introspected source's PascalCase relation targets (`Users`)
    // resolve there, while the target's (`User`) resolve in the target.
    let source_fks = extract_foreign_keys(source, source_schema);
    let target_fks = extract_foreign_keys(target, target_schema);
    let mysql = checks.backend == Some(SqlBackend::MySql)
        || target_schema
            .datasource
            .as_ref()
            .is_some_and(|d| d.provider.is_mysql());
    let postgres = names_are_truncated(target_schema)
        && checks.backend.is_none_or(|b| b == SqlBackend::Postgres);
    let (add_foreign_keys, drop_foreign_keys, rename_foreign_keys, alter_foreign_keys) =
        pair_foreign_keys(&source_fks, &target_fks, mysql, postgres);

    for field in &recreate_fields {
        let column = &field.new.column_name;
        let key = source_fks.iter().find(|fk| fk.columns.contains(column));
        let key = key.map(|fk| format!("foreign key \"{}\"", fk.constraint_name));
        let is_primary = primary_key_columns(source).contains(column);
        if let Some(key) = key.or_else(|| is_primary.then(|| "the primary key".to_string())) {
            return Err(MigrationError::InvalidMigration(format!(
                "what generates column \"{column}\" of \"{}\" changes, but {key} is on it, so it \
                 cannot be dropped and added again: write this migration by hand",
                target.table_name()
            )));
        }
    }

    // The primary key: its columns (in any order), and on PostgreSQL its
    // name, as the database keeps it.
    let primary_key_of = |model: &Model| {
        let columns = primary_key_columns(model);
        (!columns.is_empty()).then(|| PrimaryKeyDiff {
            name: pg_identifier(&primary_key_name(model)),
            columns,
        })
    };
    let (old_key, new_key) = (primary_key_of(source), primary_key_of(target));
    let key_columns = |key: &Option<PrimaryKeyDiff>| {
        key.as_ref().map(|k| {
            let mut columns = k.columns.clone();
            columns.sort();
            columns
        })
    };
    let renamed =
        postgres && matches!((&old_key, &new_key), (Some(old), Some(new)) if old.name != new.name);
    let primary_key =
        (key_columns(&old_key) != key_columns(&new_key) || renamed).then_some(PrimaryKeyChange {
            old: old_key,
            new: new_key,
        });

    let mut source_checks = declared_checks(source, source_schema, &Unread::default())?;
    for check in &mut source_checks.checks {
        check.condition =
            with_renamed_values(&check.condition, source, source_schema, &renamed_values);
    }
    let kept = keep_unsayable_checks(
        &mut source_checks,
        &retyped,
        (target, target_schema),
        warnings,
    )?;
    let mut unread = Unread {
        checks: source_checks.unmanaged.clone(),
        canonical: Some(canonical),
    };
    unread
        .checks
        .extend(kept.into_iter().map(|name| (name, String::new())));
    let target_checks = declared_checks(target, target_schema, &unread)?;
    let unread_checks = source_checks.unmanaged.clone();
    let known_checks = source_checks.checks.clone();
    let (mut add_checks, mut drop_checks, mut rename_checks) = pair_checks(
        source_checks,
        target_checks,
        &retyped,
        target.table_name(),
        warnings,
    );

    let mut seen = HashSet::new();
    for field in &mut recreate_fields {
        let column = HashSet::from([field.new.column_name.as_str()]);
        for (name, sql) in &unread_checks {
            if mentions(sql, &column) {
                warnings.push(format!(
                    "check constraint \"{name}\" on \"{}\" cannot be declared in a schema: it is \
                     dropped with generated column \"{}\", which is rebuilt (add it again by hand)",
                    target.table_name(),
                    field.new.column_name
                ));
            }
        }
        let (rebuilt, renamed): (Vec<_>, Vec<_>) = std::mem::take(&mut rename_checks)
            .into_iter()
            .partition(|r| uses_column(&r.old.condition, &column));
        rename_checks = renamed;
        for change in rebuilt {
            drop_checks.push(change.old);
            add_checks.push(change.new);
        }
        field.checks = known_checks
            .iter()
            .filter(|c| uses_column(&c.condition, &column))
            .filter(|c| !drop_checks.iter().any(|d| d.name == c.name))
            .filter(|c| seen.insert(c.name.clone()))
            .cloned()
            .collect();
    }

    let comments = crate::comments::changes(source, target);

    if add_fields.is_empty()
        && recreate_fields.is_empty()
        && drop_expressions.is_empty()
        && add_checks.is_empty()
        && drop_checks.is_empty()
        && rename_checks.is_empty()
        && comments.is_empty()
        && drop_fields.is_empty()
        && alter_fields.is_empty()
        && add_indexes.is_empty()
        && drop_indexes.is_empty()
        && change_indexes.is_empty()
        && rename_indexes.is_empty()
        && add_foreign_keys.is_empty()
        && drop_foreign_keys.is_empty()
        && rename_foreign_keys.is_empty()
        && alter_foreign_keys.is_empty()
        && primary_key.is_none()
    {
        Ok(None)
    } else {
        Ok(Some(ModelAlterDiff {
            name: target.name().to_string(),
            table_name: target.table_name().to_string(),
            add_fields,
            drop_fields,
            alter_fields,
            recreate_fields,
            drop_expressions,
            add_indexes,
            drop_indexes,
            change_indexes,
            rename_indexes,
            add_foreign_keys,
            drop_foreign_keys,
            rename_foreign_keys,
            alter_foreign_keys,
            primary_key,
            add_checks,
            drop_checks,
            rename_checks,
            comments,
        }))
    }
}

/// The names of the columns of `fields`: `"a", "b"`.
fn column_list(fields: &[FieldRecreate]) -> String {
    let names = fields.iter().map(|f| format!("\"{}\"", f.new.column_name));
    names.collect::<Vec<_>>().join(", ")
}

/// A referential action as the database applies it: an unspecified one is
/// `NO ACTION`, the default of every dialect; on MySQL (InnoDB) `RESTRICT`
/// is `NO ACTION` too.
fn effective_action(action: Option<&str>, mysql: bool) -> String {
    let action = action.unwrap_or("NO ACTION").trim().to_ascii_uppercase();
    if mysql && action == "RESTRICT" {
        "NO ACTION".to_string()
    } else {
        action
    }
}

/// Whether foreign keys `a` and `b` have the same definition: columns,
/// referenced table and columns (in order), actions (see
/// [`effective_action`]), and on PostgreSQL (`deferrable`) when they are
/// checked ([`Deferrability`]). Their names are not compared.
fn foreign_key_matches(
    a: &ForeignKeyDiff,
    b: &ForeignKeyDiff,
    mysql: bool,
    deferrable: bool,
) -> bool {
    (!deferrable || a.deferrability == b.deferrability)
        && a.columns == b.columns
        && a.referenced_table == b.referenced_table
        && a.referenced_columns == b.referenced_columns
        && effective_action(a.on_delete.as_deref(), mysql)
            == effective_action(b.on_delete.as_deref(), mysql)
        && effective_action(a.on_update.as_deref(), mysql)
            == effective_action(b.on_update.as_deref(), mysql)
}

/// Pair the database's foreign keys (`source`) with the schema's
/// (`target`), one to one, on their whole definition
/// ([`foreign_key_matches`]):
///
/// 1. the same definition and name: nothing to do;
/// 2. the same definition under another name: renamed to the schema's name
///    (derived or explicit: a database built from raw SQL names its foreign
///    keys `<table>_<column>_fkey`);
/// 3. on PostgreSQL (`deferrable`), the same name and definition but for
///    its deferrability: altered in place (`ALTER CONSTRAINT`);
/// 4. the rest: the database's are dropped and the schema's added, so a
///    foreign key whose definition changes (an action, the referenced
///    table or columns) is dropped and added again, under its name.
///
/// Returns `(add, drop, rename, alter)`, each sorted by name.
#[allow(clippy::type_complexity)]
fn pair_foreign_keys(
    source: &[ForeignKeyDiff],
    target: &[ForeignKeyDiff],
    mysql: bool,
    deferrable: bool,
) -> (
    Vec<ForeignKeyDiff>,
    Vec<ForeignKeyDiff>,
    Vec<ForeignKeyRename>,
    Vec<ForeignKeyRename>,
) {
    let mut sources: Vec<Option<&ForeignKeyDiff>> = {
        let mut v: Vec<&ForeignKeyDiff> = source.iter().collect();
        v.sort_by(|a, b| a.constraint_name.cmp(&b.constraint_name));
        v.into_iter().map(Some).collect()
    };
    let mut targets: Vec<Option<&ForeignKeyDiff>> = {
        let mut v: Vec<&ForeignKeyDiff> = target.iter().collect();
        v.sort_by(|a, b| a.constraint_name.cmp(&b.constraint_name));
        v.into_iter().map(Some).collect()
    };
    let mut renames = Vec::new();
    for same_name in [true, false] {
        for slot in &mut targets {
            let Some(target) = *slot else {
                continue;
            };
            let found = sources.iter_mut().find(|s| {
                s.is_some_and(|source| {
                    (!same_name || source.constraint_name == target.constraint_name)
                        && foreign_key_matches(source, target, mysql, deferrable)
                })
            });
            if let Some(source_slot) = found
                && let Some(source) = source_slot.take()
            {
                if source.constraint_name != target.constraint_name {
                    renames.push(ForeignKeyRename {
                        old: source.clone(),
                        new: target.clone(),
                    });
                }
                *slot = None;
            }
        }
    }
    let mut alters = Vec::new();
    if deferrable {
        for slot in &mut targets {
            let Some(target) = *slot else {
                continue;
            };
            let found = sources.iter_mut().find(|s| {
                s.is_some_and(|source| {
                    source.constraint_name == target.constraint_name
                        && foreign_key_matches(source, target, mysql, false)
                })
            });
            if let Some(source_slot) = found
                && let Some(source) = source_slot.take()
            {
                alters.push(ForeignKeyRename {
                    old: source.clone(),
                    new: target.clone(),
                });
                *slot = None;
            }
        }
    }
    let adds: Vec<ForeignKeyDiff> = targets.into_iter().flatten().cloned().collect();
    let drops: Vec<ForeignKeyDiff> = sources.into_iter().flatten().cloned().collect();
    renames.sort_by(|a, b| a.new.constraint_name.cmp(&b.new.constraint_name));
    (adds, drops, renames, alters)
}

/// `view` as far as its indexes go, as a model.
fn view_model(view: &View) -> Model {
    let mut model = Model::new(view.name.clone(), view.span);
    model.fields = view.fields.clone();
    model.attributes = view
        .attributes
        .iter()
        .filter(|a| a.is("map") || a.is("index") || a.is("unique"))
        .cloned()
        .collect();
    model
}

/// The warning about a declared index `name` of `relation` whose database
/// index no schema can declare.
fn declared_unmanaged_warning(name: &str, relation: &str) -> String {
    format!(
        "index \"{name}\" on \"{relation}\" is declared, but the database's has a definition a \
         prax schema cannot express, so the two are not compared: the index is left as it is"
    )
}

/// A materialized view's indexes: its `@@index` and `@@unique`, read as a
/// model's (named, and their fields mapped to columns, the same way). None
/// is a constraint's: a materialized view has no constraints, so its
/// indexes are only ever created and dropped as indexes.
fn view_indexes(
    view: &View,
    schema: &Schema,
    renamed: &RenamedValues,
) -> MigrateResult<Vec<IndexDiff>> {
    let model = view_model(view);
    let mut indexes =
        extract_renamed_index_diffs(&model, schema, renamed).map_err(|e| match e {
            MigrationError::InvalidMigration(message) => {
                MigrationError::InvalidMigration(message.replace(
                    &format!(" on model {}", view.name()),
                    &format!(" on view {}", view.name()),
                ))
            }
            other => other,
        })?;
    for index in &mut indexes {
        index.constraint = false;
    }
    Ok(indexes)
}

/// Convert a view to a diff for creation.
fn view_to_diff(view: &View, schema: &Schema) -> Option<ViewDiff> {
    // Views require a SQL definition (inline @@sql or top-level @@sql) to be migrated
    let sql_query = view.resolved_sql(schema)?.to_string();

    let fields: Vec<ViewFieldDiff> = view
        .fields
        .values()
        .map(|field| {
            let column_name = field
                .get_attribute("map")
                .and_then(|attr| attr.first_arg())
                .and_then(|v| v.as_string())
                .unwrap_or_else(|| field.name())
                .to_string();

            ViewFieldDiff {
                name: field.name().to_string(),
                column_name,
                sql_type: field_type_to_sql(&field.field_type),
                nullable: field.is_optional(),
            }
        })
        .collect();

    Some(ViewDiff {
        name: view.name().to_string(),
        view_name: view.view_name().to_string(),
        sql_query,
        is_materialized: view.is_materialized(),
        refresh_interval: view.refresh_interval().map(|s| s.to_string()),
        fields,
        ..Default::default()
    })
}

/// `sql_type` in one form per type, for comparing a source column's type
/// with a target's: spellings of the same type (`NUMERIC` / `DECIMAL`,
/// `DECIMAL(p)` / `DECIMAL(p, 0)`, `CHAR` / `CHAR(1)`, a time or timestamp
/// with the default precision 6 written or not) compare equal.
fn canonical_sql_type(sql_type: &str) -> String {
    // An array is its element's canonical type plus `[]`.
    if let Some(element) = sql_type.trim().strip_suffix("[]") {
        return format!("{}[]", canonical_sql_type(element));
    }
    // A quoted type name (an enum) is exact.
    if sql_type.trim().starts_with('"') {
        return sql_type.trim().to_string();
    }
    let upper = sql_type
        .trim()
        .to_ascii_uppercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    // `NAME(args) rest` as (NAME, args, rest).
    let (name, args, rest) = match upper.split_once('(') {
        Some((name, tail)) => match tail.split_once(')') {
            Some((args, rest)) => (
                name.trim().to_string(),
                Some(
                    args.split(',')
                        .map(|a| a.trim().to_string())
                        .collect::<Vec<_>>(),
                ),
                rest.trim().to_string(),
            ),
            None => return upper,
        },
        None => (upper.clone(), None, String::new()),
    };
    let (name, rest) = match name.as_str() {
        "NUMERIC" => ("DECIMAL".to_string(), rest),
        "TIMESTAMPTZ" => ("TIMESTAMP".to_string(), "WITH TIME ZONE".to_string()),
        "TIMETZ" => ("TIME".to_string(), "WITH TIME ZONE".to_string()),
        "CHARACTER" | "BPCHAR" => ("CHAR".to_string(), rest),
        "CHARACTER VARYING" => ("VARCHAR".to_string(), rest),
        _ => (name, rest),
    };
    let args = match (name.as_str(), args) {
        ("DECIMAL", Some(a)) if a.len() == 1 => Some(vec![a[0].clone(), "0".to_string()]),
        ("CHAR", None) => Some(vec!["1".to_string()]),
        ("TIME" | "TIMESTAMP", Some(a)) if a == ["6"] => None,
        (_, a) => a,
    };
    let mut out = name;
    if let Some(args) = args {
        out.push('(');
        out.push_str(&args.join(", "));
        out.push(')');
    }
    if !rest.is_empty() {
        out.push(' ');
        out.push_str(&rest);
    }
    out
}

/// The source's default as compared with `target`'s: a sequence default
/// on the database side is the target's auto-increment (a serial column),
/// not a default to drop.
fn comparable_source_default(source: &Field, target: &Field) -> Option<String> {
    field_default_sql(source)
        .filter(|d| !(is_auto_increment(target) && d.trim_start().starts_with("nextval(")))
}

/// The default `target` renders when PostgreSQL prints its default as
/// `pg`: `pg` read back the way introspection reads a database default,
/// so the two compare canonical form to canonical form.
fn reparsed_default(target: &Field, pg: &str) -> Option<String> {
    use prax_schema::ast::{Attribute, AttributeArg, Ident, Span};
    let value = crate::introspect::parse_postgres_default(pg)?;
    let span = Span::new(0, 0);
    let mut field = target.clone();
    field.attributes.retain(|a| a.name() != "default");
    field.attributes.push(Attribute::new(
        Ident::new("default", span),
        vec![AttributeArg::positional(value, span)],
        span,
    ));
    field_default_sql(&field)
}

/// Each partial index predicate of `target` that differs, as written, from
/// the one `source` (the database) has on an index of the same shape.
fn predicate_requests(
    table: &str,
    source: &[IndexDiff],
    target: Vec<IndexDiff>,
) -> Vec<CanonicalRequest> {
    let mut requests = Vec::new();
    for index in target {
        let Some(predicate) = index.predicate.clone() else {
            continue;
        };
        let unchanged = source.iter().any(|s| {
            s.unique == index.unique
                && s.has_keys_of(&index)
                && (s.predicate.as_ref() == Some(&predicate) || same_index_condition(s, &index))
        });
        if !unchanged {
            requests.push(CanonicalRequest {
                kind: CanonicalKind::Predicate {
                    table: table.to_string(),
                },
                expression: predicate,
            });
        }
    }
    requests
}

/// Each condition the target checks on a table with a constraint that no
/// schema can declare: it may be that one.
fn check_requests(
    source: &Schema,
    target: &Schema,
    source_models: &HashMap<&str, &Model>,
) -> Vec<CanonicalRequest> {
    let mut requests = Vec::new();
    for model in target.models.values() {
        let table = model.table_name();
        let Some(source_model) = source_models.get(table) else {
            continue;
        };
        let checks = |model, schema| declared_checks(model, schema, &Unread::default());
        let (Ok(have), Ok(wanted)) = (checks(source_model, source), checks(model, target)) else {
            continue;
        };
        if have.unmanaged.is_empty() {
            continue;
        }
        for check in wanted.checks {
            let known = |c: &CheckDiff| normalized(&c.condition) == normalized(&check.condition);
            if have.checks.iter().any(known) {
                continue;
            }
            if let Ok(expression) = SqlBackend::Postgres.render_condition(&check.condition) {
                requests.push(CanonicalRequest {
                    kind: CanonicalKind::Predicate {
                        table: table.to_string(),
                    },
                    expression,
                });
            }
        }
    }
    requests
}

/// See [`crate::canonical_requests`].
pub(crate) fn canonical_requests(source: &Schema, target: &Schema) -> Vec<CanonicalRequest> {
    let source_models: HashMap<&str, &Model> = source
        .models
        .values()
        .map(|m| (m.table_name(), m))
        .collect();
    let renamed = renamed_enum_values(source, target);
    let mut requests = Vec::new();
    let mut targets: Vec<&Model> = target.models.values().collect();
    targets.sort_by_key(|m| m.table_name());
    for target_model in targets {
        let Some(source_model) = source_models.get(target_model.table_name()) else {
            continue;
        };
        let table = target_model.table_name();
        for target_field in target_model.fields.values().filter(|f| !f.is_relation()) {
            let column = field_column_name(target_field);
            let Some(source_field) = source_model
                .fields
                .values()
                .find(|f| !f.is_relation() && field_column_name(f) == column)
            else {
                continue;
            };
            if let Some(want) = target_model.generated(target_field) {
                let have = source_model.generated(source_field);
                if have.is_some_and(|have| have.expression != want.expression)
                    && let ColumnType::Sql(sql_type) = column_type(target_field)
                {
                    requests.push(CanonicalRequest {
                        kind: CanonicalKind::Generated {
                            table: table.to_string(),
                            column: column.to_string(),
                            sql_type,
                        },
                        expression: want.expression,
                    });
                }
                continue;
            }
            if is_auto_increment(target_field) {
                continue;
            }
            let (Some(target_default), Some(source_default)) = (
                field_default_sql(target_field),
                comparable_source_default(source_field, target_field),
            ) else {
                continue;
            };
            if canonical_default(&target_default) == canonical_default(&source_default) {
                continue;
            }
            let sql_type = match enum_column_type(target_field, target)
                .unwrap_or_else(|| column_type(target_field))
            {
                ColumnType::Sql(sql) => sql,
                ColumnType::Unsupported(_) => continue,
            };
            requests.push(CanonicalRequest {
                kind: CanonicalKind::Default {
                    table: table.to_string(),
                    column: column.to_string(),
                    sql_type,
                },
                expression: target_default,
            });
        }
        let source_indexes =
            extract_renamed_index_diffs(source_model, source, &renamed).unwrap_or_default();
        let target_indexes = extract_index_diffs(target_model, target).unwrap_or_default();
        requests.extend(predicate_requests(table, &source_indexes, target_indexes));
    }
    let mut views: Vec<&View> = target.views.values().collect();
    views.sort_by_key(|v| v.view_name());
    for view in &views {
        let name = view.view_name();
        let existing = source.views.values().find(|v| v.view_name() == name);
        if let Some(existing) = existing.filter(|v| v.is_materialized() && view.is_materialized()) {
            let source_indexes = view_indexes(existing, source, &renamed).unwrap_or_default();
            let target_indexes =
                view_indexes(view, target, &RenamedValues::new()).unwrap_or_default();
            requests.extend(predicate_requests(name, &source_indexes, target_indexes));
        }
    }
    requests.extend(check_requests(source, target, &source_models));
    // The SQL of every view the target declares: an existing one is
    // compared on PostgreSQL's definitions even when its SQL is the
    // database's as written (a `SELECT *` expands to the columns its table
    // has now), and every one's columns with its declared fields.
    for view in views.into_iter().filter(|v| !v.declares_timescale()) {
        let Some(sql) = view.resolved_sql(target) else {
            continue;
        };
        requests.push(CanonicalRequest {
            kind: CanonicalKind::View {
                view: view.view_name().to_string(),
            },
            expression: sql.to_string(),
        });
    }
    requests
}

/// See [`crate::canonical_comparison_needed`].
pub(crate) fn canonical_comparison_needed(
    source: &Schema,
    requests: &[CanonicalRequest],
    changes: &[TableChange],
    dependencies: Option<&[ViewDependency]>,
) -> bool {
    let source_views: HashMap<&str, &View> =
        source.views.values().map(|v| (v.view_name(), v)).collect();
    let mut any_view = false;
    for request in requests {
        let CanonicalKind::View { view } = &request.kind else {
            return true;
        };
        any_view = true;
        let Some(existing) = source_views.get(view.as_str()) else {
            return true;
        };
        let differs = existing.resolved_sql(source).is_none_or(|sql| {
            crate::timescale::normalize_sql(sql)
                != crate::timescale::normalize_sql(&request.expression)
        });
        if differs {
            return true;
        }
    }
    any_view
        && changes.iter().any(|change| {
            dependencies.is_none_or(|deps| deps.iter().any(|d| d.relation == change.table))
        })
}

/// See [`crate::table_changes`].
pub(crate) fn table_changes(source: &Schema, target: &Schema) -> Vec<TableChange> {
    let source_models: HashMap<&str, &Model> = source
        .models
        .values()
        .map(|m| (m.table_name(), m))
        .collect();
    let mut targets: Vec<&Model> = target.models.values().collect();
    targets.sort_by_key(|m| m.table_name());
    let mut changes = Vec::new();
    for target_model in targets {
        let source_model = source_models.get(target_model.table_name());
        let columns = |model: &Model| -> Vec<String> {
            model
                .fields
                .values()
                .filter(|f| !f.is_relation())
                .map(|f| field_column_name(f).to_string())
                .collect()
        };
        let source_columns = source_model.map(|m| columns(m)).unwrap_or_default();
        let add: Vec<(String, String)> = target_model
            .fields
            .values()
            .filter(|f| !f.is_relation())
            .filter(|f| !source_columns.iter().any(|c| c == field_column_name(f)))
            .map(|f| {
                let sql_type = match enum_column_type(f, target).unwrap_or_else(|| column_type(f)) {
                    ColumnType::Sql(sql) => sql,
                    ColumnType::Unsupported(_) => "text".to_string(),
                };
                (field_column_name(f).to_string(), sql_type)
            })
            .collect();
        if !add.is_empty() {
            changes.push(TableChange {
                table: target_model.table_name().to_string(),
                add,
                created: source_model.is_none(),
            });
        }
    }
    changes
}

/// The enum of `schema` that `field` is of.
fn field_enum<'a>(field: &Field, schema: &'a Schema) -> Option<&'a prax_schema::ast::Enum> {
    match &field.field_type {
        FieldType::Enum(name) | FieldType::Model(name) => schema.enums.get(name.as_str()),
        _ => None,
    }
}

/// The column type of an enum field: its enum's quoted database name
/// (`"role"`, `"role"[]` for a list), or `None` for a field of another type.
fn enum_column_type(field: &Field, schema: &Schema) -> Option<ColumnType> {
    let db_name = field_enum(field, schema)?.database_name();
    let sql = format!("\"{}\"", db_name.replace('"', "\"\""));
    Some(ColumnType::Sql(if field.is_list() {
        format!("{sql}[]")
    } else {
        sql
    }))
}

/// Whether `field` is a `String @db.Text` on MySQL, whose `TEXT` is not
/// what a plain `String` is there.
fn is_mysql_text(field: &Field, rules: NameRules) -> bool {
    rules == NameRules::MySql
        && native_type(field).is_some_and(|(name, _)| name.eq_ignore_ascii_case("Text"))
}

/// The indexes and unique keys of `model`, a field's `@unique` included.
pub(crate) fn model_indexes(model: &Model, schema: &Schema) -> MigrateResult<Vec<IndexDiff>> {
    let mut indexes = field_unique_indexes(model, &[]);
    indexes.extend(extract_index_diffs(model, schema)?);
    Ok(indexes)
}

/// The columns of `model` that are `@db.Text` and in a key or an index
/// other than a full-text one, which MySQL refuses.
fn mysql_text_key_problems(model: &Model, schema: &Schema) -> MigrateResult<Vec<String>> {
    let mut keys = primary_key_columns(model);
    for index in model_indexes(model, schema)? {
        if index.index_type != Some(IndexType::FullText) {
            keys.extend(index.columns);
        }
    }
    for foreign_key in extract_foreign_keys(model, schema) {
        keys.extend(foreign_key.columns);
    }
    Ok(model
        .fields
        .values()
        .filter(|f| !f.is_relation() && is_mysql_text(f, NameRules::MySql))
        .filter(|f| keys.iter().any(|k| k == field_column_name(f)))
        .map(|f| {
            format!(
                "{}.{}: a `@db.Text` column cannot be in a primary key, unique, index or \
                 foreign key on MySQL. Remove `@db.Text`: a plain `String` keeps an existing \
                 column as it is, and creates a new one as VARCHAR(255). Or declare \
                 `@db.VarChar(n)`, `n` no less than the longest value, or the migration fails",
                model.name(),
                f.name()
            )
        })
        .collect())
}

/// The columns `diff` gives a default that `server`, a MySQL before 8.0.13,
/// does not take: an expression, as any of a text or JSON column is.
fn refused_default_problems(
    diff: &SchemaDiff,
    server: &crate::column_types::MySqlServer<'_>,
) -> Vec<String> {
    if server.has_expression_defaults() {
        return Vec::new();
    }
    let created = diff
        .create_models
        .iter()
        .map(|m| (&m.table_name, &m.fields))
        .chain(
            diff.alter_models
                .iter()
                .map(|m| (&m.table_name, &m.add_fields)),
        )
        .flat_map(|(table, fields)| {
            fields
                .iter()
                .map(move |f| (table, &f.column_name, Some(&f.sql_type), &f.default))
        });
    let altered = diff.alter_models.iter().flat_map(|m| {
        m.alter_fields.iter().map(move |f| {
            let sql_type = f.new_type.as_ref().or(f.old_type.as_ref());
            (&m.table_name, &f.column_name, sql_type, &f.new_default)
        })
    });
    created
        .chain(altered)
        .filter_map(|(table, column, sql_type, default)| {
            let default = default.as_ref()?;
            let sql_type = crate::sql::mysql_column_type(sql_type.map_or("", String::as_str));
            crate::sql::mysql_default(default, &sql_type)
                .starts_with('(')
                .then(|| {
                    format!(
                        "column \"{table}\".\"{column}\" has the default {default}, which MySQL \
                         {} does not take: before 8.0.13 a default is a constant, and a TEXT, \
                         BLOB or JSON column has none. Remove `@default`, or declare a text \
                         column `@db.VarChar(n)`",
                        server.version
                    )
                })
        })
        .collect()
}

/// The tables `diff` creates or alters that have a required `TIMESTAMP`
/// column in `target`, which gives it no default. `source` is the database.
fn tables_with_bare_timestamps(diff: &SchemaDiff, source: &Schema, target: &Schema) -> Vec<String> {
    let model_of = |schema: &'_ Schema, table: &str| {
        let mut models = schema.models.values();
        models.find(|m| m.table_name() == table).cloned()
    };
    let is_timestamp = |sql_type: &str| {
        let created = crate::sql::mysql_column_type(sql_type);
        created.to_ascii_lowercase().starts_with("timestamp")
    };
    let is_bare = |source: Option<&Model>, target: &Model| {
        let columns = |model: &Model| -> Vec<Field> {
            let fields = model.fields.values().filter(|f| !f.is_relation());
            fields.cloned().collect()
        };
        let existing = source.map(columns).unwrap_or_default();
        columns(target).iter().any(|field| {
            let column = field_column_name(field);
            let read = existing.iter().find(|f| field_column_name(f) == column);
            let recorded = read.and_then(crate::column_types::recorded);
            let declared = matches!(column_type(field), ColumnType::Sql(t) if is_timestamp(&t));
            !field.is_optional()
                && !field.has_attribute("default")
                && (declared || recorded.is_some_and(|r| is_timestamp(r.sql_type)))
        })
    };
    let created = diff.create_models.iter().map(|model| &model.table_name);
    let altered = diff.alter_models.iter().map(|alter| &alter.table_name);
    created
        .chain(altered)
        .filter(|table| {
            let read = model_of(source, table);
            model_of(target, table).is_some_and(|target| is_bare(read.as_ref(), &target))
        })
        .cloned()
        .collect()
}

/// The fields of `model` that columns `columns` are of, as in an `@@index`.
fn index_fields(model: &Model, columns: &[String]) -> String {
    let names = columns.iter().map(|column| {
        let mut fields = model.fields.values().filter(|f| !f.is_relation());
        let field = fields.find(|f| field_column_name(f) == column);
        field.map_or(column.as_str(), |f| f.name())
    });
    names.collect::<Vec<_>>().join(", ")
}

/// Which of `foreign_keys`, new ones of `model` in the order they are added,
/// the server cannot add: it makes an index for one that none of `indexes`,
/// the primary key nor the wider index of one added before begins with the
/// columns of, named as the foreign key, and one of `indexes` has that name.
fn unnameable_foreign_keys<'a>(
    model: &Model,
    foreign_keys: &'a [ForeignKeyDiff],
    indexes: &[IndexDiff],
) -> Vec<&'a ForeignKeyDiff> {
    let key = primary_key_columns(model);
    let is_supported = |at: usize, fk: &ForeignKeyDiff| {
        let ordered = indexes
            .iter()
            .filter(|index| index.index_type != Some(IndexType::FullText));
        // Of two on the same columns, the server keeps the index of the later.
        let before = foreign_keys[..at]
            .iter()
            .map(|earlier| &earlier.columns)
            .filter(|columns| columns.len() > fk.columns.len());
        let mut columns = ordered.map(|i| &i.columns).chain(before).chain([&key]);
        columns.any(|columns| columns.starts_with(&fk.columns))
    };
    let is_taken = |name: &str| indexes.iter().any(|index| index.name == name);
    foreign_keys
        .iter()
        .enumerate()
        .filter(|(at, fk)| is_taken(&fk.constraint_name) && !is_supported(*at, fk))
        .map(|(_, fk)| fk)
        .collect()
}

/// What to do about the [`unnameable_foreign_keys`].
fn unnameable_problems(
    model: &Model,
    foreign_keys: &[ForeignKeyDiff],
    indexes: &[IndexDiff],
) -> Vec<String> {
    unnameable_foreign_keys(model, foreign_keys, indexes)
        .into_iter()
        .map(|fk| {
            format!(
                "{}: foreign key `{}` has no index that begins with its columns, and the one \
                 MySQL makes for it would have the name of another. Add `@@index([{}])`",
                model.table_name(),
                fk.constraint_name,
                index_fields(model, &fk.columns)
            )
        })
        .collect()
}

/// Settle in `diff` the indexes MySQL itself makes and drops for foreign
/// keys, `source` being the database. It makes one for a foreign key that has
/// none, drops that one when another that begins with the same columns comes,
/// be it of the schema, the primary key or that of another foreign key, and
/// refuses to drop the last a foreign key can use:
///
/// - the one it made, which `source` leaves out, is the schema's if that
///   declares one of its name, and goes with its foreign key if not;
/// - one that it would drop is dropped here, or made again if the schema has
///   it, so that the next diff finds what this one says: one a statement adds
///   is no longer the server's to drop. The same goes for one the schema has
///   when a foreign key on its columns goes, for the server would still drop
///   it later, or when the down adds the foreign key again. None of this is
///   for an index beside another it would have been dropped for: somebody
///   made that;
/// - a foreign key kept but left without gets the one MySQL would make for
///   it, named as the foreign key. What cannot be helped so is returned as
///   problems, and so is a new foreign key whose index would have the name of
///   another.
fn settle_foreign_key_indexes(
    diff: &mut SchemaDiff,
    source: &Schema,
    target: &Schema,
) -> MigrateResult<Vec<String>> {
    let table_of = |schema: &Schema, table: &str| {
        let mut models = schema.models.values();
        models.find(|m| m.table_name() == table).cloned()
    };
    let mut problems = Vec::new();
    for alter in &mut diff.alter_models {
        let table = alter.table_name.clone();
        let (Some(read), Some(model)) = (table_of(source, &table), table_of(target, &table)) else {
            continue;
        };
        let foreign_keys = extract_foreign_keys(&read, source);
        let own_names = crate::column_types::foreign_key_indexes(&read);
        let own: Vec<IndexDiff> = foreign_keys
            .iter()
            .filter(|fk| own_names.contains(&fk.constraint_name))
            .map(|fk| {
                IndexDiff::new(
                    fk.constraint_name.clone(),
                    table.clone(),
                    fk.columns.clone(),
                )
            })
            .collect();
        let is_kept = |alter: &ModelAlterDiff, fk: &ForeignKeyDiff| {
            let mut dropped = alter
                .drop_foreign_keys
                .iter()
                .chain(alter.rename_foreign_keys.iter().map(|r| &r.old));
            !dropped.any(|d| d.constraint_name == fk.constraint_name)
        };
        // One dropped only to be added again has its index all the while.
        let is_there_after = |alter: &ModelAlterDiff, name: &str, columns: &[String]| {
            foreign_keys
                .iter()
                .filter(|fk| is_kept(alter, fk))
                .chain(&alter.add_foreign_keys)
                .any(|fk| fk.constraint_name == name && fk.columns == columns)
        };

        // The indexes there from here on, whose names say the server may
        // have made them, and whether the schema has them.
        let mut implicit: Vec<(IndexDiff, bool)> = Vec::new();
        for index in own.iter().cloned() {
            let is_new = |i: &IndexDiff| i.name == index.name;
            let declared = match alter.add_indexes.iter().position(is_new) {
                Some(at) => Some(alter.add_indexes.remove(at)),
                None => {
                    let mut others = [&mut alter.rename_indexes, &mut alter.change_indexes];
                    others.iter_mut().find_map(|changes| {
                        let at = changes.iter().position(|c| is_new(&c.new))?;
                        let change = changes.remove(at);
                        alter.drop_indexes.push(change.old);
                        Some(change.new)
                    })
                }
            };
            match declared {
                Some(new) if index_matches(&index, &new, &CanonicalForms::default()) => {
                    implicit.push((index, true));
                }
                Some(new) => alter.change_indexes.push(IndexChange { old: index, new }),
                None if is_there_after(alter, &index.name, &index.columns) => {
                    implicit.push((index, false));
                }
                None => alter.drop_indexes.push(index),
            }
        }
        // That of an unnamed foreign key is named as its first column.
        let existing = model_indexes(&read, source)?;
        for index in &existing {
            let is_going = alter
                .drop_indexes
                .iter()
                .chain(alter.change_indexes.iter().map(|c| &c.old))
                .chain(alter.rename_indexes.iter().map(|r| &r.old))
                .any(|old| old.name == index.name);
            // It is still the server's once its foreign key goes.
            let is_implicit = foreign_keys.iter().any(|fk| {
                let made = IndexDiff::new(index.name.clone(), table.clone(), fk.columns.clone());
                let suffix = index.name.strip_prefix(fk.columns[0].as_str());
                index_matches(index, &made, &CanonicalForms::default())
                    && suffix.is_some_and(|rest| {
                        rest.is_empty()
                            || rest
                                .strip_prefix('_')
                                .is_some_and(|n| n.parse::<u32>().is_ok())
                    })
            });
            if is_implicit && !is_going {
                implicit.push((index.clone(), true));
            }
        }
        let begins = |columns: &[String], with: &[String]| columns.starts_with(with);
        let is_ordered = |index: &IndexDiff| index.index_type != Some(IndexType::FullText);
        let indexes = model_indexes(&model, target)?;
        let is_taken = |name: &str| indexes.iter().any(|index| index.name == name);
        let read_key = primary_key_columns(&read);
        // The server uses no descending one, and may keep its own beside it.
        // Known limit: nor one on the start of a text column, which a schema
        // cannot declare and is not read as such.
        let is_somebodys = |index: &IndexDiff| {
            let mut others = existing.iter().chain(&own).filter(|other| {
                let orders = other.column_orders();
                let mut orders = orders.iter().take(index.columns.len());
                other.name != index.name
                    && is_ordered(other)
                    && orders.all(|order| *order == IndexOrder::default())
            });
            begins(&read_key, &index.columns)
                || others.any(|other| begins(&other.columns, &index.columns))
        };
        let key_change = alter.primary_key.as_ref().filter(|c| !c.is_rename());
        let old_key = key_change.and_then(|c| c.old.clone());
        let new_key = key_change.and_then(|c| c.new.clone());
        let has_new_key = |columns: &[String]| {
            new_key
                .as_ref()
                .is_some_and(|k| begins(&k.columns, columns))
        };
        // In the order they are added.
        let new_foreign_keys: Vec<ForeignKeyDiff> = alter
            .rename_foreign_keys
            .iter()
            .map(|r| &r.new)
            .chain(&alter.add_foreign_keys)
            .cloned()
            .collect();
        let unnameable = unnameable_foreign_keys(&model, &new_foreign_keys, &indexes);
        let mut own_left = Vec::new();
        for (index, is_declared) in implicit {
            let takes_over = |fk: &ForeignKeyDiff| {
                fk.constraint_name != index.name && begins(&fk.columns, &index.columns)
            };
            // Left to the server if the schema does not have the index: the
            // foreign key that needs it has none until the new one is there.
            let is_kept_from_one = match is_declared {
                true => new_foreign_keys.iter().any(takes_over),
                false => unnameable.iter().any(|fk| takes_over(fk)),
            };
            // The down adds one that goes again, and has the server make an
            // index for it.
            let has_leaving = foreign_keys
                .iter()
                .filter(|fk| !is_kept(alter, fk))
                .any(|fk| {
                    begins(&fk.columns, &index.columns)
                        && !(fk.constraint_name == index.name
                            && is_there_after(alter, &index.name, &index.columns))
                });
            let replaced = alter
                .add_indexes
                .iter()
                .chain(alter.change_indexes.iter().map(|c| &c.new))
                .chain(alter.rename_indexes.iter().map(|r| &r.new))
                .any(|new| {
                    new.name != index.name
                        && is_ordered(new)
                        && begins(&new.columns, &index.columns)
                })
                || has_new_key(&index.columns);
            if replaced && !is_declared {
                alter.drop_indexes.push(index);
                continue;
            }
            own_left.push(index.clone());
            let is_in_the_way = replaced || is_kept_from_one || (has_leaving && is_declared);
            if is_in_the_way && !is_somebodys(&index) {
                let new = index.clone();
                alter.change_indexes.push(IndexChange { old: index, new });
            }
        }

        let supports = |index: &IndexDiff, fk: &ForeignKeyDiff| {
            is_ordered(index) && begins(&index.columns, &fk.columns)
        };
        for fk in &foreign_keys {
            if !is_kept(alter, fk) {
                continue;
            }
            let has_old_key = old_key
                .as_ref()
                .is_some_and(|key| begins(&key.columns, &fk.columns));
            let mut others = existing.iter().chain(&own);
            if has_old_key && !others.any(|index| supports(index, fk)) {
                problems.push(format!(
                    "{table}: the primary key cannot change while foreign key `{}` has no other \
                     index that begins with its columns. Add `@@index([{}])` in a migration of \
                     its own first",
                    fk.constraint_name,
                    index_fields(&model, &fk.columns)
                ));
                continue;
            }
            let has_key =
                has_new_key(&fk.columns) || (old_key.is_none() && begins(&read_key, &fk.columns));
            let mut left = indexes.iter().chain(&own_left);
            if has_key || left.any(|index| supports(index, fk)) {
                continue;
            }
            if is_taken(&fk.constraint_name) {
                problems.push(format!(
                    "{table}: foreign key `{}` is left without an index that begins with its \
                     columns, and the one MySQL makes for it would have the name of another. \
                     Add `@@index([{}])`",
                    fk.constraint_name,
                    index_fields(&model, &fk.columns)
                ));
                continue;
            }
            let index = IndexDiff::new(
                fk.constraint_name.clone(),
                table.clone(),
                fk.columns.clone(),
            );
            own_left.push(index.clone());
            let same_name = alter.drop_indexes.iter().position(|i| i.name == index.name);
            match same_name {
                Some(at) => {
                    let old = alter.drop_indexes.remove(at);
                    alter.change_indexes.push(IndexChange { old, new: index });
                }
                None => alter.add_indexes.push(index),
            }
        }
        let left: Vec<IndexDiff> = indexes.iter().chain(&own_left).cloned().collect();
        problems.extend(unnameable_problems(&model, &new_foreign_keys, &left));
    }
    for created in &diff.create_models {
        if let Some(model) = table_of(target, &created.table_name) {
            let indexes = model_indexes(&model, target)?;
            let foreign_keys = &created.foreign_keys;
            problems.extend(unnameable_problems(&model, foreign_keys, &indexes));
        }
    }
    diff.alter_models.retain(|alter| !alter.is_empty());
    Ok(problems)
}

/// Have the indexes in the way of `diff`'s changes of columns dropped and
/// created again around them: SQL Server refuses to shorten or retype a
/// column, or to make it `NOT NULL`, while an index covers it. What else is
/// in the way, which `source` (the database) records, is reported: a schema
/// does not say all of it, so prax could not create it again.
fn make_way_for_alters(diff: &mut SchemaDiff, source: &Schema) {
    use crate::column_types::{MssqlChange, dependents, recorded};
    let dropped_foreign_keys: HashSet<String> = diff
        .alter_models
        .iter()
        .flat_map(|a| {
            let renamed = a.rename_foreign_keys.iter().map(|r| &r.old);
            a.drop_foreign_keys.iter().chain(renamed)
        })
        .map(|fk| fk.constraint_name.clone())
        .collect();
    for alter in &mut diff.alter_models {
        let table = alter.table_name.clone();
        let Some(model) = source.models.values().find(|m| m.table_name() == table) else {
            continue;
        };
        let field_of = |column: &str| {
            let mut fields = model.fields.values().filter(|f| !f.is_relation());
            fields.find(|f| field_column_name(f) == column)
        };
        // Those on the column that are still there when it changes.
        let in_the_way = |column: &str| -> Vec<(&str, &str)> {
            field_of(column)
                .into_iter()
                .flat_map(dependents)
                .filter(|(kind, name)| match *kind {
                    "primary key" => alter.primary_key.as_ref().is_none_or(|c| c.is_rename()),
                    "foreign key" | "referencing foreign key" => {
                        !dropped_foreign_keys.contains(*name)
                    }
                    "index" => {
                        let changed = alter.change_indexes.iter().map(|c| &c.old);
                        let mut dropped = alter.drop_indexes.iter().chain(changed);
                        !dropped.any(|i| i.name == *name)
                    }
                    // A computed column the migration drops, which it does
                    // before.
                    "expression" => !alter.drop_fields.iter().any(|column| column == name),
                    _ => true,
                })
                .collect()
        };
        let indexes = model_indexes(model, source).unwrap_or_default();
        let mut recreated: Vec<IndexDiff> = Vec::new();
        for field in &alter.alter_fields {
            let column = field.column_name.as_str();
            let old_type = field_of(column)
                .and_then(recorded)
                .map(|r| r.sql_type)
                .or(field.old_type.as_deref());
            let Some(old_type) = old_type else {
                continue;
            };
            let change = MssqlChange::new(old_type, field.new_type.as_deref(), field.new_nullable);
            let blocking: Vec<(&str, &str)> = in_the_way(column)
                .into_iter()
                .filter(|(kind, _)| change.is_refused_under(kind))
                .collect();
            if !blocking.is_empty() {
                let names: Vec<String> = blocking
                    .iter()
                    .map(|(kind, name)| format!("{kind} \"{name}\""))
                    .collect();
                diff.warnings.push(format!(
                    "column \"{column}\" of \"{table}\" changes, which SQL Server refuses while \
                     something depends on it: {}. Drop what is listed before this migration, and \
                     create it again after",
                    names.join(", ")
                ));
            }
            if !change.is_refused_under("index") {
                continue;
            }
            for index in &indexes {
                // One a schema cannot say all of, or a foreign key needs, is
                // among those reported.
                let is_kept = index.unmanaged
                    || in_the_way(column).contains(&("index", index.name.as_str()))
                    || index.unique && {
                        let mut keys = in_the_way(column);
                        keys.retain(|(kind, _)| *kind == "referencing foreign key");
                        keys.iter().any(|key| {
                            let mut covered = model
                                .fields
                                .values()
                                .filter(|f| dependents(f).any(|d| d == *key))
                                .map(field_column_name)
                                .collect::<Vec<_>>();
                            let mut columns: Vec<&str> =
                                index.columns.iter().map(String::as_str).collect();
                            covered.sort_unstable();
                            columns.sort_unstable();
                            covered == columns
                        })
                    };
                let is_dropped = alter
                    .drop_indexes
                    .iter()
                    .chain(alter.change_indexes.iter().map(|c| &c.old))
                    .chain(&recreated)
                    .any(|i| i.name == index.name);
                if !is_kept && !is_dropped && index.columns.iter().any(|c| c == column) {
                    recreated.push(index.clone());
                }
            }
        }
        for old in recreated {
            let renamed = alter
                .rename_indexes
                .iter()
                .position(|r| r.old.name == old.name);
            let new = match renamed {
                Some(i) => alter.rename_indexes.remove(i).new,
                None => old.clone(),
            };
            alter.change_indexes.push(IndexChange { old, new });
        }
        alter
            .change_indexes
            .sort_by(|a, b| a.new.name.cmp(&b.new.name));
    }
}

/// A database type name as a `@db.*` attribute name: `interval` is
/// `Interval`, `tstzrange` `Tstzrange`, `geometry[]` `Geometry`.
fn pascal_type_name(name: &str) -> String {
    let base = name.trim_end_matches("[]");
    let mut chars = base.chars();
    match chars.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

/// Diff two fields and return alterations if any.
///
/// A column of a type prax cannot manage ([`ColumnType::Unsupported`] on
/// either side) is never altered: when the target declares it with the same
/// native type (`String @db.Interval` for an `interval` column) the two
/// compare equal; otherwise a warning naming `table`, the column and both
/// types is pushed to `warnings` and no alteration is returned.
fn diff_fields(
    table: &str,
    (source, source_schema): (&Field, &Schema),
    (target, target_schema): (&Field, &Schema),
    rules: NameRules,
    canonical: &CanonicalForms,
    warnings: &mut Vec<String>,
) -> Option<FieldAlterDiff> {
    // Honor `@db.*` native types on both sides (e.g. `String @db.Uuid` is a
    // `uuid` column, not `TEXT`) so an unchanged native-typed column does not
    // churn. The introspected source expresses the type as a scalar
    // (`Scalar(Uuid)` → `UUID`); the hand-written target expresses it as
    // `String @db.Uuid` — both must resolve to the same SQL type here.
    // An enum column's type is its enum's database type (`"role"`), from
    // the schema that declares it, so retyping a column to or from an enum
    // (or to another enum) is a type change.
    // Only PostgreSQL and DuckDB have named enum types: elsewhere an enum is
    // text (a MySQL `enum(...)` column too, to an enum field).
    let enum_types = !matches!(
        rules,
        NameRules::MySql | NameRules::Mssql | NameRules::Sqlite
    );
    let target_enum = enum_column_type(target, target_schema);
    let text_enum = !enum_types && target_enum.is_some();
    // A list, of enums too, is stored as JSON there, and JSON as text but on
    // MySQL.
    let stored = |column: ColumnType| match column {
        ColumnType::Sql(sql) if !enum_types && sql.ends_with("[]") => ColumnType::Sql(
            if rules == NameRules::MySql {
                "JSONB"
            } else {
                "TEXT"
            }
            .to_string(),
        ),
        ColumnType::Sql(sql)
            if matches!(rules, NameRules::Mssql | NameRules::Sqlite)
                && matches!(sql.as_str(), "JSON" | "JSONB") =>
        {
            ColumnType::Sql("TEXT".to_string())
        }
        other => other,
    };
    let target_column = match target_enum {
        Some(column) if text_enum && target.is_list() => stored(column),
        Some(_) if text_enum => ColumnType::Sql("TEXT".to_string()),
        Some(column) => column,
        None if is_mysql_text(target, rules) => {
            ColumnType::Sql(crate::column_types::MYSQL_TEXT.to_string())
        }
        None => stored(column_type(target)),
    };
    // The column's own type, where it is recorded, and whether it is the
    // `@db.*` one the target gives it.
    let recorded = crate::column_types::recorded(source);
    let declared = match (&target_column, native_type(target), rules.backend()) {
        (ColumnType::Sql(sql), Some(_), Some(backend)) => {
            recorded.and_then(|r| crate::column_types::is_type(backend, sql, r.sql_type))
        }
        _ => None,
    };
    // MariaDB's JSON is text, and may be declared as such.
    let is_json = |column: &ColumnType| matches!(column, ColumnType::Sql(sql) if sql == "JSON" || sql == "JSONB");
    let json_as_text = rules == NameRules::MySql
        && is_json(&column_type(source))
        && recorded.is_some_and(|r| {
            r.sql_type == crate::column_types::MARIADB_JSON
                || r.sql_type.eq_ignore_ascii_case("longtext")
        })
        && (target_column == ColumnType::Sql("TEXT".to_string()) || is_json(&target_column));
    // MySQL's boolean is a `tinyint(1)`, read as the number it is.
    let number_as_boolean = target_column == ColumnType::Sql("BOOLEAN".to_string())
        && rules == NameRules::MySql
        && recorded.is_some_and(|r| r.sql_type.eq_ignore_ascii_case("tinyint(1)"));
    let source_column = match enum_column_type(source, source_schema) {
        _ if declared == Some(true) || json_as_text || number_as_boolean => target_column.clone(),
        Some(_) if text_enum => ColumnType::Sql("TEXT".to_string()),
        Some(column) => column,
        None => stored(column_type(source)),
    };
    // An `ENUM` column that lacks a variant gets it; it keeps those the
    // schema does not have.
    let new_variants = recorded
        .filter(|_| text_enum && rules == NameRules::MySql && !target.is_list())
        .zip(field_enum(target, target_schema))
        .and_then(|(r, e)| {
            let values: Vec<&str> = e.variants.iter().map(|v| v.db_value()).collect();
            crate::column_types::enum_with(r.sql_type, &values)
        });
    let widened_enum = new_variants.and_then(|(widened, other_case)| {
        if !other_case.is_empty() {
            warnings.push(format!(
                "column \"{table}\".\"{}\" has the variants {} of the schema's enum in \
                 another case only, which most collations do not tell apart: they are not added \
                 (change the column by hand, or give the variants its spelling with `@map`)",
                field_column_name(target),
                other_case.join(", "),
            ));
        }
        widened
    });
    let (source_type, target_type) = match (&source_column, &target_column) {
        (ColumnType::Sql(s), ColumnType::Sql(t)) => (s.clone(), t.clone()),
        (ColumnType::Unsupported(s), ColumnType::Unsupported(t)) if s.eq_ignore_ascii_case(t) => {
            // The types agree, but prax cannot alter such a column: a
            // nullability or default change is reported, not applied.
            let mut changes = Vec::new();
            if source.is_optional() != target.is_optional() {
                changes.push(if target.is_optional() {
                    "nullability (to nullable)"
                } else {
                    "nullability (to NOT NULL)"
                });
            }
            if field_default_sql(source).as_deref().map(canonical_default)
                != field_default_sql(target).as_deref().map(canonical_default)
            {
                changes.push("default");
            }
            if !changes.is_empty() {
                warnings.push(format!(
                    "column \"{table}\".\"{}\" is of type `{s}`, which prax cannot change: \
                     its {} change is not applied (make it by hand, in a migration of its own)",
                    field_column_name(target),
                    changes.join(" and "),
                ));
            }
            return None;
        }
        _ => {
            warnings.push(format!(
                "column \"{table}\".\"{}\" is {} in the database but the schema declares {}; \
                 prax cannot change a column of type `{}`, so it is left as is (declare it \
                 with that type, e.g. {}, to silence this warning)",
                field_column_name(target),
                column_type_display(&source_column),
                column_type_display(&target_column),
                match (&source_column, &target_column) {
                    (ColumnType::Unsupported(u), _) | (_, ColumnType::Unsupported(u)) => u.as_str(),
                    _ => "",
                },
                match &source_column {
                    // Of another schema.
                    ColumnType::Unsupported(u) if u.contains('.') => {
                        format!("`Unsupported(\"{u}\")`")
                    }
                    ColumnType::Unsupported(u) => format!("`@db.{}`", pascal_type_name(u)),
                    ColumnType::Sql(s) => format!("`@db.{s}`"),
                },
            ));
            return None;
        }
    };

    let source_nullable = source.is_optional();
    let target_nullable = target.is_optional();

    // A sequence default on the database side is the target's
    // auto-increment (a serial column), not a default to drop.
    let target_default = target_default_sql(target, rules);
    // Nor is one MySQL gave the column on its own.
    let is_implicit = target_default.is_none() && crate::column_types::has_implicit_default(source);
    let source_default = comparable_source_default(source, target).filter(|_| !is_implicit);
    // The target's default in PostgreSQL's form, read back as introspection
    // reads the database's, when it was rendered (see `crate::canonical`).
    let target_compared = target_default
        .as_deref()
        .and_then(|d| canonical.default_of(table, field_column_name(target), d))
        .and_then(|pg| reparsed_default(target, pg))
        .or_else(|| target_default.clone());

    // A declared length or precision is the column's only if it says so (a
    // `TIME(6)` is a plain `TIME` on PostgreSQL alone), and so is MySQL's
    // `TEXT`.
    let resized = declared == Some(false)
        && (target_type.contains('(') || target_type == crate::column_types::MYSQL_TEXT);
    let type_changed = widened_enum.is_some()
        || resized
        || canonical_sql_type(&source_type) != canonical_sql_type(&target_type);
    let target_type = widened_enum.unwrap_or(target_type);
    // A serial column is never NULL, optional or not.
    let is_serial = is_auto_increment(target)
        && target_nullable
        && !source_nullable
        && names_are_truncated(target_schema)
        && rules.backend().is_none_or(|b| b == SqlBackend::Postgres);
    let nullable_changed = source_nullable != target_nullable && !is_serial;
    let comparable = |default: &Option<String>| {
        let default = canonical_default(default.as_deref()?);
        Some(match rules.backend() {
            Some(backend) => crate::column_types::canonical_default(backend, default, &target_type),
            None => default,
        })
    };
    let default_changed = comparable(&source_default) != comparable(&target_compared);

    if !type_changed && !nullable_changed && !default_changed {
        return None;
    }

    // MySQL and SQL Server change a column's nullability by restating its
    // type, and MySQL its default, whose form depends on the type.
    let restated = recorded
        .filter(|_| !type_changed)
        .and_then(|r| r.restated(!is_implicit));
    let default_restated = rules == NameRules::MySql && restated.is_some() && nullable_changed;

    // Get column name from @map attribute or use field name
    let column_name = target
        .get_attribute("map")
        .and_then(|attr| attr.first_arg())
        .and_then(|v| v.as_string())
        .unwrap_or_else(|| target.name())
        .to_string();

    Some(FieldAlterDiff {
        name: target.name().to_string(),
        column_name: column_name.clone(),
        old_type: if type_changed {
            Some(source_type)
        } else {
            restated
        },
        new_type: if type_changed {
            // MySQL and SQL Server take what is not said again away.
            Some(match (recorded, rules.backend()) {
                (Some(r), Some(backend)) => {
                    let retyped = r.retyped(backend, &target_type, !is_implicit);
                    if rules == NameRules::MySql && is_json(&target_column) {
                        crate::column_types::with_json_check(&retyped, &column_name)
                    } else {
                        retyped
                    }
                }
                _ => target_type,
            })
        } else {
            None
        },
        old_nullable: Some(source_nullable),
        new_nullable: if nullable_changed {
            Some(target_nullable)
        } else {
            None
        },
        // A type change carries the default even when it is unchanged: the
        // PostgreSQL generator drops it before the type change (it cannot
        // be cast to the new type) and sets it again after.
        old_default: if default_changed || type_changed || default_restated {
            source_default
        } else {
            None
        },
        new_default: if default_changed || type_changed || default_restated {
            target_default
        } else {
            None
        },
    })
}

/// Metadata describing a vector column.
///
/// Populated by the schema differ when a field is declared with the
/// `Vector`/`HalfVector` type and the `@dim(...)`, `@vectorType(...)`,
/// `@metric(...)`, and `@index(...)` attributes. Only consumed by the SQLite
/// generator; Postgres/MySQL/MSSQL/DuckDB generators treat fields with
/// `vector = Some(_)` as an error (reported by the schema differ).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorColumnInfo {
    /// Vector dimensionality (required).
    pub dimensions: u32,
    /// Element type (default: Float4).
    pub element_type: VectorElementType,
    /// Distance metric (default: Cosine).
    pub metric: VectorDistanceMetric,
    /// Optional HNSW index.
    pub index: Option<VectorIndexKind>,
}

/// Vector element types supported by sqlite-vector-rs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorElementType {
    Float2,
    Float4,
    Float8,
    Int1,
    Int2,
    Int4,
}

impl VectorElementType {
    /// Lowercase string identifier used in sqlite-vector-rs DDL.
    pub fn as_sql(&self) -> &'static str {
        match self {
            VectorElementType::Float2 => "float2",
            VectorElementType::Float4 => "float4",
            VectorElementType::Float8 => "float8",
            VectorElementType::Int1 => "int1",
            VectorElementType::Int2 => "int2",
            VectorElementType::Int4 => "int4",
        }
    }
}

/// Vector distance metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorDistanceMetric {
    Cosine,
    L2,
    InnerProduct,
}

impl VectorDistanceMetric {
    /// Lowercase string identifier used in sqlite-vector-rs DDL.
    pub fn as_sql(&self) -> &'static str {
        match self {
            VectorDistanceMetric::Cosine => "cosine",
            VectorDistanceMetric::L2 => "l2",
            VectorDistanceMetric::InnerProduct => "ip",
        }
    }
}

/// Vector index kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorIndexKind {
    Hnsw,
}

impl VectorIndexKind {
    /// Lowercase string identifier used in sqlite-vector-rs DDL.
    pub fn as_sql(&self) -> &'static str {
        match self {
            VectorIndexKind::Hnsw => "hnsw",
        }
    }
}

/// Convert a schema AST [`Procedure`] to a [`ProcedureDefinition`] for diffing.
fn ast_procedure_to_definition(p: &prax_schema::ast::Procedure) -> ProcedureDefinition {
    ProcedureDefinition {
        name: p.name().to_string(),
        schema: None,
        is_function: p.is_function,
        parameters: Vec::new(),
        return_type: None,
        returns_set: false,
        return_columns: Vec::new(),
        language: ProcedureLanguage::Sql,
        body: p.body.clone(),
        volatility: Volatility::Volatile,
        security_definer: false,
        cost: None,
        rows: None,
        parallel: crate::procedure::ParallelSafety::Unsafe,
        or_replace: true,
        comment: None,
        checksum: None,
        version: None,
    }
}

#[cfg(test)]
mod tests {
    /// Spellings of one type compare equal; different parameters do not.
    #[test]
    fn canonical_sql_types_identify_spellings_of_one_type() {
        use super::canonical_sql_type as c;
        for (a, b) in [
            ("NUMERIC", "DECIMAL"),
            ("DECIMAL(10)", "DECIMAL(10, 0)"),
            ("numeric(10,2)", "DECIMAL(10, 2)"),
            ("CHAR", "CHAR(1)"),
            ("TIMESTAMP(6)", "TIMESTAMP"),
            ("TIMESTAMP(6) WITH TIME ZONE", "TIMESTAMP WITH TIME ZONE"),
            ("TIMESTAMPTZ", "TIMESTAMP WITH TIME ZONE"),
            ("TIME(6)", "TIME"),
            ("character varying(20)", "VARCHAR(20)"),
        ] {
            assert_eq!(c(a), c(b), "{a} vs {b}");
        }
        for (a, b) in [
            ("DECIMAL(10, 2)", "DECIMAL(10, 3)"),
            ("TIMESTAMP(3)", "TIMESTAMP"),
            ("TIMESTAMP", "TIMESTAMP WITH TIME ZONE"),
            ("VARCHAR(20)", "VARCHAR"),
            ("CHAR(2)", "CHAR"),
            ("REAL", "DOUBLE PRECISION"),
        ] {
            assert_ne!(c(a), c(b), "{a} vs {b}");
        }
    }

    use super::*;

    mod strip_gated {
        use super::*;
        use crate::timescale::catalog::AggregateState;
        use crate::timescale::{AggregateSetChange, TimescaleChange, TimescaleChangeKind};
        use prax_schema::ast::PgInterval;

        fn days(n: i32) -> PgInterval {
            PgInterval {
                months: 0,
                days: n,
                micros: 0,
            }
        }

        fn retention(note: &str) -> TimescaleChange {
            TimescaleChange::gated(
                TimescaleChangeKind::ReplaceRetentionPolicy {
                    table: "Metric".into(),
                    old: None,
                    new: Some(days(90)),
                },
                note.into(),
            )
        }

        fn columnstore_policy() -> TimescaleChange {
            TimescaleChange::ungated(
                TimescaleChangeKind::ReplaceColumnstorePolicy {
                    table: "Metric".into(),
                    old: Some(days(7)),
                    new: Some(days(14)),
                },
                None,
            )
        }

        fn aggregate(create: bool, note: &str) -> TimescaleChange {
            let state = AggregateState {
                view: "HourlyMetric".into(),
                source: "Metric".into(),
                sql: Some("SELECT 1".into()),
                materialized_only: false,
                policy: None,
            };
            TimescaleChange::gated(
                TimescaleChangeKind::AggregateSet(AggregateSetChange {
                    drop_aggregates: vec![state.clone()],
                    drop_views: vec![],
                    create: if create { vec![state] } else { vec![] },
                    handoff_views: vec!["HourlyMetric".into()],
                    coupled_columns: vec![("Metric".into(), "value".into())],
                }),
                note.into(),
            )
        }

        fn alter(table: &str) -> ModelAlterDiff {
            ModelAlterDiff {
                name: table.into(),
                table_name: table.into(),
                add_fields: vec![],
                drop_fields: vec![],
                alter_fields: vec![],
                recreate_fields: Vec::new(),
                drop_expressions: Vec::new(),
                add_indexes: vec![],
                drop_indexes: vec![],
                change_indexes: Vec::new(),
                rename_indexes: Vec::new(),
                add_foreign_keys: vec![],
                drop_foreign_keys: vec![],
                rename_foreign_keys: Vec::new(),
                alter_foreign_keys: Vec::new(),
                primary_key: None,
                add_checks: Vec::new(),
                drop_checks: Vec::new(),
                rename_checks: Vec::new(),
                comments: Vec::new(),
            }
        }

        fn field_alter(column: &str) -> FieldAlterDiff {
            FieldAlterDiff {
                name: column.into(),
                column_name: column.into(),
                old_type: Some("INTEGER".into()),
                new_type: Some("BIGINT".into()),
                old_nullable: None,
                new_nullable: None,
                old_default: None,
                new_default: None,
            }
        }

        fn view(name: &str) -> ViewDiff {
            ViewDiff {
                name: name.into(),
                view_name: name.into(),
                sql_query: "SELECT 1".into(),
                is_materialized: false,
                refresh_interval: None,
                fields: vec![],
                ..Default::default()
            }
        }

        #[test]
        fn test_strip_removes_gated_and_keeps_ungated() {
            let mut diff = SchemaDiff::default();
            diff.timescale.changes = vec![retention("adds retention"), columnstore_policy()];
            let notes = diff.strip_timescale_gated();
            assert_eq!(notes, vec!["adds retention".to_string()]);
            assert_eq!(diff.timescale.changes.len(), 1);
            assert!(!diff.timescale.changes[0].gated);
        }

        #[test]
        fn test_strip_removes_handoff_view() {
            let mut diff = SchemaDiff::default();
            diff.timescale.changes = vec![aggregate(false, "drops aggregate")];
            diff.create_views = vec![view("HourlyMetric"), view("Other")];
            let notes = diff.strip_timescale_gated();
            assert_eq!(notes, vec!["drops aggregate".to_string()]);
            assert_eq!(diff.create_views.len(), 1);
            assert_eq!(diff.create_views[0].name, "Other");
        }

        #[test]
        fn test_strip_matches_handoffs_on_view_name_only() {
            // A view whose model name equals a hand-off but whose database
            // name differs is not the handed-off view.
            let mut diff = SchemaDiff::default();
            diff.timescale.changes = vec![aggregate(false, "drops aggregate")];
            let mut renamed = view("HourlyMetric");
            renamed.view_name = "hourly_report".into();
            diff.create_views = vec![renamed];
            diff.strip_timescale_gated();
            assert_eq!(diff.create_views.len(), 1);
            assert_eq!(diff.create_views[0].view_name, "hourly_report");
        }

        #[test]
        fn test_append_sentence_handles_trailing_period() {
            assert_eq!(append_sentence("Drops x.", "More"), "Drops x. More");
            assert_eq!(append_sentence("Drops x", "More."), "Drops x. More.");
            assert_eq!(append_sentence("Drops x.. ", "More"), "Drops x. More");
        }

        #[test]
        fn test_model_alter_diff_is_empty() {
            let mut metric = alter("Metric");
            assert!(metric.is_empty());
            metric.drop_fields = vec!["value".into()];
            assert!(!metric.is_empty());
        }

        #[test]
        fn test_strip_removes_coupled_column_alter() {
            let mut diff = SchemaDiff::default();
            diff.timescale.changes = vec![aggregate(false, "drops aggregate")];
            let mut metric = alter("Metric");
            metric.alter_fields = vec![field_alter("value")];
            let mut other = alter("Metric2");
            other.alter_fields = vec![field_alter("value")];
            let mut partial = alter("Metric");
            partial.alter_fields = vec![field_alter("value"), field_alter("keep")];
            partial.drop_fields = vec!["value".into(), "gone".into()];
            diff.alter_models = vec![metric, other, partial];
            let notes = diff.strip_timescale_gated();
            assert_eq!(notes, vec!["drops aggregate".to_string()]);
            assert_eq!(diff.alter_models.len(), 2, "empty alter removed");
            assert_eq!(diff.alter_models[0].table_name, "Metric2");
            assert_eq!(diff.alter_models[1].alter_fields.len(), 1);
            assert_eq!(diff.alter_models[1].alter_fields[0].column_name, "keep");
            assert_eq!(diff.alter_models[1].drop_fields, vec!["gone".to_string()]);
        }

        #[test]
        fn test_strip_notes_deferred_policy_when_creating_aggregates() {
            let mut diff = SchemaDiff::default();
            diff.timescale.changes = vec![aggregate(true, "Recreates \"HourlyMetric\".")];
            let notes = diff.strip_timescale_gated();
            assert_eq!(notes.len(), 1);
            assert!(
                notes[0].starts_with("Recreates \"HourlyMetric\"."),
                "{notes:?}"
            );
            assert!(
                notes[0].contains("refresh-policy and materializedOnly values are deferred"),
                "{notes:?}"
            );
            assert!(!notes[0].contains(".."), "{notes:?}");
        }
    }

    fn ext_schema(exts: &str) -> Schema {
        prax_schema::parse_schema(&format!(
            "datasource db {{\n  provider = \"postgresql\"\n  url = \"postgres://x\"\n  extensions = [{exts}]\n}}\n"
        ))
        .unwrap()
    }

    fn create_names(diff: &SchemaDiff) -> Vec<&str> {
        diff.create_extensions
            .iter()
            .map(|e| e.name.as_str())
            .collect()
    }

    #[test]
    fn test_extension_diff_creates_missing() {
        let diff = SchemaDiffer::new(ext_schema("timescaledb, pgvector"))
            .with_installed_extensions(vec!["vector".to_string()])
            .diff()
            .unwrap();
        assert_eq!(create_names(&diff), vec!["timescaledb"]);
    }

    #[test]
    fn extensions_created_by_reads_create_extension_in_any_form() {
        let sql = "-- CREATE EXTENSION commented_out;\n\
                   /* create extension also_not */\n\
                   SELECT 'CREATE EXTENSION in_a_string';\n\
                   CREATE EXTENSION IF NOT EXISTS \"vector\" SCHEMA \"public\";\n\
                   create extension Pg_Trgm;\n\
                   Create Extension \"uuid-ossp\" VERSION '1.1';\n\
                   CREATE TABLE t (id int);";
        assert_eq!(
            extensions_created_by(sql),
            vec!["vector", "pg_trgm", "uuid-ossp"]
        );
    }

    /// A dollar-quoted body (`$$...$$`, `$tag$...$tag$`) and an escape
    /// string (`E'...\'...'`) are text, not statements: a CREATE EXTENSION
    /// inside one is not created by the migration.
    #[test]
    fn extensions_created_by_skips_dollar_quoted_bodies_and_escape_strings() {
        let sql = "CREATE FUNCTION f() RETURNS void AS $$\n\
                   BEGIN EXECUTE 'x'; CREATE EXTENSION in_plain_dollars; END\n\
                   $$ LANGUAGE plpgsql;\n\
                   CREATE FUNCTION g() RETURNS void AS $body$\n\
                   -- $$ is not the end here\n\
                   CREATE EXTENSION in_tagged_dollars;\n\
                   $body$ LANGUAGE plpgsql;\n\
                   SELECT E'it\\'s CREATE EXTENSION in_an_escape_string';\n\
                   SELECT e'\\\\'; CREATE EXTENSION after_a_backslash;\n\
                   SELECT $1 FROM t; CREATE EXTENSION after_a_parameter;\n\
                   CREATE EXTENSION \"real\";";
        assert_eq!(
            extensions_created_by(sql),
            vec!["after_a_backslash", "after_a_parameter", "real"]
        );
    }

    #[test]
    fn migration_files_decide_which_extensions_to_create() {
        // Installed in the database, but no migration file creates them:
        // they are written into the migration all the same.
        let diff = SchemaDiffer::new(ext_schema("pg_trgm, pgvector"))
            .with_installed_extensions(vec!["vector".into(), "pg_trgm".into()])
            .with_migrated_extensions(Vec::new())
            .diff()
            .unwrap();
        assert_eq!(create_names(&diff), vec!["pg_trgm", "vector"]);

        // An earlier migration creates `vector` (any case): only pg_trgm.
        let diff = SchemaDiffer::new(ext_schema("pg_trgm, pgvector"))
            .with_installed_extensions(vec!["vector".into(), "pg_trgm".into()])
            .with_migrated_extensions(vec!["VECTOR".into()])
            .diff()
            .unwrap();
        assert_eq!(create_names(&diff), vec!["pg_trgm"]);
    }

    #[test]
    fn a_migrated_extension_keeps_its_schema_and_version() {
        let target = prax_schema::parse_schema(
            "datasource db {\n  provider = \"postgresql\"\n  url = \"postgres://x\"\n  \
             extensions = [vector(schema: \"ext\", version: \"0.8.0\")]\n}\n",
        )
        .unwrap();
        let diff = SchemaDiffer::new(target)
            .with_installed_extensions(vec!["vector".into()])
            .with_migrated_extensions(Vec::new())
            .diff()
            .unwrap();
        assert_eq!(diff.create_extensions.len(), 1);
        assert_eq!(diff.create_extensions[0].schema.as_deref(), Some("ext"));
        assert_eq!(diff.create_extensions[0].version.as_deref(), Some("0.8.0"));
    }

    #[test]
    fn test_extension_diff_never_drops() {
        let target = prax_schema::parse_schema("model A { id Int @id }").unwrap();
        let diff = SchemaDiffer::new(target)
            .with_installed_extensions(vec!["vector".into(), "uuid-ossp".into(), "pgcrypto".into()])
            .diff()
            .unwrap();
        assert!(diff.create_extensions.is_empty());
        assert!(diff.drop_extensions.is_empty());
    }

    #[test]
    fn test_extension_diff_normalizes_alias() {
        let diff = SchemaDiffer::new(ext_schema("pgvector, uuid_ossp"))
            .diff()
            .unwrap();
        assert_eq!(create_names(&diff), vec!["vector", "uuid-ossp"]);
    }

    #[test]
    fn test_extension_diff_falls_back_to_source_datasource() {
        let diff = SchemaDiffer::new(ext_schema("timescaledb"))
            .with_source(ext_schema("timescaledb"))
            .diff()
            .unwrap();
        assert!(diff.create_extensions.is_empty());
    }

    #[test]
    fn test_extension_version_does_not_churn() {
        let diff = SchemaDiffer::new(ext_schema("timescaledb(version: \"2.18.0\")"))
            .with_installed_extensions(vec!["timescaledb".to_string()])
            .diff()
            .unwrap();
        assert!(diff.create_extensions.is_empty());
    }

    #[test]
    fn test_schema_diff_empty() {
        let diff = SchemaDiff::default();
        assert!(diff.is_empty());
    }

    /// A unique on primary key columns is compared on both sides alike: the
    /// database's `@unique` on a composite key's column (read as `@@id`) or
    /// on an `@id` column matches the schema's, and one the schema adds is
    /// added. A field's `@unique` its column cannot carry inline (named, or
    /// on an `@id`) is a named constraint of the new table.
    #[test]
    fn uniques_on_primary_key_columns_compare_alike() {
        let differ = |source: &str, target: &str| {
            SchemaDiffer::new(prax_schema::parse_schema(target).unwrap())
                .with_source(prax_schema::parse_schema(source).unwrap())
                .diff()
                .unwrap()
        };
        let composite = "model T {\n  a Int @unique\n  b Int\n  @@id([a, b])\n  @@map(\"T\")\n}\n";
        assert!(differ(composite, composite).is_empty());
        let single = "model T {\n  id Int @id @unique(map: \"uq_T_id\")\n  @@map(\"T\")\n}\n";
        let declared = "model T {\n  id Int @id\n  @@unique([id])\n}\n";
        assert!(
            differ(single, declared).is_empty(),
            "{:?}",
            differ(single, declared)
        );
        let plain = "model T {\n  id Int @id\n}\n";
        let added = differ(plain, "model T {\n  id Int @id @unique\n}\n");
        assert_eq!(added.alter_models.len(), 1);
        assert_eq!(added.alter_models[0].add_indexes[0].name, "T_id_key");

        let created = differ(
            "",
            "model T {\n  id Int @id @unique\n  e Int @unique(map: \"t_e\")\n  f Int @unique\n}\n",
        );
        let model = &created.create_models[0];
        let mut names: Vec<_> = model
            .unique_constraints
            .iter()
            .map(|u| u.name.clone().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, vec!["T_id_key".to_string(), "t_e".to_string()]);
        let inline: Vec<_> = model
            .fields
            .iter()
            .filter(|f| f.is_unique)
            .map(|f| f.column_name.as_str())
            .collect();
        assert_eq!(inline, vec!["f"]);
    }

    #[test]
    fn a_default_names_the_sequence_it_uses() {
        for (sql, uses) in [
            ("nextval('codes'::regclass)", true),
            ("nextval('app.codes')", true),
            ("nextval('app.\"codes\"'::regclass)", true),
            ("1 + nextval('codes')", true),
            ("nextval('old_codes')", false),
            ("nextval('codes_2')", false),
            ("'codes'", false),
        ] {
            assert_eq!(takes_values_of(sql, "codes"), uses, "{sql}");
        }
    }

    #[test]
    fn a_sequence_is_postgres_and_has_a_name_of_its_own() {
        let schema = |text: &str| prax_schema::parse_schema(text).unwrap();
        let model = "model T {\n  id Int @id\n  a Int\n  @@index([a], map: \"t_a\")\n}\n";
        let of = |name: &str| schema(&format!("{model}sequence S {{\n  @@map(\"{name}\")\n}}\n"));
        let error = SchemaDiffer::new(of("s"))
            .with_backend(SqlBackend::MySql)
            .diff()
            .unwrap_err();
        assert!(error.to_string().contains("only on PostgreSQL"), "{error}");
        for name in ["T", "t_a"] {
            let error = SchemaDiffer::new(of(name)).diff().unwrap_err().to_string();
            assert!(error.contains("sequence S"), "{error}");
        }
        assert_eq!(
            SchemaDiffer::new(of("s"))
                .diff()
                .unwrap()
                .create_sequences
                .len(),
            1
        );
    }

    /// An enum field's default names a value; the database stores the
    /// value's mapped name, so `@default(read_only)` on `read_only
    /// @map("read only")` matches a stored `'read only'` (lists too).
    #[test]
    fn an_enum_default_is_compared_as_the_value_it_stores() {
        use prax_schema::ast::AttributeValue;
        let schema = |default: &str, list: &str| {
            format!(
                "enum Role {{\n  owner\n  read_only @map(\"read only\")\n}}\n\
                 model U {{\n  id Int @id\n  role Role @default({default})\n  \
                 roles Role[] @default({list})\n}}\n"
            )
        };
        // The database's side, as introspection reads it: the stored
        // strings.
        let mut source = prax_schema::validate_schema(&schema("owner", "[owner]")).unwrap();
        let model = source.models.get_mut("U").unwrap();
        let stored = |field: &mut Field, value: AttributeValue| {
            let default = field
                .attributes
                .iter_mut()
                .find(|a| a.is("default"))
                .unwrap();
            default.args[0].value = value;
        };
        stored(
            model.fields.get_mut("role").unwrap(),
            AttributeValue::String("read only".into()),
        );
        stored(
            model.fields.get_mut("roles").unwrap(),
            AttributeValue::String("{owner,\"read only\"}".into()),
        );
        let target =
            prax_schema::validate_schema(&schema("read_only", "[owner, read_only]")).unwrap();
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        assert!(diff.is_empty(), "{:#?}", diff.alter_models);
    }

    /// A foreign key's deferrability is the relation's `deferrable:`
    /// (introspection writes the database's there): created with it,
    /// compared, so a change drops and adds the foreign key (the down
    /// restores the database's), and kept when another change rebuilds it.
    #[test]
    fn deferrability_is_declared_by_the_relation() {
        let schema = |action: &str, extra: &str| {
            prax_schema::parse_schema(&format!(
                "model Org {{\n  id Int @id\n  members Member[]\n}}\n\
                 model Member {{\n  id Int @id\n  orgId Int?\n  \
                 org Org? @relation(fields: [orgId], references: [id], onDelete: {action}, \
                 map: \"member_org_fk\"{extra})\n}}\n"
            ))
            .unwrap()
        };
        let deferred = ", deferrable: Deferred";

        // A changed action keeps the declared deferral.
        let diff = SchemaDiffer::new(schema("SetNull", deferred))
            .with_source(schema("Cascade", deferred))
            .diff()
            .unwrap();
        let member = &diff.alter_models[0];
        assert_eq!(
            member.drop_foreign_keys[0].deferrability,
            Deferrability::Deferred
        );
        assert_eq!(
            member.add_foreign_keys[0].deferrability,
            Deferrability::Deferred
        );
        let sql = crate::sql::PostgresSqlGenerator.generate(&diff);
        assert!(
            sql.up
                .contains("ON DELETE SET NULL DEFERRABLE INITIALLY DEFERRED;"),
            "{}",
            sql.up
        );
        assert!(
            sql.down
                .contains("ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED;"),
            "{}",
            sql.down
        );

        // The same deferral: nothing to do.
        let same = SchemaDiffer::new(schema("Cascade", deferred))
            .with_source(schema("Cascade", deferred))
            .diff()
            .unwrap();
        assert!(same.is_empty(), "{same:#?}");

        // Only the deferral changes: altered in place (`ALTER CONSTRAINT`,
        // which revalidates nothing), the down restores the database's.
        let alter = |clause: &str| {
            format!("ALTER TABLE \"Member\" ALTER CONSTRAINT \"member_org_fk\" {clause};")
        };
        for (from, to, up, down) in [
            (
                "",
                deferred,
                "DEFERRABLE INITIALLY DEFERRED",
                "NOT DEFERRABLE",
            ),
            (
                deferred,
                ", deferrable: Immediate",
                "DEFERRABLE INITIALLY IMMEDIATE",
                "DEFERRABLE INITIALLY DEFERRED",
            ),
            (
                deferred,
                "",
                "NOT DEFERRABLE",
                "DEFERRABLE INITIALLY DEFERRED",
            ),
        ] {
            let diff = SchemaDiffer::new(schema("Cascade", to))
                .with_source(schema("Cascade", from))
                .diff()
                .unwrap();
            let member = &diff.alter_models[0];
            assert_eq!(
                (
                    member.drop_foreign_keys.len(),
                    member.add_foreign_keys.len(),
                    member.alter_foreign_keys.len()
                ),
                (0, 0, 1),
                "{from} -> {to}"
            );
            let sql = crate::sql::PostgresSqlGenerator.generate(&diff);
            assert_eq!(sql.up.trim(), alter(up), "{from} -> {to}");
            assert_eq!(sql.down.trim(), alter(down), "{from} -> {to}");
        }

        // A deferral and an action changed together: dropped and added.
        let diff = SchemaDiffer::new(schema("SetNull", ""))
            .with_source(schema("Cascade", deferred))
            .diff()
            .unwrap();
        let member = &diff.alter_models[0];
        assert_eq!(
            (
                member.drop_foreign_keys.len(),
                member.add_foreign_keys.len(),
                member.alter_foreign_keys.len()
            ),
            (1, 1, 0)
        );

        // A new table's foreign key is created with it.
        let created = SchemaDiffer::new(schema("Cascade", ", deferrable: Immediate"))
            .diff()
            .unwrap();
        assert!(
            created
                .create_models
                .iter()
                .flat_map(|m| &m.foreign_keys)
                .all(|fk| fk.deferrability == Deferrability::Immediate)
        );
        let sql = crate::sql::PostgresSqlGenerator.generate(&created);
        assert!(
            sql.up
                .contains("ON DELETE CASCADE DEFERRABLE INITIALLY IMMEDIATE;"),
            "{}",
            sql.up
        );
        assert_eq!(
            Deferrability::from_flags(false, true),
            Deferrability::NotDeferrable
        );
    }

    #[test]
    fn test_composite_id_becomes_primary_key() {
        // A model-level @@id([a, b]) must produce a composite primary key in
        // the create-model diff. Prior to the fix, model_to_diff only looked
        // at field-level @id and silently produced an empty primary key for
        // @@id models (the motivating team_members shape).
        let schema = prax_schema::parse_schema(
            r#"
            model Membership {
                userId Int
                teamId Int

                @@id([userId, teamId])
            }
            "#,
        )
        .unwrap();
        let differ = SchemaDiffer::new(schema);
        let diff = differ.diff().unwrap();

        let model = diff
            .create_models
            .iter()
            .find(|m| m.name == "Membership")
            .expect("Membership created");
        assert_eq!(model.primary_key, vec!["userId", "teamId"]);
    }

    #[test]
    fn introspected_source_with_fk_does_not_churn() {
        // Regression: a source schema reverse-engineered from introspection
        // names each relation target by the PascalCased table name
        // (`refresh_tokens` FK → `users` → `FieldType::Model("Users")`). The
        // diff resolved *both* sides' foreign keys against the target schema,
        // where the model is `User` (not `Users`), so the source FK's
        // referenced table mis-resolved to the literal "Users" and every FK
        // (and the columns/tables around it) churned. Each side must resolve
        // against its own schema.
        use crate::introspect::{
            ColumnInfo as IC, ConstraintInfo as ICon, IntrospectionConfig, SchemaBuilder,
            TableInfo as IT,
        };
        let col = |name: &str| IC {
            name: name.to_string(),
            data_type: "text".to_string(),
            udt_name: "text".to_string(),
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
        let table = |name: &str| IT {
            name: name.to_string(),
            schema: "public".to_string(),
            table_type: "BASE TABLE".to_string(),
            comment: None,
        };
        let pk = |t: &str| ICon {
            name: format!("{t}_pkey"),
            constraint_type: "PRIMARY KEY".to_string(),
            table_name: t.to_string(),
            columns: vec!["id".to_string()],
            referenced_table: None,
            referenced_columns: None,
            on_delete: None,
            on_update: None,
            deferrability: Default::default(),
        };

        let source = SchemaBuilder::new(IntrospectionConfig::default())
            .with_tables(vec![table("users"), table("refresh_tokens")])
            .with_columns("users", vec![col("id")])
            .with_constraints("users", vec![pk("users")])
            .with_columns(
                "refresh_tokens",
                vec![col("id"), col("family_id"), col("user_id")],
            )
            .with_constraints(
                "refresh_tokens",
                vec![
                    pk("refresh_tokens"),
                    ICon {
                        name: "fk_refresh_tokens_user".to_string(),
                        constraint_type: "FOREIGN KEY".to_string(),
                        table_name: "refresh_tokens".to_string(),
                        columns: vec!["user_id".to_string()],
                        referenced_table: Some("users".to_string()),
                        referenced_columns: Some(vec!["id".to_string()]),
                        on_delete: Some("CASCADE".to_string()),
                        on_update: None,
                        deferrability: Default::default(),
                    },
                ],
            )
            .build()
            .unwrap()
            .schema;

        // Target: the same shape as a hand-written `.prax` — camelCase fields
        // and models with `@@map`, FK relation pinned to the real constraint
        // name so it matches the introspected one.
        let target = prax_schema::parse_schema(
            r#"
            model User {
                id            String        @id
                refreshTokens RefreshToken[]
                @@map("users")
            }
            model RefreshToken {
                id       String @id
                familyId String @map("family_id")
                userId   String @map("user_id")
                user     User   @relation(fields: [userId], references: [id], onDelete: Cascade, map: "fk_refresh_tokens_user")
                @@map("refresh_tokens")
            }
            "#,
        )
        .unwrap();

        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();

        assert!(
            diff.create_models.is_empty()
                && diff.drop_models.is_empty()
                && diff.alter_models.is_empty(),
            "introspected source with an FK must diff to empty against its \
             @map'd target, got create={:?} drop={:?} alter={:?}",
            diff.create_models
                .iter()
                .map(|m| &m.name)
                .collect::<Vec<_>>(),
            diff.drop_models,
            diff.alter_models,
        );
    }

    #[test]
    fn mapped_field_does_not_churn_against_introspected_column_name() {
        // Regression: an introspected source names its fields after the real
        // database columns (snake_case), while the target `.prax` pins a
        // camelCase field to that column via `@map`. Keying the field diff on
        // the field name saw `family_id` (source) and `familyId` (target) as
        // unrelated, proposing a spurious drop+add for an unchanged column.
        // Keying on the mapped column name must diff them to nothing.
        let source = prax_schema::parse_schema(
            r#"
            model RefreshToken {
                id        String @id
                family_id String

                @@map("refresh_tokens")
            }
            "#,
        )
        .unwrap();
        let target = prax_schema::parse_schema(
            r#"
            model RefreshToken {
                id       String @id
                familyId String @map("family_id")

                @@map("refresh_tokens")
            }
            "#,
        )
        .unwrap();

        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();

        assert!(
            diff.alter_models.is_empty(),
            "a @map'd field matching an introspected column must not churn, got: {:?}",
            diff.alter_models
        );
    }

    #[test]
    fn test_composite_id_respects_field_map() {
        // @@id referencing fields that carry @map must resolve to the mapped
        // column names, so the PRIMARY KEY clause references real columns.
        let schema = prax_schema::parse_schema(
            r#"
            model Membership {
                userId Int @map("user_id")
                teamId Int @map("team_id")

                @@id([userId, teamId])
            }
            "#,
        )
        .unwrap();
        let differ = SchemaDiffer::new(schema);
        let diff = differ.diff().unwrap();
        let model = diff
            .create_models
            .iter()
            .find(|m| m.name == "Membership")
            .expect("Membership created");
        assert_eq!(model.primary_key, vec!["user_id", "team_id"]);
    }

    #[test]
    fn test_field_level_id_respects_map() {
        // A single field-level @id with @map must resolve to the mapped
        // column name in the primary key.
        let schema = prax_schema::parse_schema(
            r#"
            model User {
                userId Int @id @map("user_id")
            }
            "#,
        )
        .unwrap();
        let differ = SchemaDiffer::new(schema);
        let diff = differ.diff().unwrap();
        let model = diff
            .create_models
            .iter()
            .find(|m| m.name == "User")
            .expect("User created");
        assert_eq!(model.primary_key, vec!["user_id"]);
    }

    #[test]
    fn test_schema_diff_summary() {
        let mut diff = SchemaDiff::default();
        diff.create_models.push(ModelDiff {
            name: "User".to_string(),
            table_name: "users".to_string(),
            fields: Vec::new(),
            primary_key: Vec::new(),
            primary_key_name: None,
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            checks: Vec::new(),
            comments: Vec::new(),
        });

        let summary = diff.summary();
        assert!(summary.contains("Create 1 models"));
    }

    #[test]
    fn test_schema_diff_with_views() {
        let mut diff = SchemaDiff::default();
        diff.create_views.push(ViewDiff {
            name: "UserStats".to_string(),
            view_name: "user_stats".to_string(),
            sql_query: "SELECT id, COUNT(*) FROM users GROUP BY id".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: vec![],
            ..Default::default()
        });

        assert!(!diff.is_empty());
        let summary = diff.summary();
        assert!(summary.contains("Create 1 views"));
    }

    #[test]
    fn test_schema_diff_summary_with_multiple() {
        let mut diff = SchemaDiff::default();
        diff.create_views.push(ViewDiff {
            name: "View1".to_string(),
            view_name: "view1".to_string(),
            sql_query: "SELECT 1".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: vec![],
            ..Default::default()
        });
        diff.drop_views.push("old_view".to_string());
        diff.alter_views.push(ViewDiff {
            name: "View2".to_string(),
            view_name: "view2".to_string(),
            sql_query: "SELECT 2".to_string(),
            is_materialized: true,
            refresh_interval: Some("1h".to_string()),
            fields: vec![],
            ..Default::default()
        });

        let summary = diff.summary();
        assert!(summary.contains("Create 1 views"));
        assert!(summary.contains("Drop 1 views"));
        assert!(summary.contains("Alter 1 views"));
    }

    #[test]
    fn test_view_diff_fields() {
        let view_diff = ViewDiff {
            name: "UserStats".to_string(),
            view_name: "user_stats".to_string(),
            sql_query: "SELECT id, name FROM users".to_string(),
            is_materialized: false,
            refresh_interval: None,
            fields: vec![
                ViewFieldDiff {
                    name: "id".to_string(),
                    column_name: "id".to_string(),
                    sql_type: "INTEGER".to_string(),
                    nullable: false,
                },
                ViewFieldDiff {
                    name: "name".to_string(),
                    column_name: "user_name".to_string(),
                    sql_type: "TEXT".to_string(),
                    nullable: true,
                },
            ],
            ..Default::default()
        };

        assert_eq!(view_diff.fields.len(), 2);
        assert_eq!(view_diff.fields[0].name, "id");
        assert_eq!(view_diff.fields[1].column_name, "user_name");
    }

    #[test]
    fn test_field_diff_defaults_vector_to_none() {
        // Fields created the old way still compile after the new field is added.
        let f = FieldDiff {
            name: "id".to_string(),
            column_name: "id".to_string(),
            sql_type: "INTEGER".to_string(),
            nullable: false,
            default: None,
            is_primary_key: true,
            is_auto_increment: true,
            is_unique: false,
            vector: None,
            enum_name: None,
            generated: None,
        };
        assert!(f.vector.is_none());
    }

    #[test]
    fn test_vector_column_info_populated() {
        let v = VectorColumnInfo {
            dimensions: 1536,
            element_type: VectorElementType::Float4,
            metric: VectorDistanceMetric::Cosine,
            index: Some(VectorIndexKind::Hnsw),
        };
        assert_eq!(v.dimensions, 1536);
        assert_eq!(v.element_type, VectorElementType::Float4);
        assert_eq!(v.metric, VectorDistanceMetric::Cosine);
        assert_eq!(v.index, Some(VectorIndexKind::Hnsw));
    }

    #[test]
    fn test_element_type_sql_strings() {
        assert_eq!(VectorElementType::Float2.as_sql(), "float2");
        assert_eq!(VectorElementType::Float4.as_sql(), "float4");
        assert_eq!(VectorElementType::Float8.as_sql(), "float8");
        assert_eq!(VectorElementType::Int1.as_sql(), "int1");
        assert_eq!(VectorElementType::Int2.as_sql(), "int2");
        assert_eq!(VectorElementType::Int4.as_sql(), "int4");
    }

    #[test]
    fn test_metric_sql_strings() {
        assert_eq!(VectorDistanceMetric::Cosine.as_sql(), "cosine");
        assert_eq!(VectorDistanceMetric::L2.as_sql(), "l2");
        assert_eq!(VectorDistanceMetric::InnerProduct.as_sql(), "ip");
    }

    #[test]
    fn test_index_kind_sql_strings() {
        assert_eq!(VectorIndexKind::Hnsw.as_sql(), "hnsw");
    }

    fn model_with_fks(name: &str, refs: &[&str]) -> ModelDiff {
        ModelDiff {
            name: name.to_string(),
            table_name: name.to_string(),
            fields: Vec::new(),
            primary_key: vec!["id".to_string()],
            primary_key_name: None,
            indexes: Vec::new(),
            unique_constraints: Vec::new(),
            foreign_keys: refs
                .iter()
                .enumerate()
                .map(|(i, target)| ForeignKeyDiff {
                    constraint_name: format!("{}_fk_{}", name, i),
                    columns: vec![format!("{}_id", target)],
                    referenced_table: (*target).to_string(),
                    referenced_columns: vec!["id".to_string()],
                    on_delete: None,
                    on_update: None,
                    deferrability: Default::default(),
                })
                .collect(),
            checks: Vec::new(),
            comments: Vec::new(),
        }
    }

    #[test]
    fn ordered_create_models_emits_referenced_tables_first() {
        // Mirrors the regression: tracks/playlists reference sync_sources,
        // but sync_sources was inserted last by HashMap iteration order.
        let mut diff = SchemaDiff::default();
        diff.create_models
            .push(model_with_fks("tracks", &["sync_sources"]));
        diff.create_models
            .push(model_with_fks("playlists", &["sync_sources"]));
        diff.create_models.push(model_with_fks("sync_sources", &[]));

        let ordered: Vec<&str> = diff
            .ordered_create_models()
            .iter()
            .map(|m| m.table_name.as_str())
            .collect();

        let pos = |name: &str| ordered.iter().position(|n| *n == name).unwrap();
        assert!(pos("sync_sources") < pos("tracks"));
        assert!(pos("sync_sources") < pos("playlists"));
        assert_eq!(ordered.len(), 3);
    }

    #[test]
    fn ordered_create_models_ignores_self_references() {
        let mut diff = SchemaDiff::default();
        diff.create_models.push(model_with_fks("nodes", &["nodes"]));
        let ordered = diff.ordered_create_models();
        assert_eq!(ordered.len(), 1);
        assert_eq!(ordered[0].table_name, "nodes");
    }

    #[test]
    fn ordered_create_models_ignores_external_references() {
        // FK to a table not in this batch (already exists) should not block.
        let mut diff = SchemaDiff::default();
        diff.create_models
            .push(model_with_fks("orders", &["users"]));
        let ordered = diff.ordered_create_models();
        assert_eq!(ordered.len(), 1);
        assert_eq!(ordered[0].table_name, "orders");
    }

    #[test]
    fn ordered_create_models_handles_cycles_without_dropping_models() {
        let mut diff = SchemaDiff::default();
        diff.create_models.push(model_with_fks("a", &["b"]));
        diff.create_models.push(model_with_fks("b", &["a"]));
        let ordered = diff.ordered_create_models();
        assert_eq!(ordered.len(), 2);
    }

    #[test]
    fn ordered_create_models_handles_chain() {
        let mut diff = SchemaDiff::default();
        diff.create_models.push(model_with_fks("c", &["b"]));
        diff.create_models.push(model_with_fks("b", &["a"]));
        diff.create_models.push(model_with_fks("a", &[]));

        let ordered: Vec<&str> = diff
            .ordered_create_models()
            .iter()
            .map(|m| m.table_name.as_str())
            .collect();
        assert_eq!(ordered, vec!["a", "b", "c"]);
    }

    #[test]
    fn test_enum_added_variant_produces_alter_enums() {
        let source = prax_schema::validate_schema(
            r#"
            enum Status { active pending }
            model Task {
                id     Int    @id
                status Status
            }
            "#,
        )
        .unwrap();
        let target = prax_schema::validate_schema(
            r#"
            enum Status { active pending cancelled }
            model Task {
                id     Int    @id
                status Status
            }
            "#,
        )
        .unwrap();

        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();

        assert_eq!(diff.alter_enums.len(), 1);
        assert_eq!(diff.alter_enums[0].name, "Status");
        assert_eq!(
            diff.alter_enums[0].add_values,
            vec!["cancelled".to_string()]
        );
        assert!(diff.alter_enums[0].remove_values.is_empty());
        assert!(diff.create_enums.is_empty());
        assert!(diff.drop_enums.is_empty());
    }

    /// An enum's values are the values the database stores: a variant's
    /// `@map`, else its name. The type is created with them, a default
    /// names one, and a database whose labels are those values (as
    /// introspection reads them) has nothing to change.
    #[test]
    fn enum_values_are_created_and_compared_as_stored() {
        let schema = "enum Status {\n  ACTIVE @map(\"active\")\n  INACTIVE @map(\"inactive\")\n}\n\
                      model Task {\n  id Int @id\n  status Status @default(ACTIVE)\n}\n";
        let target = prax_schema::validate_schema(schema).unwrap();
        let created = SchemaDiffer::new(target.clone()).diff().unwrap();
        assert_eq!(created.create_enums[0].values, vec!["active", "inactive"]);
        let sql = crate::sql::PostgresSqlGenerator.generate(&created);
        assert!(
            sql.up
                .contains("CREATE TYPE \"Status\" AS ENUM ('active', 'inactive');"),
            "{}",
            sql.up
        );
        assert!(sql.up.contains("DEFAULT 'active'"), "{}", sql.up);

        // The database as introspection reads it: labels `active` and
        // `inactive`, each a variant of its own name.
        let source = prax_schema::validate_schema(
            "enum Status {\n  active\n  inactive\n}\n\
             model Task {\n  id Int @id\n  status Status @default(active)\n}\n",
        )
        .unwrap();
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        assert!(diff.alter_enums.is_empty(), "{:#?}", diff.alter_enums);
        assert!(diff.is_empty(), "{diff:#?}");
    }

    /// A variant whose stored value changes (a `@map` added, changed or
    /// removed) is the database label renamed, not a value added (which
    /// PostgreSQL cannot remove again) and one left behind: paired with
    /// the database's label of its name, or else of its place.
    #[test]
    fn a_variant_whose_stored_value_changes_is_renamed() {
        let enum_schema = |variants: &str| {
            prax_schema::validate_schema(&format!(
                "enum Mood {{\n{variants}\n}}\nmodel M {{\n  id Int @id\n  mood Mood\n}}\n"
            ))
            .unwrap()
        };
        // Created by `dev` without `@map`: the labels are the names.
        let diff = SchemaDiffer::new(enum_schema("  HAPPY @map(\"happy\")\n  SAD\n  OTHER"))
            .with_source(enum_schema("  HAPPY\n  SAD\n  OTHER"))
            .diff()
            .unwrap();
        assert_eq!(diff.alter_enums.len(), 1, "{:#?}", diff.alter_enums);
        let alter = &diff.alter_enums[0];
        assert_eq!(
            alter.rename_values,
            vec![("HAPPY".to_string(), "happy".to_string())]
        );
        assert!(alter.add_values.is_empty() && alter.remove_values.is_empty());
        let sql = crate::sql::PostgresSqlGenerator.generate(&diff);
        assert_eq!(
            sql.up.trim(),
            "ALTER TYPE \"Mood\" RENAME VALUE 'HAPPY' TO 'happy';",
            "{}",
            sql.up
        );
        assert_eq!(
            sql.down.trim(),
            "ALTER TYPE \"Mood\" RENAME VALUE 'happy' TO 'HAPPY';",
            "{}",
            sql.down
        );
        assert!(sql.irreversible.is_empty(), "{:?}", sql.irreversible);

        // A changed `@map` on a variant whose name is unchanged: the
        // database's label, introspected under a name derived from it
        // (`active`), is the schema's `Active`.
        let diff = SchemaDiffer::new(enum_schema(
            "  Active @map(\"act\")\n  Inactive @map(\"inactive\")",
        ))
        .with_source(enum_schema("  active\n  inactive"))
        .diff()
        .unwrap();
        assert_eq!(
            diff.alter_enums[0].rename_values,
            vec![("active".to_string(), "act".to_string())]
        );
        assert!(diff.alter_enums[0].add_values.is_empty());
        assert!(diff.alter_enums[0].remove_values.is_empty());
        // A value added at the end is still added.
        let diff = SchemaDiffer::new(enum_schema("  Happy\n  Sad\n  Other @map(\"it's\")"))
            .with_source(enum_schema("  Happy\n  Sad"))
            .diff()
            .unwrap();
        assert_eq!(diff.alter_enums[0].add_values, vec!["it's"]);
        assert!(diff.alter_enums[0].rename_values.is_empty());
        let sql = crate::sql::PostgresSqlGenerator.generate(&diff);
        assert!(
            sql.up
                .contains("ALTER TYPE \"Mood\" ADD VALUE IF NOT EXISTS 'it''s';"),
            "{}",
            sql.up
        );
    }

    /// An enum is the database type it maps to (`@@map`): introspection
    /// names the type `user_role` `UserRole`, the schema calls it `Role`,
    /// and they are the same enum. Nothing changes; a variant added is an
    /// `ALTER TYPE "user_role"`, and an enum the schema drops is dropped by
    /// its database name.
    #[test]
    fn enums_are_matched_by_their_database_name() {
        let introspected = prax_schema::validate_schema(
            "enum UserRole {\n  USER\n  ADMIN\n  @@map(\"user_role\")\n}\n\
             enum OrderStatusEnum {\n  PENDING\n  @@map(\"order_status_enum\")\n}\n\
             model Account {\n  id Int @id\n  role UserRole @default(USER)\n  \
             status OrderStatusEnum\n}\n",
        )
        .unwrap();
        let schema = |roles: &str| {
            prax_schema::validate_schema(&format!(
                "enum Role {{\n{roles}\n  @@map(\"user_role\")\n}}\n\
                 enum OrderStatus {{\n  PENDING\n  @@map(\"order_status_enum\")\n}}\n\
                 model Account {{\n  id Int @id\n  role Role @default(USER)\n  \
                 status OrderStatus\n}}\n"
            ))
            .unwrap()
        };
        let diff = SchemaDiffer::new(schema("  USER\n  ADMIN"))
            .with_source(introspected.clone())
            .diff()
            .unwrap();
        assert!(diff.is_empty(), "{diff:#?}");

        let diff = SchemaDiffer::new(schema("  USER\n  ADMIN\n  MEMBER"))
            .with_source(introspected.clone())
            .diff()
            .unwrap();
        assert!(
            diff.create_enums.is_empty() && diff.drop_enums.is_empty(),
            "{diff:#?}"
        );
        assert_eq!(diff.alter_enums.len(), 1, "{diff:#?}");
        assert_eq!(diff.alter_enums[0].name, "user_role");
        assert_eq!(diff.alter_enums[0].add_values, vec!["MEMBER"]);

        // The source's enum the schema no longer has is dropped by its
        // database name.
        let without_status = prax_schema::validate_schema(
            "enum Role {\n  USER\n  ADMIN\n  @@map(\"user_role\")\n}\n\
             model Account {\n  id Int @id\n  role Role @default(USER)\n}\n",
        )
        .unwrap();
        let diff = SchemaDiffer::new(without_status)
            .with_source(introspected)
            .diff()
            .unwrap();
        assert_eq!(diff.drop_enums, vec!["order_status_enum".to_string()]);
        assert!(diff.create_enums.is_empty() && diff.alter_enums.is_empty());
    }

    /// A variant replaced by a different one in the same place is a
    /// value removed and one added, never a rename: renaming the label
    /// would silently relabel every row holding the old value.
    #[test]
    fn a_replaced_variant_is_removed_and_added_not_renamed() {
        let enum_schema = |variants: &str| {
            prax_schema::validate_schema(&format!(
                "enum Role {{\n{variants}\n}}\nmodel M {{\n  id Int @id\n  role Role\n}}\n"
            ))
            .unwrap()
        };
        let diff = SchemaDiffer::new(enum_schema("  USER\n  OWNER\n  GUEST"))
            .with_source(enum_schema("  USER\n  ADMIN\n  GUEST"))
            .diff()
            .unwrap();
        let alter = &diff.alter_enums[0];
        assert!(alter.rename_values.is_empty(), "{alter:#?}");
        assert_eq!(alter.add_values, vec!["OWNER"]);
        assert_eq!(alter.remove_values, vec!["ADMIN"]);
        let sql = crate::sql::PostgresSqlGenerator.generate(&diff);
        assert!(!sql.up.contains("RENAME VALUE"), "{}", sql.up);

        // A mapped variant replaced in the same place by another mapped
        // one (the database's `Very_Sad`, the schema's `Sad`) is not paired
        // by its place either.
        let diff = SchemaDiffer::new(enum_schema("  Happy\n  Sad @map(\"very sad\")"))
            .with_source(enum_schema("  Happy\n  Very_Sad @map(\"Very Sad\")"))
            .diff()
            .unwrap();
        let alter = &diff.alter_enums[0];
        assert!(alter.rename_values.is_empty(), "{alter:#?}");
        assert_eq!(alter.add_values, vec!["very sad"]);
        assert_eq!(alter.remove_values, vec!["Very Sad"]);

        // A variant removed and a different one added at the same index,
        // with another added at the end.
        let diff = SchemaDiffer::new(enum_schema("  LOW\n  URGENT\n  HIGH\n  CRITICAL"))
            .with_source(enum_schema("  LOW\n  MEDIUM\n  HIGH"))
            .diff()
            .unwrap();
        let alter = &diff.alter_enums[0];
        assert!(alter.rename_values.is_empty(), "{alter:#?}");
        assert_eq!(alter.add_values, vec!["URGENT", "CRITICAL"]);
        assert_eq!(alter.remove_values, vec!["MEDIUM"]);
    }

    #[test]
    fn test_model_index_changes_produce_add_drop_indexes() {
        let source = prax_schema::validate_schema(
            r#"
            model Post {
                id        Int    @id
                title     String
                author_id Int
                slug      String

                @@map("posts")
                @@index([author_id])
                @@index([title])
            }
            "#,
        )
        .unwrap();
        let target = prax_schema::validate_schema(
            r#"
            model Post {
                id        Int    @id
                title     String
                author_id Int
                slug      String

                @@map("posts")
                @@index([author_id])
                @@index([slug])
            }
            "#,
        )
        .unwrap();

        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();

        assert_eq!(diff.alter_models.len(), 1);
        let alter = &diff.alter_models[0];
        assert_eq!(alter.add_indexes.len(), 1);
        assert_eq!(alter.add_indexes[0].name, "idx_posts_slug");
        assert_eq!(alter.add_indexes[0].columns, vec!["slug".to_string()]);
        assert!(!alter.add_indexes[0].unique);
        let dropped: Vec<&str> = alter.drop_indexes.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(dropped, vec!["idx_posts_title"]);
    }

    #[test]
    fn test_field_default_change_produces_old_new_defaults() {
        let source = prax_schema::validate_schema(
            r#"
            model Widget {
                id     Int @id
                rating Int @default(0)
            }
            "#,
        )
        .unwrap();
        let target = prax_schema::validate_schema(
            r#"
            model Widget {
                id     Int @id
                rating Int @default(5)
            }
            "#,
        )
        .unwrap();

        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();

        assert_eq!(diff.alter_models.len(), 1);
        let alter_fields = &diff.alter_models[0].alter_fields;
        assert_eq!(alter_fields.len(), 1);
        assert_eq!(alter_fields[0].name, "rating");
        assert_eq!(alter_fields[0].old_default, Some("0".to_string()));
        assert_eq!(alter_fields[0].new_default, Some("5".to_string()));
        assert!(alter_fields[0].old_type.is_none());
        // old_nullable is always populated so full-definition ALTER
        // generators (MySQL/MSSQL) can preserve nullability.
        assert_eq!(alter_fields[0].old_nullable, Some(false));
        assert!(alter_fields[0].new_nullable.is_none());
    }

    #[test]
    fn test_view_with_top_level_raw_sql_produces_create_view() {
        // Mirrors examples/schema.prax: the view's SQL lives in a top-level
        // @@sql definition named after the view's @@map name.
        let schema = prax_schema::validate_schema(
            r#"
            view PostStats {
                post_id       Int @unique
                comment_count Int

                @@map("post_stats_view")
            }

            @@sql("post_stats_view", """
                CREATE OR REPLACE VIEW post_stats_view AS
                SELECT
                    p.id as post_id,
                    COUNT(DISTINCT c.id) as comment_count
                FROM posts p
                LEFT JOIN comments c ON c.post_id = p.id
                GROUP BY p.id
            """)
            "#,
        )
        .unwrap();

        let diff = SchemaDiffer::new(schema).diff().unwrap();

        assert_eq!(diff.create_views.len(), 1);
        let view = &diff.create_views[0];
        assert_eq!(view.name, "PostStats");
        assert_eq!(view.view_name, "post_stats_view");
        assert!(
            // The statement around it is prax's.
            view.sql_query.trim_start().starts_with("SELECT"),
            "actual: {}",
            view.sql_query
        );
        assert_eq!(view.fields.len(), 2);
    }

    /// Views are matched by database name (a source read from the
    /// database names them so), their SQL compared whitespace aside;
    /// dropped ones are listed before the ones they read, and a kept view
    /// reading an altered one is recreated with it.
    #[test]
    fn test_views_by_database_name_in_dependency_order() {
        let view = |name: &str, map: &str, sql: &str| {
            format!(
                "view {name} {{\n  id Int @unique\n  @@map(\"{map}\")\n  @@sql(\"{sql}\")\n}}\n"
            )
        };
        let source = prax_schema::parse_schema(&format!(
            "{}{}{}{}{}",
            view("a_view", "a_view", "SELECT id FROM t"),
            view("b_view", "b_view", "SELECT id FROM a_view"),
            view("kept", "kept", "SELECT  id\n FROM t"),
            view("reads_kept", "reads_kept", "SELECT id FROM kept"),
            view("changed", "changed", "SELECT id FROM t"),
        ))
        .unwrap();
        let target = prax_schema::parse_schema(&format!(
            "{}{}{}",
            view("Kept", "kept", "SELECT id FROM t"),
            view("ReadsChanged", "reads_kept", "SELECT id FROM kept"),
            view("Changed", "changed", "SELECT id FROM t WHERE id > 1"),
        ))
        .unwrap();
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        assert!(diff.create_views.is_empty(), "{:?}", diff.create_views);
        assert_eq!(diff.drop_views, ["b_view", "a_view"]);
        let altered: Vec<&str> = diff
            .alter_views
            .iter()
            .map(|v| v.view_name.as_str())
            .collect();
        assert_eq!(altered, ["changed"]);

        // A kept view reading an altered one is recreated too.
        let source = prax_schema::parse_schema(&format!(
            "{}{}",
            view("base", "base", "SELECT id FROM t"),
            view("top", "top", "SELECT id FROM base"),
        ))
        .unwrap();
        let target = prax_schema::parse_schema(&format!(
            "{}{}",
            view("Top", "top", "SELECT id FROM base"),
            view("Base", "base", "SELECT id FROM t WHERE id > 0"),
        ))
        .unwrap();
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        let altered: Vec<&str> = diff
            .alter_views
            .iter()
            .map(|v| v.view_name.as_str())
            .collect();
        assert_eq!(altered, ["base", "top"]);
    }

    /// The database's dependencies (`pg_depend`) of the existing views,
    /// as `(view, relation, column)`.
    fn view_dependencies(deps: &[(&str, &str, Option<&str>)]) -> Vec<ViewDependency> {
        deps.iter()
            .map(|(view, relation, column)| ViewDependency {
                view: (*view).to_string(),
                relation: (*relation).to_string(),
                column: column.map(str::to_string),
            })
            .collect()
    }

    /// A view on `people` (`@@map`), materialized or not.
    fn people_view(name: &str, sql: &str, materialized: bool) -> String {
        let kind = if materialized {
            "  @@materialized\n"
        } else {
            ""
        };
        format!(
            "view {name} {{\n  id Int @unique\n  @@map(\"{name}\")\n{kind}  @@sql(\"{sql}\")\n}}\n"
        )
    }

    /// A view's drift is decided on PostgreSQL's definitions: the
    /// schema's SQL rendered by PostgreSQL (a temporary view) against the
    /// database's current one. prax's record in the view's comment is only
    /// a cache: missing, replaced or stale (a major upgrade, an enum value
    /// renamed, reprinting the definition), it never recreates the view
    /// when the definitions match; the record is written again (its
    /// comment text kept). A definition that differs recreates it, and
    /// without PostgreSQL's form of the schema's SQL (offline) the SQL is
    /// compared as written.
    #[test]
    fn test_view_drift_compares_postgres_definitions() {
        let sql = "SELECT id FROM people";
        let viewdef = " SELECT id\n   FROM app.people;";
        let people = "model Person {\n  id Int @id\n  @@map(\"people\")\n}\n";
        let target =
            prax_schema::parse_schema(&format!("{people}{}", people_view("ids", sql, false)))
                .unwrap();
        // The database's view: its definition as read (the record's SQL
        // when the record is current, else PostgreSQL's).
        let source = |definition: &str| {
            let mut schema =
                prax_schema::parse_schema(&format!("{people}{}", people_view("ids", "x", false)))
                    .unwrap();
            let view = schema.views.values_mut().next().unwrap();
            view.attributes.retain(|a| !a.is("sql"));
            view.attributes.push(prax_schema::ast::Attribute::new(
                prax_schema::ast::Ident::new("sql", view.span),
                vec![prax_schema::ast::AttributeArg::positional(
                    prax_schema::ast::AttributeValue::String(definition.to_string()),
                    view.span,
                )],
                view.span,
            ));
            schema
        };
        let definition = ViewDefinition {
            view: "ids".to_string(),
            viewdef: viewdef.to_string(),
        };
        let request = CanonicalRequest {
            kind: CanonicalKind::View {
                view: "ids".to_string(),
            },
            expression: sql.to_string(),
        };
        let mut forms = CanonicalForms::new();
        forms.insert(&request, viewdef);
        let diff = |source: Schema, forms: &CanonicalForms| {
            SchemaDiffer::new(target.clone())
                .with_source(source)
                .with_view_definitions(vec![definition.clone()])
                .with_canonical_forms(forms.clone())
                .diff()
                .unwrap()
        };
        // The record missing (or replaced by someone's comment): the
        // definitions match, so only the record is written.
        let restored = diff(source(viewdef), &forms);
        assert!(
            restored.alter_views.is_empty(),
            "{:?}",
            restored.alter_views
        );
        let recorded: Vec<&str> = restored
            .record_views
            .iter()
            .map(|v| v.view_name.as_str())
            .collect();
        assert_eq!(recorded, ["ids"]);
        assert!(!restored.is_empty());
        // The SQL the same as written (the record current, or the schema's
        // SQL PostgreSQL's definition, as pulled): nothing.
        let current = diff(source(sql), &forms);
        assert!(current.is_empty(), "{}", current.summary());
        // PostgreSQL's definition changed (by hand): recreated.
        let mut other = CanonicalForms::new();
        other.insert(&request, " SELECT 1 AS id;");
        let changed = diff(source(viewdef), &other);
        assert_eq!(changed.alter_views.len(), 1);
        assert!(changed.record_views.is_empty());
        // Offline (no PostgreSQL form): compared as written, recreated.
        let offline = diff(source(viewdef), &CanonicalForms::new());
        assert_eq!(offline.alter_views.len(), 1);
        // The SQL the same as written, but PostgreSQL's form of it is no
        // longer the database's definition (a `SELECT *` the table has
        // columns for now that the view, created before, does not):
        // recreated. Offline it is the same.
        let expanded = diff(source(sql), &other);
        assert_eq!(expanded.alter_views.len(), 1, "{}", expanded.summary());
        assert!(expanded.record_views.is_empty());
        assert!(diff(source(sql), &CanonicalForms::new()).is_empty());
        // The schema asks for PostgreSQL's form of every view's SQL, the
        // same as written or not.
        assert_eq!(
            canonical_requests(&source(viewdef), &target),
            std::slice::from_ref(&request)
        );
        assert_eq!(canonical_requests(&source(sql), &target), [request]);
        // A schema without views (and no default or predicate differing)
        // asks for nothing.
        let tables = prax_schema::parse_schema(people).unwrap();
        assert!(canonical_requests(&tables, &tables).is_empty());
    }

    /// A declared view's fields are checked against the columns
    /// PostgreSQL gives the view (its SQL rendered through a temporary
    /// view): a field the view does not produce is an error naming the
    /// view and the field; a column it produces that no field declares is
    /// a warning. A view reading another view the migration recreates is
    /// not checked; nor is one whose columns are not known.
    #[test]
    fn test_view_fields_are_checked_against_the_views_columns() {
        let people = "model Person {\n  id Int @id\n  age Int\n  @@map(\"people\")\n}\n";
        let view = |name: &str, fields: &str, sql: &str| {
            format!("view {name} {{\n{fields}  @@map(\"{name}\")\n  @@sql(\"{sql}\")\n}}\n")
        };
        let star = "SELECT * FROM people";
        let schema = |views: &str| prax_schema::parse_schema(&format!("{people}{views}")).unwrap();
        let viewdef = " SELECT people.id,\n    people.age\n   FROM app.people;";
        let forms = |views: &[(&str, &str, &str, &[&str])]| {
            let mut forms = CanonicalForms::new();
            for (name, sql, def, columns) in views {
                let request = CanonicalRequest {
                    kind: CanonicalKind::View {
                        view: name.to_string(),
                    },
                    expression: sql.to_string(),
                };
                forms.insert(&request, *def);
                forms
                    .insert_view_columns(&request, columns.iter().map(|c| c.to_string()).collect());
            }
            forms
        };
        let definitions = |names: &[&str]| {
            names
                .iter()
                .map(|n| ViewDefinition {
                    view: n.to_string(),
                    viewdef: viewdef.to_string(),
                })
                .collect::<Vec<_>>()
        };
        let declared = "  id Int @unique\n  age Int\n  nick String? @map(\"nick_name\")\n";
        let source = schema(&view("adults", "  id Int @unique\n  age Int\n", star));
        let target = schema(&view("adults", declared, star));
        let differ = |forms: CanonicalForms| {
            SchemaDiffer::new(target.clone())
                .with_source(source.clone())
                .with_view_definitions(definitions(&["adults"]))
                .with_canonical_forms(forms)
                .diff()
        };
        let err = differ(forms(&[("adults", star, viewdef, &["id", "age"])]))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "view \"adults\" declares field \"nick\" (column \"nick_name\"), which its SQL \
                 does not produce (it produces id, age)"
            ),
            "{err}"
        );
        // Produced (the migration adds the column the view expands to).
        let ok = differ(forms(&[(
            "adults",
            star,
            " other;",
            &["id", "age", "nick_name"],
        )]))
        .unwrap();
        assert_eq!(ok.alter_views.len(), 1);
        assert!(ok.warnings.is_empty(), "{:?}", ok.warnings);
        // A produced column no field declares: a warning when the view is
        // recreated, nothing when it is kept.
        let fewer = schema(&view("adults", "  id Int @unique\n", star));
        let warned = |def: &str| {
            SchemaDiffer::new(fewer.clone())
                .with_source(source.clone())
                .with_view_definitions(definitions(&["adults"]))
                .with_canonical_forms(forms(&[("adults", star, def, &["id", "age"])]))
                .diff()
                .unwrap()
        };
        let recreated = warned(" other;");
        assert_eq!(recreated.alter_views.len(), 1);
        assert_eq!(
            recreated.warnings,
            [
                "view \"adults\" produces column \"age\", which the schema does not declare (the \
              generated client does not read it)"
            ]
        );
        let kept = warned(viewdef);
        assert!(kept.is_empty(), "{}", kept.summary());
        assert!(kept.warnings.is_empty(), "{:?}", kept.warnings);
        // Offline (no columns known): not checked.
        let offline = SchemaDiffer::new(target.clone())
            .with_source(source.clone())
            .diff()
            .unwrap();
        assert!(offline.warnings.is_empty(), "{:?}", offline.warnings);
        // A view reading one the migration recreates: not checked.
        let upper = "SELECT * FROM adults";
        let chained = |adults_sql: &str| {
            schema(&format!(
                "{}{}",
                view("adults", "  id Int @unique\n  age Int\n", adults_sql),
                view("top", declared, upper)
            ))
        };
        let recreated = SchemaDiffer::new(chained("SELECT id, age FROM people"))
            .with_source(chained(star))
            .with_view_definitions(definitions(&["adults", "top"]))
            .with_canonical_forms(forms(&[
                (
                    "adults",
                    "SELECT id, age FROM people",
                    " changed;",
                    &["id", "age"],
                ),
                ("top", upper, viewdef, &["id", "age"]),
            ]))
            .diff()
            .unwrap();
        let mut altered: Vec<&str> = recreated
            .alter_views
            .iter()
            .map(|v| v.view_name.as_str())
            .collect();
        altered.sort_unstable();
        assert_eq!(altered, ["adults", "top"]);
    }

    /// Canonical forms of existing views: `(name, sql, definition,
    /// columns over the changed tables, columns unknown)`; each has the
    /// columns `id`, `age` in the database.
    fn view_forms(views: &[(&str, &str, &str, &[&str], bool)]) -> CanonicalForms {
        let mut forms = CanonicalForms::new();
        for (name, sql, def, columns, unknown) in views {
            let request = CanonicalRequest {
                kind: CanonicalKind::View {
                    view: name.to_string(),
                },
                expression: sql.to_string(),
            };
            forms.insert(&request, *def);
            forms.insert_view_columns(&request, columns.iter().map(|c| c.to_string()).collect());
            forms.insert_current_view_columns(&request, vec!["id".into(), "age".into()]);
            if *unknown {
                forms.insert_view_columns_unknown(&request);
            }
        }
        forms
    }

    /// Whether a view is recreated is decided on its definition over the
    /// tables as they are and, apart, on its columns over the tables as
    /// the migration leaves them: a view naming its columns keeps its
    /// definition and its columns when its table gains one, and is left
    /// alone; a `SELECT *` gets the new column, and is recreated. A `*`
    /// reading a changed table by a schema-qualified name (its columns
    /// not known) is recreated and its fields are not checked; without a
    /// `*`, its columns are its table's as it is. Offline, columns are
    /// not compared.
    #[test]
    fn test_view_columns_decide_recreation_apart_from_definitions() {
        let schema = |nick: &str, fields: &str, sql: &str| {
            prax_schema::parse_schema(&format!(
                "model Person {{\n  id Int @id\n  age Int\n{nick}  @@map(\"people\")\n}}\n\
                 view adults {{\n  id Int @unique\n  age Int\n{fields}  @@map(\"adults\")\n  \
                 @@sql(\"{sql}\")\n}}\n"
            ))
            .unwrap()
        };
        let def = " SELECT id,\n    age\n   FROM app.people;";
        let differ = |sql: &str, fields: &str, forms: CanonicalForms, definitions: bool| {
            let mut differ = SchemaDiffer::new(schema("  nick String?\n", fields, sql))
                .with_source(schema("", "", sql))
                .with_canonical_forms(forms);
            if definitions {
                differ = differ.with_view_definitions(vec![ViewDefinition {
                    view: "adults".to_string(),
                    viewdef: def.to_string(),
                }]);
            }
            differ.diff()
        };
        let names = |diff: &SchemaDiff| -> Vec<String> {
            diff.alter_views
                .iter()
                .map(|v| v.view_name.clone())
                .collect()
        };
        // Explicit columns: same definition, same columns.
        let explicit = "SELECT id, age FROM people";
        let kept = differ(
            explicit,
            "",
            view_forms(&[("adults", explicit, def, &["id", "age"], false)]),
            true,
        )
        .unwrap();
        assert!(names(&kept).is_empty(), "{}", kept.summary());
        assert!(kept.record_views.is_empty());
        // `SELECT *`: the same definition over the table as it is, a new
        // column over the copy.
        let star = "SELECT * FROM people";
        let star_forms = || view_forms(&[("adults", star, def, &["id", "age", "nick"], false)]);
        let recreated = differ(star, "  nick String?\n", star_forms(), true).unwrap();
        assert_eq!(names(&recreated), ["adults"]);
        assert!(recreated.warnings.is_empty(), "{:?}", recreated.warnings);
        assert!(recreated.alter_views[0].previous.is_some());
        // Offline: no definitions, columns not compared.
        assert!(
            names(&differ(star, "", star_forms(), false).unwrap()).is_empty(),
            "offline"
        );
        // A schema-qualified `*`: columns unknown, recreated, fields not
        // checked (`nick` is declared, the columns read do not have it).
        let qualified = "SELECT * FROM app.people";
        let unknown = differ(
            qualified,
            "  nick String?\n",
            view_forms(&[("adults", qualified, def, &["id", "age"], true)]),
            true,
        )
        .unwrap();
        assert_eq!(names(&unknown), ["adults"]);
        // Without a `*`, its columns are its table's: kept, and checked.
        let qualified = "SELECT id, age FROM app.people";
        let forms = || view_forms(&[("adults", qualified, def, &["id", "age"], true)]);
        assert!(names(&differ(qualified, "", forms(), true).unwrap()).is_empty());
        let err = differ(qualified, "  nick String?\n", forms(), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("declares field \"nick\""), "{err}");
    }

    /// A column the migration drops from a table a recreated view reads is
    /// not reported as a column the view produces that the schema does
    /// not declare (the copy the view's columns are read over keeps it).
    #[test]
    fn test_a_dropped_column_is_not_reported_as_produced() {
        let schema = |age: &str, sql: &str| {
            prax_schema::parse_schema(&format!(
                "model Person {{\n  id Int @id\n{age}  @@map(\"people\")\n}}\n\
                 view adults {{\n  id Int @unique\n{age}  @@map(\"adults\")\n  \
                 @@sql(\"{sql}\")\n}}\n"
            ))
            .unwrap()
        };
        let old = "SELECT * FROM people";
        let new = "SELECT * FROM people WHERE id > 0";
        let diff = SchemaDiffer::new(schema("", new))
            .with_source(schema("  age Int\n", old))
            .with_view_definitions(vec![ViewDefinition {
                view: "adults".to_string(),
                viewdef: " SELECT id,\n    age\n   FROM app.people;".to_string(),
            }])
            .with_canonical_forms(view_forms(&[(
                "adults",
                new,
                " other;",
                &["id", "age"],
                false,
            )]))
            .diff()
            .unwrap();
        assert_eq!(diff.alter_views.len(), 1);
        assert_eq!(diff.alter_models[0].drop_fields, ["age"]);
        assert!(diff.warnings.is_empty(), "{:?}", diff.warnings);
        // A column it produces that is not dropped is still reported.
        let kept = SchemaDiffer::new(schema("", new))
            .with_source(schema("  age Int\n", old))
            .with_view_definitions(vec![ViewDefinition {
                view: "adults".to_string(),
                viewdef: " SELECT id\n   FROM app.people;".to_string(),
            }])
            .with_canonical_forms(view_forms(&[(
                "adults",
                new,
                " other;",
                &["id", "age", "nick"],
                false,
            )]))
            .diff()
            .unwrap();
        assert_eq!(
            kept.warnings,
            [
                "view \"adults\" produces column \"nick\", which the schema does not declare \
              (the generated client does not read it)"
            ]
        );
    }

    /// A declared `SELECT *` view reading a column the schema drops, its
    /// SQL not naming it and its fields not declaring it, is recreated
    /// (reached by the drop: held back with it without
    /// `--allow-destructive`); one whose SQL names the column, or whose
    /// fields still declare it, or reading a table dropped, is refused.
    #[test]
    fn test_a_select_star_view_follows_a_dropped_column() {
        let schema = |age: &str, fields: &str, sql: &str| {
            prax_schema::parse_schema(&format!(
                "model Person {{\n  id Int @id\n{age}  @@map(\"people\")\n}}\n\
                 view adults {{\n  id Int @unique\n{fields}  @@map(\"adults\")\n  \
                 @@sql(\"{sql}\")\n}}\n"
            ))
            .unwrap()
        };
        let differ = |sql: &str, fields: &str| {
            SchemaDiffer::new(schema("", fields, sql))
                .with_source(schema("  age Int\n", "  age Int\n", sql))
                .with_view_dependencies(view_dependencies(&[
                    ("adults", "people", Some("id")),
                    ("adults", "people", Some("age")),
                ]))
                .diff()
        };
        let diff = differ("SELECT * FROM people", "").unwrap();
        assert_eq!(diff.alter_views.len(), 1);
        assert_eq!(
            diff.alter_views[0].reached_by,
            [ViewReach::Column {
                table: "people".to_string(),
                column: "age".to_string(),
            }]
        );
        assert_eq!(diff.alter_models[0].drop_fields, ["age"]);
        for (sql, fields) in [
            ("SELECT *, age + 1 AS next FROM people", ""),
            ("SELECT id, age FROM people", ""),
            ("SELECT * FROM people", "  age Int\n"),
        ] {
            let err = differ(sql, fields).unwrap_err().to_string();
            assert!(
                err.contains(
                    "view \"adults\" reads column \"age\" of table \"people\", which the \
                     schema drops"
                ),
                "{sql}: {err}"
            );
        }
    }

    /// PostgreSQL's form is worth a word when it was needed: a default or
    /// a predicate, a new view, a view whose SQL differs as written, or a
    /// column added to a table a view reads; not for views as written
    /// with nothing reaching them.
    #[test]
    fn test_canonical_comparison_needed() {
        let schema = |sql: &str, pets: &str| {
            prax_schema::parse_schema(&format!(
                "model Person {{\n  id Int @id\n  @@map(\"people\")\n}}\n\
                 model Pet {{\n  id Int @id\n{pets}  @@map(\"pets\")\n}}\n{}",
                people_view("ids", sql, false)
            ))
            .unwrap()
        };
        let sql = "SELECT id FROM people";
        let source = schema(sql, "");
        let deps = view_dependencies(&[("ids", "people", Some("id"))]);
        let needed = |target: &Schema, deps: Option<&[ViewDependency]>| {
            let requests = canonical_requests(&source, target);
            let changes = table_changes(&source, target);
            canonical_comparison_needed(&source, &requests, &changes, deps)
        };
        assert!(!needed(&schema(sql, ""), Some(&deps)));
        assert!(!needed(
            &schema(" SELECT  id FROM people ", ""),
            Some(&deps)
        ));
        assert!(needed(
            &schema("SELECT id FROM people WHERE id > 1", ""),
            Some(&deps)
        ));
        // A column added to a table no view reads; to one a view reads.
        let pets = schema(sql, "  name String?\n");
        assert!(!needed(&pets, Some(&deps)));
        assert!(needed(&pets, None), "dependencies not known");
        let reads_pets = view_dependencies(&[("ids", "pets", Some("id"))]);
        assert!(needed(&pets, Some(&reads_pets)));
        // A new view.
        let none = prax_schema::parse_schema(
            "model Person {\n  id Int @id\n  @@map(\"people\")\n}\n\
             model Pet {\n  id Int @id\n  @@map(\"pets\")\n}\n",
        )
        .unwrap();
        let requests = canonical_requests(&none, &source);
        assert!(canonical_comparison_needed(
            &none,
            &requests,
            &[],
            Some(&[])
        ));
        // A default request.
        let default = CanonicalRequest {
            kind: CanonicalKind::Default {
                table: "people".into(),
                column: "id".into(),
                sql_type: "INTEGER".into(),
            },
            expression: "1".into(),
        };
        assert!(canonical_comparison_needed(
            &source,
            &[default],
            &[],
            Some(&deps)
        ));
        assert!(!canonical_comparison_needed(&source, &[], &[], Some(&deps)));
    }

    /// The columns a migration adds to existing tables, by table, with
    /// their SQL types (an enum's quoted name; a type prax cannot create
    /// as `text`), and the tables it creates, with all their columns;
    /// dropped columns are not listed.
    #[test]
    fn test_table_changes_list_the_added_columns() {
        let source = prax_schema::parse_schema(
            "model Person {\n  id Int @id\n  age Int\n  @@map(\"people\")\n}\n\
             model Pet {\n  id Int @id\n}\n",
        )
        .unwrap();
        let target = prax_schema::validate_schema(
            "enum Role {\n  A\n  @@map(\"role\")\n}\n\
             model Person {\n  id Int @id\n  nick String? @map(\"nick_name\")\n  role Role\n  \
             @@map(\"people\")\n}\n\
             model Pet {\n  id Int @id\n}\n\
             model Toy {\n  id Int @id\n}\n",
        )
        .unwrap();
        assert_eq!(
            table_changes(&source, &target),
            [
                TableChange {
                    table: "Toy".to_string(),
                    add: vec![("id".to_string(), "INTEGER".to_string())],
                    created: true,
                },
                TableChange {
                    table: "people".to_string(),
                    add: vec![
                        ("nick_name".to_string(), "TEXT".to_string()),
                        ("role".to_string(), "\"role\"".to_string()),
                    ],
                    created: false,
                },
            ]
        );
        assert!(table_changes(&source, &source).is_empty());
    }

    /// A view recreated because its SQL changed knows its previous form
    /// when its previous SQL is known (prax's record, or a source schema
    /// read without PostgreSQL's definitions), so its down recreates it;
    /// not when the database's SQL is only PostgreSQL's definition (it
    /// names the schema of that one database), nor when the view changes
    /// kind.
    #[test]
    fn test_a_view_whose_sql_changed_knows_its_previous_form() {
        let people = "model Person {\n  id Int @id\n  @@map(\"people\")\n}\n";
        let schema = |sql: &str, materialized: bool| {
            prax_schema::parse_schema(&format!(
                "{people}{}",
                people_view("ids", sql, materialized)
            ))
            .unwrap()
        };
        let old = "SELECT id FROM people";
        let new = "SELECT id FROM people WHERE id > 1";
        let viewdef = " SELECT id\n   FROM app.people;";
        let differ = |source: Schema, target: Schema, definitions: bool| {
            let mut differ = SchemaDiffer::new(target).with_source(source);
            if definitions {
                differ = differ.with_view_definitions(vec![ViewDefinition {
                    view: "ids".to_string(),
                    viewdef: viewdef.to_string(),
                }]);
            }
            differ.diff().unwrap()
        };
        for (materialized, definitions) in [(false, true), (true, true), (false, false)] {
            let diff = differ(
                schema(old, materialized),
                schema(new, materialized),
                definitions,
            );
            assert_eq!(diff.alter_views.len(), 1, "{materialized}");
            let view = &diff.alter_views[0];
            assert_eq!(view.sql_query, new);
            let previous = view.previous.as_deref().unwrap();
            assert_eq!(
                (previous.sql_query.as_str(), previous.is_materialized),
                (old, materialized)
            );
            assert!(view.reached_by.is_empty());
        }
        // The database's SQL is PostgreSQL's definition: not known.
        let unknown = differ(schema(viewdef, false), schema(new, false), true);
        assert_eq!(unknown.alter_views.len(), 1);
        assert!(unknown.alter_views[0].previous.is_none());
        // Made materialized: not mirrored.
        let kind = differ(schema(old, false), schema(old, true), true);
        assert_eq!(kind.alter_views.len(), 1);
        assert!(kind.alter_views[0].previous.is_none());
    }

    /// With the database's view dependencies, a column retyped (or
    /// dropped) recreates every existing view reading it, directly or
    /// through another view, materialized ones too, and no other; one
    /// the schema does not declare is dropped (as before).
    #[test]
    fn test_a_retyped_column_recreates_the_views_reading_it() {
        let people = |age: &str| {
            format!(
                "model Person {{\n  id Int @id\n  age {age}\n  name String\n  @@map(\"people\")\n}}\n"
            )
        };
        let views = format!(
            "{}{}{}{}",
            people_view("adults", "SELECT id FROM people WHERE age > 17", false),
            people_view("names", "SELECT id FROM people WHERE name <> ''", false),
            people_view("top", "SELECT id FROM adults", false),
            people_view("stats", "SELECT max(age)::int AS id FROM people", true),
        );
        let source = prax_schema::parse_schema(&format!(
            "{}{views}{}",
            people("Int"),
            people_view("hand", "SELECT id FROM people WHERE age < 5", false)
        ))
        .unwrap();
        let target = prax_schema::parse_schema(&format!("{}{views}", people("BigInt"))).unwrap();
        let deps = view_dependencies(&[
            ("adults", "people", Some("id")),
            ("adults", "people", Some("age")),
            ("names", "people", Some("id")),
            ("names", "people", Some("name")),
            ("top", "adults", Some("id")),
            ("stats", "people", Some("age")),
            ("hand", "people", Some("age")),
        ]);
        let diff = SchemaDiffer::new(target.clone())
            .with_source(source.clone())
            .with_view_dependencies(deps.clone())
            .diff()
            .unwrap();
        let mut altered: Vec<&str> = diff
            .alter_views
            .iter()
            .map(|v| v.view_name.as_str())
            .collect();
        altered.sort_unstable();
        assert_eq!(altered, ["adults", "stats", "top"]);
        // Each records what reaches it (it is recreated for nothing else).
        let reached_by = |name: &str| {
            diff.alter_views
                .iter()
                .find(|v| v.view_name == name)
                .map(|v| v.reached_by.clone())
                .unwrap()
        };
        let age = ViewReach::Column {
            table: "people".to_string(),
            column: "age".to_string(),
        };
        assert_eq!(reached_by("adults"), std::slice::from_ref(&age));
        assert_eq!(reached_by("stats"), [age]);
        assert_eq!(reached_by("top"), [ViewReach::View("adults".to_string())]);
        // Its definition unchanged, each knows its previous form (the
        // database's), which a down recreates.
        for view in &diff.alter_views {
            let previous = view.previous.as_deref().unwrap();
            assert_eq!(previous.view_name, view.view_name);
            assert_eq!(previous.sql_query, view.sql_query);
            assert_eq!(previous.is_materialized, view.is_materialized);
        }
        assert_eq!(diff.drop_views, ["hand"]);
        assert_eq!(diff.view_dependencies, deps);
        // Without them, nothing is known of what reads the column.
        let blind = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();
        assert!(blind.alter_views.is_empty(), "{:?}", blind.alter_views);
        assert!(blind.view_dependencies.is_empty());
    }

    /// A view reading a table's whole row (`row_to_json(p)`: `pg_depend`
    /// records the table, no column) reads every column of it: retyping or
    /// dropping any recreates it (dropping one is no error: it reads no
    /// column by name).
    #[test]
    fn test_a_whole_row_view_is_reached_by_every_column() {
        let people = |age: &str, extra: &str| {
            format!(
                "model Person {{\n  id Int @id\n  age {age}\n{extra}  @@map(\"people\")\n}}\n\
                 view Whole {{\n  j Json\n  @@map(\"whole\")\n  \
                 @@sql(\"SELECT row_to_json(p) AS j FROM people p\")\n}}\n"
            )
        };
        let source = prax_schema::parse_schema(&people("Int", "  name String\n")).unwrap();
        let deps = view_dependencies(&[("whole", "people", None)]);
        for target in [people("BigInt", "  name String\n"), people("Int", "")] {
            let diff = SchemaDiffer::new(prax_schema::parse_schema(&target).unwrap())
                .with_source(source.clone())
                .with_view_dependencies(deps.clone())
                .diff()
                .unwrap();
            let altered: Vec<(&str, &[ViewReach])> = diff
                .alter_views
                .iter()
                .map(|v| (v.view_name.as_str(), v.reached_by.as_slice()))
                .collect();
            let column = if target.contains("BigInt") {
                "age"
            } else {
                "name"
            };
            assert_eq!(
                altered,
                [(
                    "whole",
                    &[ViewReach::Column {
                        table: "people".to_string(),
                        column: column.to_string(),
                    }][..]
                )]
            );
        }
    }

    /// Removing a value from an enum recreates the type, so a view using
    /// it (the database records the type among what the view reads) is
    /// recreated around it; a view not using it is left alone.
    #[test]
    fn test_an_enum_value_removed_recreates_the_views_using_it() {
        let schema = |values: &str| {
            format!(
                "enum Role {{\n  {values}\n}}\n\
                 model Account {{\n  id Int @id\n  role Role\n  @@map(\"accounts\")\n}}\n\
                 view Roles {{\n  id Int @unique\n  @@map(\"roles\")\n  \
                 @@sql(\"SELECT id FROM accounts WHERE role <> 'GUEST'\")\n}}\n\
                 view Ids {{\n  id Int @unique\n  @@map(\"ids\")\n  \
                 @@sql(\"SELECT id FROM accounts\")\n}}\n"
            )
        };
        let source = prax_schema::parse_schema(&schema("USER\n  ADMIN\n  GUEST")).unwrap();
        let target = prax_schema::parse_schema(&schema("USER\n  GUEST")).unwrap();
        let deps = view_dependencies(&[
            ("roles", "accounts", Some("id")),
            ("roles", "accounts", Some("role")),
            ("roles", "Role", None),
            ("ids", "accounts", Some("id")),
        ]);
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .with_view_dependencies(deps)
            .diff()
            .unwrap();
        assert_eq!(diff.alter_enums[0].remove_values, ["ADMIN"]);
        let altered: Vec<(&str, &[ViewReach])> = diff
            .alter_views
            .iter()
            .map(|v| (v.view_name.as_str(), v.reached_by.as_slice()))
            .collect();
        assert_eq!(
            altered,
            [("roles", &[ViewReach::Enum("Role".to_string())][..])]
        );
    }

    /// A column dropped under a view that reads it: the view is recreated
    /// from the schema's new SQL; with its SQL unchanged (it still reads
    /// the column) the diff fails, naming the view and the column. A view
    /// reading the table but not the column is left alone.
    #[test]
    fn test_a_dropped_column_under_a_view_reading_it() {
        let people = |extra: &str| {
            format!("model Person {{\n  id Int @id\n  age Int\n{extra}  @@map(\"people\")\n}}\n")
        };
        let source = prax_schema::parse_schema(&format!(
            "{}{}{}",
            people("  name String\n"),
            people_view("names", "SELECT id FROM people WHERE name <> ''", false),
            people_view("ages", "SELECT id FROM people WHERE age > 1", false),
        ))
        .unwrap();
        let deps = view_dependencies(&[
            ("names", "people", Some("id")),
            ("names", "people", Some("name")),
            ("ages", "people", Some("id")),
            ("ages", "people", Some("age")),
        ]);
        let unchanged = prax_schema::parse_schema(&format!(
            "{}{}{}",
            people(""),
            people_view("names", "SELECT id FROM people WHERE name <> ''", false),
            people_view("ages", "SELECT id FROM people WHERE age > 1", false),
        ))
        .unwrap();
        let error = SchemaDiffer::new(unchanged)
            .with_source(source.clone())
            .with_view_dependencies(deps.clone())
            .diff()
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "view \"names\" reads column \"name\" of table \"people\", which the schema drops"
            ),
            "{error}"
        );
        let rewritten = prax_schema::parse_schema(&format!(
            "{}{}{}",
            people(""),
            people_view("names", "SELECT id FROM people", false),
            people_view("ages", "SELECT id FROM people WHERE age > 1", false),
        ))
        .unwrap();
        let diff = SchemaDiffer::new(rewritten)
            .with_source(source)
            .with_view_dependencies(deps)
            .diff()
            .unwrap();
        let altered: Vec<&str> = diff
            .alter_views
            .iter()
            .map(|v| v.view_name.as_str())
            .collect();
        assert_eq!(altered, ["names"]);
        assert_eq!(diff.alter_models[0].drop_fields, ["name"]);
    }

    /// The views dropped are ordered by what the database records them
    /// reading when that is known (a reader first), not by their SQL.
    #[test]
    fn test_dropped_views_follow_the_database_dependencies() {
        let source = prax_schema::parse_schema(&format!(
            "{}{}",
            people_view("x", "SELECT 1 AS id", false),
            people_view("y", "SELECT 2 AS id", false),
        ))
        .unwrap();
        let target = prax_schema::parse_schema("").unwrap();
        let blind = SchemaDiffer::new(target.clone())
            .with_source(source.clone())
            .diff()
            .unwrap();
        assert_eq!(blind.drop_views, ["y", "x"]);
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .with_view_dependencies(view_dependencies(&[("x", "y", Some("id"))]))
            .diff()
            .unwrap();
        assert_eq!(diff.drop_views, ["x", "y"]);
    }

    /// A table dropped under a view the schema still declares, unchanged,
    /// is refused, naming both; a view reading one it reads (not the
    /// table) is recreated with it when the reading view's SQL changes.
    #[test]
    fn test_a_dropped_table_under_a_declared_view() {
        let people = "model Person {\n  id Int @id\n  @@map(\"people\")\n}\n";
        let source = prax_schema::parse_schema(&format!(
            "{people}{}{}",
            people_view("everyone", "SELECT id FROM people", false),
            people_view("top", "SELECT id FROM everyone", false),
        ))
        .unwrap();
        let deps = view_dependencies(&[
            ("everyone", "people", Some("id")),
            ("top", "everyone", Some("id")),
        ]);
        let unchanged = prax_schema::parse_schema(&format!(
            "{}{}",
            people_view("everyone", "SELECT id FROM people", false),
            people_view("top", "SELECT id FROM everyone", false),
        ))
        .unwrap();
        let error = SchemaDiffer::new(unchanged)
            .with_source(source.clone())
            .with_view_dependencies(deps.clone())
            .diff()
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("view \"everyone\" reads table \"people\", which the schema drops"),
            "{error}"
        );
        let rewritten = prax_schema::parse_schema(&format!(
            "{}{}",
            people_view("everyone", "SELECT 1 AS id", false),
            people_view("top", "SELECT id FROM everyone", false),
        ))
        .unwrap();
        let diff = SchemaDiffer::new(rewritten)
            .with_source(source)
            .with_view_dependencies(deps)
            .diff()
            .unwrap();
        assert_eq!(diff.drop_models, ["people"]);
        let mut altered: Vec<&str> = diff
            .alter_views
            .iter()
            .map(|v| v.view_name.as_str())
            .collect();
        altered.sort_unstable();
        assert_eq!(altered, ["everyone", "top"]);
    }

    /// A materialized view `stats` defined by `sql` with the `extra`
    /// attribute lines.
    fn stats_view(sql: &str, extra: &str) -> String {
        format!(
            "view Stats {{\n  id Int @unique\n  total Int @map(\"sum_total\")\n  \
             @@map(\"stats\")\n  @@materialized\n{extra}  @@sql(\"{sql}\")\n}}\n"
        )
    }

    /// A materialized view's `@@index`/`@@unique` are its indexes: on one
    /// kept as it is, those it gains are created and those it no longer
    /// declares dropped; one created or recreated gets them all after it.
    #[test]
    fn test_materialized_view_indexes() {
        let source = prax_schema::parse_schema(&stats_view(
            "SELECT 1 AS id, 2 AS sum_total",
            "  @@index([total], map: \"stats_hand\")\n  @@index([id], map: \"stats_by_id\")\n",
        ))
        .unwrap();
        let declared = "  @@index([total])\n  @@unique([id], map: \"stats_by_id\")\n";
        let kept =
            prax_schema::parse_schema(&stats_view("SELECT 1 AS id, 2 AS sum_total", declared))
                .unwrap();
        let diff = SchemaDiffer::new(kept)
            .with_source(source.clone())
            .diff()
            .unwrap();
        assert!(diff.alter_views.is_empty(), "{:?}", diff.alter_views);
        let created: Vec<(&str, &str, &[String], bool)> = diff
            .create_indexes
            .iter()
            .map(|i| {
                (
                    i.name.as_str(),
                    i.table_name.as_str(),
                    i.columns.as_slice(),
                    i.unique,
                )
            })
            .collect();
        assert_eq!(
            created,
            [
                (
                    "idx_stats_sum_total",
                    "stats",
                    &["sum_total".to_string()][..],
                    false
                ),
                ("stats_by_id", "stats", &["id".to_string()][..], true),
            ]
        );
        // A materialized view's indexes are dropped on their own (with
        // DROP INDEX, never as a constraint), apart from tables'.
        assert!(diff.drop_indexes.is_empty(), "{:?}", diff.drop_indexes);
        let dropped: Vec<(&str, bool)> = diff
            .drop_view_indexes
            .iter()
            .map(|i| (i.name.as_str(), i.constraint))
            .collect();
        assert_eq!(dropped, [("stats_hand", false), ("stats_by_id", false)]);
        assert!(diff.create_indexes.iter().all(|i| !i.constraint));

        // Recreated: the declared indexes come with it; the one it does
        // not declare is lost.
        let changed =
            prax_schema::parse_schema(&stats_view("SELECT 1 AS id, 3 AS sum_total", declared))
                .unwrap();
        let diff = SchemaDiffer::new(changed)
            .with_source(source)
            .diff()
            .unwrap();
        assert!(
            diff.create_indexes.is_empty()
                && diff.drop_indexes.is_empty()
                && diff.drop_view_indexes.is_empty()
        );
        let view = &diff.alter_views[0];
        let names: Vec<&str> = view.indexes.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["idx_stats_sum_total", "stats_by_id"]);
        assert_eq!(view.lost_indexes, ["stats_hand"]);
    }

    #[test]
    fn test_generic_view_diff_ignores_aggregates() {
        use std::collections::BTreeMap;

        use crate::timescale::{AggregateState, TimescaleCatalog};

        let view = |name: &str, attr: &str, sql: &str| {
            format!(
                "view {name} {{\n  bucket DateTime\n  {attr}\n}}\n\n@@sql(\"{name}\", \"\"\"\n{sql}\n\"\"\")\n"
            )
        };
        let datasource = "datasource db {\n  provider   = \"postgresql\"\n  url        = \"postgres://x\"\n  extensions = [timescaledb]\n}\n";
        let metric =
            "model Metric {\n  time DateTime\n  @@id([time])\n  @@timescale.hypertable(time)\n}\n";
        let target = prax_schema::parse_schema(&format!(
            "{datasource}\n{metric}\n{}\n{}",
            view(
                "HourlyMetric",
                "@@timescale.continuous(source: Metric, scheduleInterval: \"1 hour\")",
                "SELECT time_bucket('1 hour', \"time\") AS bucket FROM \"Metric\" GROUP BY 1",
            ),
            view("Plain", "", "SELECT 1 AS bucket"),
        ))
        .unwrap();
        // A source schema whose views would otherwise alter `HourlyMetric` and
        // drop `OldAggregate`, a catalog aggregate the target no longer has.
        let source = prax_schema::parse_schema(&format!(
            "{datasource}\n{metric}\n{}\n{}",
            view("HourlyMetric", "", "SELECT 2 AS bucket"),
            view("OldAggregate", "", "SELECT 3 AS bucket"),
        ))
        .unwrap();
        let catalog = TimescaleCatalog {
            version: "2.18.0".into(),
            aggregates: BTreeMap::from([(
                "OldAggregate".to_string(),
                AggregateState {
                    view: "OldAggregate".into(),
                    source: "Metric".into(),
                    sql: Some("SELECT 3 AS bucket".into()),
                    materialized_only: true,
                    policy: None,
                },
            )]),
            ..TimescaleCatalog::default()
        };

        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .with_timescale_catalog(catalog)
            .diff()
            .unwrap();
        let created: Vec<&str> = diff
            .create_views
            .iter()
            .map(|v| v.view_name.as_str())
            .collect();
        assert_eq!(created, ["Plain"]);
        assert!(diff.alter_views.is_empty(), "{:?}", diff.alter_views);
        assert!(diff.drop_views.is_empty(), "{:?}", diff.drop_views);
    }

    #[test]
    fn test_vector_field_populates_vector_info() {
        let schema = prax_schema::validate_schema(
            r#"
            model Embedding {
                id        Int    @id
                embedding Vector @dim(1536)
            }
            "#,
        )
        .unwrap();

        let diff = SchemaDiffer::new(schema).diff().unwrap();

        let model = &diff.create_models[0];
        let field = model.fields.iter().find(|f| f.name == "embedding").unwrap();
        let vector = field.vector.as_ref().expect("vector info populated");
        assert_eq!(vector.dimensions, 1536);
        assert_eq!(vector.element_type, VectorElementType::Float4);
        assert_eq!(vector.metric, VectorDistanceMetric::Cosine);
        assert!(vector.index.is_none());
    }

    #[test]
    fn test_alter_enums_and_changed_indexes_have_deterministic_sorted_order() {
        // Two altered enums + two same-name changed indexes: the emitted
        // order must be sorted by name, not HashMap iteration order, so
        // generated migration SQL and checksums are stable run-to-run.
        let source = prax_schema::validate_schema(
            r#"
            enum Zebra { a b }
            enum Alpha { x y }
            model Post {
                id    Int    @id
                title String
                slug  String
                z     Zebra
                a     Alpha

                @@index([title], map: "b_idx")
                @@index([slug], map: "a_idx")
            }
            "#,
        )
        .unwrap();
        let target = prax_schema::validate_schema(
            r#"
            enum Zebra { a b c }
            enum Alpha { x y z }
            model Post {
                id    Int    @id
                title String
                slug  String
                z     Zebra
                a     Alpha

                @@index([title, slug], map: "b_idx")
                @@index([slug, title], map: "a_idx")
            }
            "#,
        )
        .unwrap();

        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();

        let enum_names: Vec<&str> = diff.alter_enums.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(enum_names, vec!["Alpha", "Zebra"]);

        assert_eq!(diff.alter_models.len(), 1);
        let alter = &diff.alter_models[0];
        // Same names, new columns: each is recreated (a change), in name
        // order.
        assert!(alter.add_indexes.is_empty() && alter.drop_indexes.is_empty());
        let changed: Vec<(&str, &str)> = alter
            .change_indexes
            .iter()
            .map(|c| (c.old.name.as_str(), c.new.name.as_str()))
            .collect();
        assert_eq!(changed, vec![("a_idx", "a_idx"), ("b_idx", "b_idx")]);
    }

    #[test]
    fn test_unknown_vector_attribute_values_fall_back_to_defaults() {
        // Unknown @vectorType/@metric/@index values warn (eprintln) and fall
        // back: float4 element type, cosine metric, no index.
        let schema = prax_schema::validate_schema(
            r#"
            model Embedding {
                id        Int    @id
                embedding Vector @dim(8) @vectorType(bogus) @metric(bogus) @index(bogus)
            }
            "#,
        )
        .unwrap();

        let diff = SchemaDiffer::new(schema).diff().unwrap();

        let model = &diff.create_models[0];
        let field = model.fields.iter().find(|f| f.name == "embedding").unwrap();
        let vector = field.vector.as_ref().expect("vector info populated");
        assert_eq!(vector.dimensions, 8);
        assert_eq!(vector.element_type, VectorElementType::Float4);
        assert_eq!(vector.metric, VectorDistanceMetric::Cosine);
        assert!(vector.index.is_none());
    }

    #[test]
    fn test_enum_removed_variant_produces_remove_values() {
        let source = prax_schema::validate_schema(
            r#"
            enum Status { active pending cancelled }
            model Task {
                id     Int    @id
                status Status
            }
            "#,
        )
        .unwrap();
        let target = prax_schema::validate_schema(
            r#"
            enum Status { active pending }
            model Task {
                id     Int    @id
                status Status
            }
            "#,
        )
        .unwrap();

        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();

        assert_eq!(diff.alter_enums.len(), 1);
        assert_eq!(diff.alter_enums[0].name, "Status");
        assert!(diff.alter_enums[0].add_values.is_empty());
        assert_eq!(
            diff.alter_enums[0].remove_values,
            vec!["cancelled".to_string()]
        );
    }

    #[test]
    fn test_enum_pure_reorder_produces_no_alter_enums() {
        // Same variant set in a different order: no DDL is required.
        let source = prax_schema::validate_schema(
            r#"
            enum Status { active pending cancelled }
            model Task {
                id     Int    @id
                status Status
            }
            "#,
        )
        .unwrap();
        let target = prax_schema::validate_schema(
            r#"
            enum Status { cancelled active pending }
            model Task {
                id     Int    @id
                status Status
            }
            "#,
        )
        .unwrap();

        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();

        assert!(diff.alter_enums.is_empty());
        assert!(diff.create_enums.is_empty());
        assert!(diff.drop_enums.is_empty());
    }

    #[test]
    fn test_same_name_index_with_changed_definition_is_recreated() {
        // Same index name but different columns: recreated (a change).
        let source = prax_schema::validate_schema(
            r#"
            model Post {
                id    Int    @id
                title String
                slug  String

                @@index([title], map: "post_search")
            }
            "#,
        )
        .unwrap();
        let target = prax_schema::validate_schema(
            r#"
            model Post {
                id    Int    @id
                title String
                slug  String

                @@index([title, slug], map: "post_search")
            }
            "#,
        )
        .unwrap();

        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .diff()
            .unwrap();

        assert_eq!(diff.alter_models.len(), 1);
        let alter = &diff.alter_models[0];
        assert!(alter.drop_indexes.is_empty() && alter.add_indexes.is_empty());
        assert_eq!(alter.change_indexes.len(), 1);
        let change = &alter.change_indexes[0];
        assert_eq!(change.old.name, "post_search");
        assert_eq!(change.old.columns, vec!["title".to_string()]);
        assert_eq!(change.new.name, "post_search");
        assert_eq!(
            change.new.columns,
            vec!["title".to_string(), "slug".to_string()]
        );
    }

    /// Indexes pair one to one: identical definitions first (same name
    /// first), then by name, then by columns and uniqueness; two indexes on
    /// the same columns are never collapsed into one.
    mod index_names {
        use super::*;

        fn diff_err(schema: &str) -> String {
            let target = prax_schema::parse_schema(schema).unwrap();
            match SchemaDiffer::new(target).diff() {
                Ok(_) => panic!("expected an error"),
                Err(e) => e.to_string(),
            }
        }

        /// Two `@@index` on `[name]` derive the same name: an error naming
        /// both declarations, telling the user to set `map:`.
        #[test]
        fn two_derived_index_names_clash() {
            let err = diff_err(
                "model Tag {\n  id   Int    @id @auto\n  name String\n  \
                 @@index([name])\n  @@index([name], type: Gin, ops: gin_trgm_ops)\n}\n",
            );
            assert!(err.contains("\"idx_Tag_name\""), "{err}");
            assert!(err.contains("@@index([name])"), "{err}");
            assert!(
                err.contains("@@index([name], type: Gin, ops: gin_trgm_ops)"),
                "{err}"
            );
            assert!(err.contains("map:"), "{err}");
        }

        /// `@@unique`, a field's `@unique` and explicit names clash too.
        #[test]
        fn uniques_and_explicit_names_clash() {
            let err = diff_err(
                "model T {\n  id Int @id @auto\n  a  String\n  \
                 @@unique([a])\n  @@unique([a], where: \"a <> ''\")\n}\n",
            );
            assert!(err.contains("\"uq_T_a\""), "{err}");
            let err = diff_err(
                "model T {\n  id Int @id @auto\n  a  String @unique\n  b String\n  \
                 @@index([b], map: \"T_a_key\")\n}\n",
            );
            assert!(err.contains("\"T_a_key\""), "{err}");
            assert!(err.contains("@unique on a"), "{err}");
            assert!(err.contains("@@index([b], map: \"T_a_key\")"), "{err}");
        }

        /// Two indexes on the same columns with their own names are fine.
        #[test]
        fn distinct_names_pass() {
            let target = prax_schema::parse_schema(
                "model A {\n  id Int @id @auto\n  name String\n  @@index([name])\n  \
                 @@index([name], type: Gin, ops: gin_trgm_ops, map: \"a_name_trgm\")\n}\n",
            )
            .unwrap();
            assert!(index_name_conflicts(&target).is_empty());
            SchemaDiffer::new(target).diff().unwrap();
        }

        /// PostgreSQL index and constraint names share one namespace per
        /// schema: two models cannot use one name, nor an index a table's
        /// or a primary key's name.
        #[test]
        fn names_clash_across_models() {
            let err = diff_err(
                "model A {\n  id Int @id @auto\n  x Int\n  @@index([x], map: \"shared\")\n}\n\
                 model B {\n  id Int @id @auto\n  y Int\n  @@index([y], map: \"shared\")\n}\n",
            );
            assert!(err.contains("\"shared\""), "{err}");
            assert!(err.contains("model A"), "{err}");
            assert!(err.contains("model B"), "{err}");
            assert!(err.contains("namespace"), "{err}");
            let err = diff_err(
                "model A {\n  id Int @id @auto\n  x Int\n  @@index([x], map: \"B\")\n}\n\
                 model B {\n  id Int @id @auto\n}\n",
            );
            assert!(err.contains("table of model B"), "{err}");
            let err = diff_err(
                "model A {\n  id Int @id @auto\n  x Int\n  @@index([x], map: \"B_pkey\")\n}\n\
                 model B {\n  id Int @id @auto\n}\n",
            );
            assert!(err.contains("primary key of model B"), "{err}");
        }

        /// A primary key named with `map:` (on `@@id` or `@id`) holds that
        /// name, not `<table>_pkey`: an index may take `<table>_pkey`, and
        /// not the key's own name.
        #[test]
        fn a_mapped_primary_key_holds_its_own_name() {
            for id in [
                "id Int @id(map: \"t_pk\")\n  x Int",
                "id Int\n  x Int\n  @@id([id], map: \"t_pk\")",
            ] {
                let free = prax_schema::parse_schema(&format!(
                    "model T {{\n  {id}\n  @@index([x], map: \"T_pkey\")\n}}\n"
                ))
                .unwrap();
                assert!(
                    index_name_conflicts(&free).is_empty(),
                    "{:?}",
                    index_name_conflicts(&free)
                );
                let err = diff_err(&format!(
                    "model T {{\n  {id}\n  @@index([x], map: \"t_pk\")\n}}\n"
                ));
                assert!(err.contains("\"t_pk\""), "{err}");
                assert!(err.contains("the primary key of model T"), "{err}");
            }
        }

        /// Names are compared as PostgreSQL keeps them: cut to 63 bytes
        /// (never inside a character), explicit and derived alike.
        #[test]
        fn names_clash_once_truncated_to_63_bytes() {
            let long = "a".repeat(63);
            let err = diff_err(&format!(
                "model T {{\n  id Int @id @auto\n  x Int\n  y Int\n  \
                 @@index([x], map: \"{long}_x\")\n  @@index([y], map: \"{long}_y\")\n}}\n"
            ));
            assert!(err.contains(&format!("\"{long}\"")), "{err}");
            assert!(err.contains("63 bytes"), "{err}");
            // Derived: `idx_<table>_<column>` of a long table name.
            let table = "t".repeat(60);
            let err = diff_err(&format!(
                "model T {{\n  id Int @id @auto\n  x Int\n  y Int\n  @@index([x])\n  \
                 @@index([y])\n  @@map(\"{table}\")\n}}\n"
            ));
            assert!(err.contains("63 bytes"), "{err}");

            assert_eq!(pg_identifier(&"é".repeat(40)).len(), 62);
            assert_eq!(pg_identifier("short"), "short");
            // PostgreSQL's own `<table>_<column>_key`: both parts are
            // shortened so the label survives.
            let name = pg_object_name(&"t".repeat(60), Some(&"c".repeat(30)), "key");
            assert_eq!(name.len(), 63, "{name}");
            assert!(name.ends_with("_key"), "{name}");
            assert_eq!(pg_object_name("T", Some("a"), "key"), "T_a_key");
            assert_eq!(pg_object_name("T", None, "pkey"), "T_pkey");
        }

        /// PostgreSQL's rules, schema-wide: tables, indexes and the
        /// constraints an index backs (primary keys, uniques) share one
        /// namespace per database schema, so two models' primary keys
        /// cannot share a name, nor a key take a table's name (its own
        /// table's included). Constraint names are per table otherwise:
        /// two tables' foreign keys may share one, and a foreign key may
        /// take another table's index name, but not a name its own table's
        /// constraints use.
        #[test]
        fn names_follow_postgres_namespaces_schema_wide() {
            let conflicts =
                |src: &str| index_name_conflicts(&prax_schema::parse_schema(src).unwrap());
            let two_keys = conflicts(
                "model A {\n  id Int @id(map: \"pk\")\n}\nmodel B {\n  id Int @id(map: \"pk\")\n}\n",
            );
            assert_eq!(two_keys.len(), 1, "{two_keys:?}");
            assert!(
                two_keys[0].contains("the primary key of model A"),
                "{two_keys:?}"
            );
            assert!(
                two_keys[0].contains("the primary key of model B"),
                "{two_keys:?}"
            );
            let key_named_as_a_table =
                conflicts("model A {\n  id Int @id(map: \"B\")\n}\nmodel B {\n  id Int @id\n}\n");
            assert_eq!(key_named_as_a_table.len(), 1, "{key_named_as_a_table:?}");
            assert!(key_named_as_a_table[0].contains("the table of model B"));
            let own_table = conflicts("model A {\n  id Int @id(map: \"A\")\n}\n");
            assert_eq!(own_table.len(), 1, "{own_table:?}");
            // A derived key name clashes with a table of that name.
            let derived = conflicts(
                "model A {\n  id Int @id\n}\nmodel APkey {\n  id Int @id\n  @@map(\"A_pkey\")\n}\n",
            );
            assert_eq!(derived.len(), 1, "{derived:?}");
            // A unique on another model, cut to 63 bytes, clashes with a key.
            let long = "k".repeat(63);
            let truncated = conflicts(&format!(
                "model A {{\n  id Int @id(map: \"{long}\")\n}}\n\
                 model B {{\n  id Int @id\n  x Int @unique(map: \"{long}_x\")\n}}\n"
            ));
            assert_eq!(truncated.len(), 1, "{truncated:?}");
            assert!(truncated[0].contains("63 bytes"), "{truncated:?}");
            // Foreign keys: per table.
            let fks = conflicts(
                "model O {\n  id Int @id\n}\n\
                 model A {\n  id Int @id\n  o Int\n  org O @relation(fields: [o], references: [id], map: \"fk\")\n}\n\
                 model B {\n  id Int @id\n  o Int\n  org O @relation(fields: [o], references: [id], map: \"fk\")\n  \
                 @@index([o], map: \"A_pkey_x\")\n}\n",
            );
            assert!(fks.is_empty(), "{fks:?}");
            let fk_and_index = conflicts(
                "model O {\n  id Int @id\n}\n\
                 model A {\n  id Int @id\n  o Int\n  org O @relation(fields: [o], references: [id], map: \"O_pkey\")\n}\n",
            );
            assert!(fk_and_index.is_empty(), "{fk_and_index:?}");
            let fk_and_own_key = conflicts(
                "model O {\n  id Int @id\n}\n\
                 model A {\n  id Int @id\n  o Int\n  org O @relation(fields: [o], references: [id], map: \"A_pkey\")\n}\n",
            );
            assert_eq!(fk_and_own_key.len(), 1, "{fk_and_own_key:?}");
        }

        /// MySQL names indexes per table: two tables may share one.
        #[test]
        fn mysql_index_names_are_per_table() {
            let target = prax_schema::parse_schema(
                "datasource db {\n  provider = \"mysql\"\n  url = \"mysql://x\"\n}\n\
                 model A {\n  id Int @id @auto\n  x Int\n  @@index([x], map: \"shared\")\n}\n\
                 model B {\n  id Int @id @auto\n  y Int\n  @@index([y], map: \"shared\")\n}\n",
            )
            .unwrap();
            assert!(index_name_conflicts(&target).is_empty());
        }
    }

    mod namespaces {
        use super::*;

        fn problems(src: &str) -> Vec<String> {
            namespace_conflicts(&prax_schema::parse_schema(src).unwrap(), None)
        }

        fn with_provider(provider: &str, src: &str) -> String {
            format!("datasource db {{\n  provider = \"{provider}\"\n  url = \"x://y\"\n}}\n{src}")
        }

        const TABLE_AND_VIEW: &str = "model A {\n  id Int @id\n  @@map(\"things\")\n}\n\
                                      view B {\n  id Int @unique\n  @@map(\"things\")\n}\n";
        const ENUM_AND_TABLE: &str = "enum Status {\n  a\n  @@map(\"account\")\n}\n\
                                      model Account {\n  id Int @id\n  @@map(\"account\")\n}\n";
        const TYPE_AND_TABLE: &str = "type Address {\n  street String\n}\n\
                                      model Place {\n  id Int @id\n  @@map(\"Address\")\n}\n";
        const TABLE_AND_SEQUENCE: &str = "model Seq {\n  id Int @id\n  @@map(\"user_id_seq\")\n}\n\
                                          model User {\n  id Int @id @auto\n  @@map(\"user\")\n}\n";

        /// On PostgreSQL tables, views, materialized views, sequences and
        /// composite types share the relation namespace; enums, composite
        /// types and the row type of each table and view the type
        /// namespace. Each clash names both declarations.
        #[test]
        fn postgres_relations_and_types_share_a_namespace() {
            let found = problems(TABLE_AND_VIEW);
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(
                found[0].contains("model A")
                    && found[0].contains("view B")
                    && found[0].contains("\"things\""),
                "{found:?}"
            );
            let materialized = TABLE_AND_VIEW.replace("@unique\n", "@unique\n  @@materialized\n");
            assert_eq!(problems(&materialized).len(), 1, "{materialized}");

            let found = problems(ENUM_AND_TABLE);
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(
                found[0].contains("enum Status")
                    && found[0].contains("model Account")
                    && found[0].contains("row type"),
                "{found:?}"
            );
            let found = problems(TYPE_AND_TABLE);
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].contains("type Address"), "{found:?}");
            // A sequence's name is no error: PostgreSQL names a serial
            // column's sequence otherwise when the name is taken
            // (ChooseRelationName). A warning says what fails: creating the
            // other relation after the sequence.
            assert!(problems(TABLE_AND_SEQUENCE).is_empty());
            let warned = sequence_name_warnings(
                &prax_schema::parse_schema(TABLE_AND_SEQUENCE).unwrap(),
                None,
            );
            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(
                warned[0].contains("model User: the sequence of id")
                    && warned[0].contains("model Seq")
                    && warned[0].contains("\"user_id_seq\"")
                    && warned[0].contains("picks another name")
                    && warned[0].contains("created after the sequence fails"),
                "{warned:?}"
            );

            // Compared as PostgreSQL keeps them: cut to 63 bytes.
            let long = "A".repeat(63);
            let found = problems(&format!(
                "model {long}x {{\n  id Int @id\n}}\nmodel {long}y {{\n  id Int @id\n}}\n"
            ));
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].contains("63 bytes"), "{found:?}");

            // Distinct names, or names in different namespaces (an enum and
            // a sequence), are fine.
            assert!(
                problems(
                    "enum user_id_seq {\n  a\n}\nmodel User {\n  id Int @id @auto\n  \
                     @@map(\"user\")\n}\nview V {\n  id Int @unique\n}\n"
                )
                .is_empty()
            );
        }

        /// Each column of a table needs a name of its own: two fields
        /// mapped to one column, a field named as another's `@map`, and
        /// (on PostgreSQL) names that are one once cut to 63 bytes.
        #[test]
        fn columns_of_a_table_need_names_of_their_own() {
            let found = problems(
                "model T {\n  id Int @id\n  a String @map(\"x\")\n  b String @map(\"x\")\n}\n",
            );
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(
                found[0].contains("model T")
                    && found[0].contains("a and b")
                    && found[0].contains("\"x\"")
                    && found[0].contains("@map"),
                "{found:?}"
            );
            assert_eq!(
                problems("model T {\n  id Int @id\n  a String\n  b String @map(\"a\")\n}\n").len(),
                1
            );
            let long = "c".repeat(63);
            let truncated =
                format!("model T {{\n  id Int @id\n  {long}x String\n  {long}y String\n}}\n");
            assert_eq!(problems(&truncated).len(), 1);
            assert!(problems(&with_provider("mysql", &truncated)).is_empty());
            assert_eq!(
                problems(&with_provider(
                    "mysql",
                    "model T {\n  id Int @id\n  a String @map(\"x\")\n  b String @map(\"x\")\n}\n"
                ))
                .len(),
                1
            );
        }

        /// Every clash is listed, not only the first.
        #[test]
        fn each_conflict_is_listed() {
            let src = format!("{TABLE_AND_VIEW}{ENUM_AND_TABLE}{TYPE_AND_TABLE}");
            assert_eq!(problems(&src).len(), 3, "{:?}", problems(&src));
        }

        /// The other databases keep their own rules: tables and views share
        /// a namespace everywhere, but enums, composite types and sequences
        /// are PostgreSQL's; MongoDB has none of these.
        #[test]
        fn other_providers_apply_their_own_rules() {
            for provider in ["mysql", "sqlite", "sqlserver", "duckdb"] {
                assert_eq!(
                    problems(&with_provider(provider, TABLE_AND_VIEW)).len(),
                    1,
                    "{provider}"
                );
                for src in [ENUM_AND_TABLE, TYPE_AND_TABLE, TABLE_AND_SEQUENCE] {
                    assert!(
                        problems(&with_provider(provider, src)).is_empty(),
                        "{provider}: {src}"
                    );
                }
            }
            assert!(problems(&with_provider("mongodb", TABLE_AND_VIEW)).is_empty());
            // A backend the schema does not name is
            // given.
            for backend in [SqlBackend::Mssql, SqlBackend::DuckDb, SqlBackend::MySql] {
                let of = |src: &str| {
                    namespace_conflicts(&prax_schema::parse_schema(src).unwrap(), Some(backend))
                };
                assert_eq!(of(TABLE_AND_VIEW).len(), 1, "{backend:?}");
                for src in [ENUM_AND_TABLE, TYPE_AND_TABLE, TABLE_AND_SEQUENCE] {
                    assert!(of(src).is_empty(), "{backend:?}: {src}");
                }
            }
            // SQL Server names indexes per table, and its primary keys
            // `PK_<table>`.
            let src = "model User {\n  id Int @id\n  a Int\n  @@index([a], map: \"User_pkey\")\n}\n\
                       model Other {\n  id Int @id\n  b Int\n  @@index([b], map: \"User_pkey\")\n}\n";
            let schema = prax_schema::parse_schema(src).unwrap();
            assert!(name_conflicts(&schema, Some(SqlBackend::Mssql)).is_empty());
            assert_eq!(name_conflicts(&schema, None).len(), 2);
        }

        /// On PostgreSQL an index cannot take a view's or a sequence's name
        /// either.
        #[test]
        fn an_index_cannot_take_a_view_or_sequence_name() {
            let view = "view V {\n  id Int @unique\n  @@map(\"by_a\")\n}\n\
                        model T {\n  id Int @id\n  a Int\n  @@index([a], map: \"by_a\")\n}\n";
            let found = index_name_conflicts(&prax_schema::parse_schema(view).unwrap());
            assert_eq!(found.len(), 1, "{found:?}");
            // A sequence's name: a warning, not an error (see
            // `postgres_relations_and_types_share_a_namespace`).
            let sequence = "model T {\n  id Int @id @auto\n  a Int\n  \
                            @@index([a], map: \"T_id_seq\")\n}\n";
            let sequence = prax_schema::parse_schema(sequence).unwrap();
            assert!(index_name_conflicts(&sequence).is_empty());
            let warned = sequence_name_warnings(&sequence, None);
            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(warned[0].contains("\"T_id_seq\""), "{warned:?}");
            assert!(sequence_name_warnings(&sequence, Some(SqlBackend::MySql)).is_empty());
        }

        /// SQLite has no named primary key object: an index may take the
        /// name PostgreSQL would give the primary key.
        #[test]
        fn a_primary_key_name_is_no_sqlite_object() {
            let src =
                "model User {\n  id Int @id\n  a Int\n  @@index([a], map: \"User_pkey\")\n}\n";
            let conflicts =
                |src: &str| index_name_conflicts(&prax_schema::parse_schema(src).unwrap());
            assert_eq!(conflicts(src).len(), 1);
            assert!(conflicts(&with_provider("sqlite", src)).is_empty());
        }

        /// `diff` fails with them, as with clashing index names.
        #[test]
        fn the_differ_fails_with_them() {
            let target = prax_schema::parse_schema(TABLE_AND_VIEW).unwrap();
            let err = SchemaDiffer::new(target).diff().unwrap_err().to_string();
            assert!(err.contains("\"things\""), "{err}");
            let target = prax_schema::parse_schema(ENUM_AND_TABLE).unwrap();
            assert!(
                SchemaDiffer::new(target.clone())
                    .with_backend(SqlBackend::MySql)
                    .diff()
                    .is_ok()
            );
            assert!(SchemaDiffer::new(target).diff().is_err());
        }
    }

    mod relation_references {
        use super::*;

        fn problems(src: &str) -> Vec<String> {
            relation_reference_problems(&prax_schema::parse_schema(src).unwrap())
        }

        fn org_member(org_attrs: &str, slug_attrs: &str, references: &str) -> String {
            format!(
                "model Org {{\n  id Int @id @auto\n  slug String {slug_attrs}\n  \
                 members Member[]\n{org_attrs}}}\n\
                 model Member {{\n  id Int @id @auto\n  orgId Int\n  orgSlug String\n  \
                 org Org @relation(fields: [{fields}], references: [{references}])\n}}\n",
                fields = if references.contains(',') {
                    "orgId, orgSlug"
                } else if references == "id" {
                    "orgId"
                } else {
                    "orgSlug"
                },
            )
        }

        /// A relation must reference the primary key or a unique key of
        /// its model: one that references neither (a `@unique` removed) is
        /// an error naming the relation and the field.
        #[test]
        fn a_relation_must_reference_a_unique_key() {
            let found = problems(&org_member("", "", "slug"));
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].contains("Member.org"), "{found:?}");
            assert!(found[0].contains("Org.slug"), "{found:?}");
            assert!(found[0].contains("@unique"), "{found:?}");
            let err =
                SchemaDiffer::new(prax_schema::parse_schema(&org_member("", "", "slug")).unwrap())
                    .diff()
                    .unwrap_err()
                    .to_string();
            assert!(err.contains("Member.org"), "{err}");
            // A partial unique cannot be referenced either.
            let found = problems(&org_member(
                "  @@unique([slug], where: \"slug <> ''\", map: \"org_slug_partial\")\n",
                "",
                "slug",
            ));
            assert_eq!(found.len(), 1, "{found:?}");
        }

        #[test]
        fn a_primary_or_unique_key_can_be_referenced() {
            assert!(problems(&org_member("", "", "id")).is_empty());
            assert!(problems(&org_member("", "@unique", "slug")).is_empty());
            assert!(problems(&org_member("  @@unique([slug])\n", "", "slug")).is_empty());
            // A composite key, referenced in another column order.
            assert!(problems(&org_member("  @@unique([slug, id])\n", "", "id, slug")).is_empty());
            assert!(problems(&org_member("", "", "id, slug")).len() == 1);
        }

        fn with_provider(provider: &str, src: &str) -> String {
            format!("datasource db {{\n  provider = \"{provider}\"\n  url = \"x://y\"\n}}\n{src}")
        }

        /// SQLite and SQL Server need a unique key, as PostgreSQL does.
        #[test]
        fn sqlite_and_mssql_need_a_unique_key() {
            for provider in ["postgresql", "sqlite", "sqlserver"] {
                let found = problems(&with_provider(provider, &org_member("", "", "slug")));
                assert_eq!(found.len(), 1, "{provider}: {found:?}");
                assert!(
                    problems(&with_provider(provider, &org_member("", "@unique", "slug")))
                        .is_empty(),
                    "{provider}"
                );
                // A plain index is not enough.
                let found = problems(&with_provider(
                    provider,
                    &org_member("  @@index([slug])\n", "", "slug"),
                ));
                assert_eq!(found.len(), 1, "{provider}: {found:?}");
            }
        }

        /// MySQL (InnoDB) needs the referenced columns indexed, unique or
        /// not: an index whose first columns are the referenced ones, in
        /// order.
        #[test]
        fn mysql_needs_the_referenced_columns_indexed() {
            let mysql = |src: String| {
                let found = problems(&with_provider("mysql", &src));
                assert_eq!(found, problems(&with_provider("mariadb", &src)));
                found
            };
            assert!(mysql(org_member("  @@index([slug])\n", "", "slug")).is_empty());
            assert!(mysql(org_member("  @@index([slug, id])\n", "", "slug")).is_empty());
            assert!(mysql(org_member("", "@unique", "slug")).is_empty());
            assert!(mysql(org_member("", "", "id")).is_empty());
            assert!(mysql(org_member("  @@index([slug, id])\n", "", "slug, id")).is_empty());
            // Not indexed, or only as a later column.
            let found = mysql(org_member("", "", "slug"));
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].contains("Member.org"), "{found:?}");
            assert!(found[0].contains("Org.slug"), "{found:?}");
            assert!(found[0].contains("index"), "{found:?}");
            assert!(found[0].contains("@@unique([slug])"), "{found:?}");
            assert_eq!(
                mysql(org_member("  @@index([id, slug])\n", "", "slug")).len(),
                1
            );
        }
    }

    mod identifier_lengths {
        use super::*;

        const MODEL: &str = "SubscriptionBillingEventLineItemDetail";
        const COLUMN: &str = "subscriptionBillingEventCustomerReference";

        fn reviewer_schema(fk_map: Option<&str>) -> String {
            let map = fk_map.map_or_else(String::new, |m| format!(", map: \"{m}\""));
            format!(
                "model Customer {{\n  id Int @id @auto\n  details {MODEL}[]\n}}\n\
                 model {MODEL} {{\n  id Int @id @auto\n  {COLUMN} Int\n  \
                 customer Customer @relation(fields: [{COLUMN}], references: [id]{map})\n}}\n"
            )
        }

        /// A derived foreign key name over 63 bytes is the name PostgreSQL
        /// keeps (cut to 63 bytes): the database's foreign key of that name
        /// is the schema's, and one created gets that name.
        #[test]
        fn a_long_derived_foreign_key_name_converges() {
            let derived = format!("fk_{MODEL}_{COLUMN}");
            assert!(derived.len() > 63);
            let kept = pg_identifier(&derived);
            let created =
                SchemaDiffer::new(prax_schema::parse_schema(&reviewer_schema(None)).unwrap())
                    .diff()
                    .unwrap();
            let model = created
                .create_models
                .iter()
                .find(|m| m.table_name == MODEL)
                .unwrap();
            assert_eq!(model.foreign_keys[0].constraint_name, kept);
            let diff =
                SchemaDiffer::new(prax_schema::parse_schema(&reviewer_schema(None)).unwrap())
                    .with_source(prax_schema::parse_schema(&reviewer_schema(Some(&kept))).unwrap())
                    .diff()
                    .unwrap();
            assert!(diff.alter_models.is_empty(), "{diff:#?}");
        }

        /// Derived table, column, enum and index names over 63 bytes are
        /// emitted as PostgreSQL keeps them.
        #[test]
        fn long_derived_names_are_emitted_as_kept() {
            let model = format!("M{}", "a".repeat(70));
            let field = format!("f{}", "b".repeat(70));
            let enum_name = format!("E{}", "c".repeat(70));
            let schema = format!(
                "enum {enum_name} {{\n  A\n}}\n\
                 model {model} {{\n  id Int @id @auto\n  {field} Int\n  kind {enum_name}\n  \
                 @@index([{field}])\n}}\n"
            );
            let diff = SchemaDiffer::new(prax_schema::validate_schema(&schema).unwrap())
                .diff()
                .unwrap();
            let created = &diff.create_models[0];
            assert_eq!(created.table_name, pg_identifier(&model));
            assert!(
                created
                    .fields
                    .iter()
                    .any(|f| f.column_name == pg_identifier(&field)),
                "{created:#?}"
            );
            assert_eq!(diff.create_enums[0].name, pg_identifier(&enum_name));
            assert!(
                created
                    .fields
                    .iter()
                    .any(|f| f.enum_name.as_deref() == Some(pg_identifier(&enum_name).as_str()))
            );
            assert!(
                diff.create_indexes.iter().all(|i| i.name.len() <= 63),
                "{:?}",
                diff.create_indexes
            );
        }

        /// An explicit name over 63 bytes is an error naming it and its
        /// length, wherever it is given.
        #[test]
        fn an_explicit_name_over_63_bytes_is_an_error() {
            let long = "n".repeat(64);
            for schema in [
                format!("model T {{\n  id Int @id @auto\n  @@map(\"{long}\")\n}}\n"),
                format!("model T {{\n  id Int @id @auto @map(\"{long}\")\n}}\n"),
                format!("model T {{\n  id Int @id(map: \"{long}\") @auto\n}}\n"),
                format!("model T {{\n  id Int @auto\n  @@id([id], map: \"{long}\")\n}}\n"),
                format!(
                    "model T {{\n  id Int @id @auto\n  x Int\n  @@index([x], map: \"{long}\")\n}}\n"
                ),
                format!(
                    "model T {{\n  id Int @id @auto\n  x Int\n  @@unique([x], name: \"{long}\")\n}}\n"
                ),
                format!("model T {{\n  id Int @id @auto\n  x Int @unique(map: \"{long}\")\n}}\n"),
                format!("enum E {{\n  A\n  @@map(\"{long}\")\n}}\nmodel T {{\n  id Int @id\n}}\n"),
                reviewer_schema(Some(&long)),
            ] {
                let parsed = prax_schema::parse_schema(&schema).unwrap();
                let problems = identifier_length_problems(&parsed);
                assert_eq!(problems.len(), 1, "{schema}: {problems:?}");
                assert!(problems[0].contains(&format!("\"{long}\"")), "{problems:?}");
                assert!(problems[0].contains("64 bytes"), "{problems:?}");
                assert!(problems[0].contains("63"), "{problems:?}");
                let err = SchemaDiffer::new(parsed).diff().unwrap_err().to_string();
                assert!(err.contains("64 bytes"), "{err}");
            }
            // 63 bytes is fine; MySQL is not PostgreSQL.
            let ok = format!(
                "model T {{\n  id Int @id @auto\n  @@map(\"{}\")\n}}\n",
                "n".repeat(63)
            );
            assert!(
                identifier_length_problems(&prax_schema::parse_schema(&ok).unwrap()).is_empty()
            );
            let mysql = format!(
                "datasource db {{\n  provider = \"mysql\"\n  url = \"x://y\"\n}}\n\
                 model T {{\n  id Int @id @auto\n  @@map(\"{long}\")\n}}\n"
            );
            assert!(
                identifier_length_problems(&prax_schema::parse_schema(&mysql).unwrap()).is_empty()
            );
        }

        /// Foreign key and primary key names are in the clash check: a
        /// table's constraints need names of their own (two relations, a
        /// relation and a unique), and once cut to 63 bytes too.
        #[test]
        fn foreign_key_names_clash() {
            let conflicts =
                |schema: &str| index_name_conflicts(&prax_schema::parse_schema(schema).unwrap());
            let two = "model Org {\n  id Int @id @auto\n  a Member[] @relation(\"a\")\n  \
                       b Member[] @relation(\"b\")\n}\n\
                       model Member {\n  id Int @id @auto\n  aId Int\n  bId Int\n  \
                       a Org @relation(\"a\", fields: [aId], references: [id], map: \"m_fk\")\n  \
                       b Org @relation(\"b\", fields: [bId], references: [id], map: \"m_fk\")\n}\n";
            let found = conflicts(two);
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].contains("\"m_fk\""), "{found:?}");
            assert!(found[0].contains("@relation on a"), "{found:?}");
            let unique = "model Org {\n  id Int @id @auto\n  members Member[]\n}\n\
                          model Member {\n  id Int @id @auto\n  orgId Int @unique(map: \"m_fk\")\n  \
                          org Org @relation(fields: [orgId], references: [id], map: \"m_fk\")\n}\n";
            assert_eq!(conflicts(unique).len(), 1, "{:?}", conflicts(unique));
            // A plain index of the table, or a name in another table, does
            // not clash with a foreign key (it is not a relation).
            let fine = "model Org {\n  id Int @id @auto\n  x Int\n  members Member[]\n  \
                        @@index([x], map: \"m_fk\")\n}\n\
                        model Member {\n  id Int @id @auto\n  orgId Int\n  \
                        org Org @relation(fields: [orgId], references: [id], map: \"m_fk\")\n}\n";
            assert!(conflicts(fine).is_empty(), "{:?}", conflicts(fine));
            // Two derived names that PostgreSQL cuts to one.
            let long = "c".repeat(64);
            let cut = format!(
                "model Org {{\n  id Int @id @auto\n  a Member[] @relation(\"a\")\n  \
                 b Member[] @relation(\"b\")\n}}\n\
                 model Member {{\n  id Int @id @auto\n  {long}1 Int\n  {long}2 Int\n  \
                 a Org @relation(\"a\", fields: [{long}1], references: [id])\n  \
                 b Org @relation(\"b\", fields: [{long}2], references: [id])\n}}\n"
            );
            let found = conflicts(&cut);
            assert!(found.iter().any(|c| c.contains("63 bytes")), "{found:?}");
        }
    }

    mod primary_keys {
        use super::*;

        fn diff_of(source: &str, target: &str) -> SchemaDiff {
            SchemaDiffer::new(prax_schema::parse_schema(target).unwrap())
                .with_source(prax_schema::parse_schema(source).unwrap())
                .diff()
                .unwrap()
        }

        fn pk(name: &str, columns: &[&str]) -> Option<PrimaryKeyDiff> {
            Some(PrimaryKeyDiff {
                name: name.into(),
                columns: columns.iter().map(|c| c.to_string()).collect(),
            })
        }

        fn alter<'a>(diff: &'a SchemaDiff, table: &str) -> &'a ModelAlterDiff {
            diff.alter_models
                .iter()
                .find(|a| a.table_name == table)
                .unwrap_or_else(|| panic!("no alter of {table}: {diff:#?}"))
        }

        /// The key moves to another column: the old key is dropped and the
        /// new one added (under PostgreSQL's `<table>_pkey`), and the new
        /// `@id` column is added NOT NULL.
        #[test]
        fn a_moved_primary_key_is_dropped_and_added() {
            let diff = diff_of(
                "model T {\n  id Int @id @auto\n  name String\n}\n",
                "model T {\n  uid String @id @default(uuid())\n  name String\n}\n",
            );
            let t = alter(&diff, "T");
            assert_eq!(
                t.primary_key,
                Some(PrimaryKeyChange {
                    old: pk("T_pkey", &["id"]),
                    new: pk("T_pkey", &["uid"]),
                })
            );
            let uid = t
                .add_fields
                .iter()
                .find(|f| f.column_name == "uid")
                .unwrap();
            assert!(uid.is_primary_key && !uid.nullable);
        }

        /// The same columns under another name (`map:`) are renamed; the
        /// same key in another column order, or written as `@@id` rather
        /// than `@id`, is no change.
        #[test]
        fn a_renamed_primary_key_and_an_unchanged_one() {
            let diff = diff_of(
                "model T {\n  id Int @id\n}\n",
                "model T {\n  id Int @id(map: \"t_pk\")\n}\n",
            );
            let change = alter(&diff, "T").primary_key.clone().unwrap();
            assert!(change.is_rename(), "{change:?}");
            assert_eq!(change.new, pk("t_pk", &["id"]));
            let same = diff_of(
                "model T {\n  a Int\n  b Int\n  @@id([a, b])\n}\n",
                "model T {\n  a Int\n  b Int\n  @@id([b, a])\n}\n",
            );
            assert!(same.alter_models.is_empty(), "{same:#?}");
            let same = diff_of(
                "model T {\n  id Int @id\n}\n",
                "model T {\n  id Int\n  @@id([id])\n}\n",
            );
            assert!(same.alter_models.is_empty(), "{same:#?}");
        }

        /// A foreign key referencing the old key's columns (here from
        /// another table) is dropped before the key changes and added again
        /// after, the column keeping a unique key.
        #[test]
        fn foreign_keys_on_the_old_key_are_dropped_and_added_again() {
            let member = "model Member {\n  id Int @id @auto\n  orgId Int\n  \
                          org Org @relation(fields: [orgId], references: [id], map: \"m_org\")\n}\n";
            let diff = diff_of(
                &format!("model Org {{\n  id Int @id @auto\n  members Member[]\n}}\n{member}"),
                &format!(
                    "model Org {{\n  id Int @unique @auto\n  uid String @id @default(uuid())\n  \
                     members Member[]\n}}\n{member}"
                ),
            );
            let org = alter(&diff, "Org");
            assert_eq!(
                org.primary_key,
                Some(PrimaryKeyChange {
                    old: pk("Org_pkey", &["id"]),
                    new: pk("Org_pkey", &["uid"]),
                })
            );
            let m = alter(&diff, "Member");
            let names = |fks: &[ForeignKeyDiff]| {
                fks.iter()
                    .map(|f| f.constraint_name.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(names(&m.drop_foreign_keys), ["m_org"]);
            assert_eq!(names(&m.add_foreign_keys), ["m_org"]);
        }
    }

    mod foreign_key_pairing {
        use super::*;

        fn member(relation: &str) -> String {
            format!(
                "model Org {{\n  id Int @id @auto\n  code String @unique\n  members Member[]\n}}\n\
                 model Member {{\n  id Int @id @auto\n  orgId Int\n  orgCode String\n  \
                 org Org @relation({relation})\n}}\n"
            )
        }

        fn alter(source: &str, target: &str) -> Option<ModelAlterDiff> {
            SchemaDiffer::new(prax_schema::parse_schema(&member(target)).unwrap())
                .with_source(prax_schema::parse_schema(&member(source)).unwrap())
                .diff()
                .unwrap()
                .alter_models
                .into_iter()
                .find(|a| a.table_name == "Member")
        }

        fn names(fks: &[ForeignKeyDiff]) -> Vec<&str> {
            fks.iter().map(|f| f.constraint_name.as_str()).collect()
        }

        /// A changed action (or referenced table or columns) is dropped
        /// and added again, under the same name.
        #[test]
        fn a_changed_definition_is_dropped_and_added() {
            let base = "fields: [orgId], references: [id], map: \"member_org_fk\"";
            for (source, target) in [
                (
                    format!("{base}, onDelete: Cascade"),
                    format!("{base}, onDelete: SetNull"),
                ),
                (format!("{base}, onUpdate: Cascade"), base.to_string()),
                (
                    base.to_string(),
                    "fields: [orgCode], references: [code], map: \"member_org_fk\"".to_string(),
                ),
            ] {
                let alter = alter(&source, &target).expect("a change");
                assert_eq!(
                    names(&alter.drop_foreign_keys),
                    ["member_org_fk"],
                    "{target}"
                );
                assert_eq!(
                    names(&alter.add_foreign_keys),
                    ["member_org_fk"],
                    "{target}"
                );
                assert!(alter.rename_foreign_keys.is_empty());
            }
            let alter = alter(
                &format!("{base}, onDelete: Cascade"),
                &format!("{base}, onDelete: SetNull"),
            )
            .unwrap();
            assert_eq!(
                alter.add_foreign_keys[0].on_delete.as_deref(),
                Some("SET NULL")
            );
            assert_eq!(
                alter.drop_foreign_keys[0].on_delete.as_deref(),
                Some("CASCADE")
            );
        }

        /// `NoAction` is what an unspecified action is.
        #[test]
        fn no_action_is_the_default() {
            let base = "fields: [orgId], references: [id], map: \"member_org_fk\"";
            assert!(
                alter(
                    base,
                    &format!("{base}, onDelete: NoAction, onUpdate: NoAction")
                )
                .is_none()
            );
        }

        /// The same definition under another name is renamed to the
        /// schema's name, derived (`fk_<table>_<columns>`) or not.
        #[test]
        fn the_same_definition_under_another_name_is_renamed() {
            let alter = alter(
                "fields: [orgId], references: [id], map: \"Member_orgId_fkey\"",
                "fields: [orgId], references: [id]",
            )
            .expect("a rename");
            assert!(alter.drop_foreign_keys.is_empty());
            assert!(alter.add_foreign_keys.is_empty());
            let renames: Vec<(&str, &str)> = alter
                .rename_foreign_keys
                .iter()
                .map(|r| {
                    (
                        r.old.constraint_name.as_str(),
                        r.new.constraint_name.as_str(),
                    )
                })
                .collect();
            assert_eq!(renames, [("Member_orgId_fkey", "fk_Member_orgId")]);
        }
    }

    mod index_pairing {
        use super::*;

        fn pair(
            source: &[IndexDiff],
            target: &[IndexDiff],
        ) -> (Vec<String>, Vec<String>, Vec<(String, String)>) {
            let (add, drop, change, _) = pair_indexes(source, target, &CanonicalForms::new());
            (
                add.into_iter().map(|i| i.name).collect(),
                drop.into_iter().map(|i| i.name).collect(),
                change
                    .into_iter()
                    .map(|c| (c.old.name, c.new.name))
                    .collect(),
            )
        }

        fn title(name: &str) -> IndexDiff {
            IndexDiff::new(name, "t", vec!["title".into()])
        }

        fn renames(source: &[IndexDiff], target: &[IndexDiff]) -> Vec<(String, String)> {
            let (_, _, _, renames) = pair_indexes(source, target, &CanonicalForms::new());
            renames
                .into_iter()
                .map(|r| (r.old.name, r.new.name))
                .collect()
        }

        fn named(mut index: IndexDiff) -> IndexDiff {
            index.explicit_name = true;
            index
        }

        /// An explicit name that differs from the database's on an
        /// identical index renames it; a derived one does not.
        #[test]
        fn an_explicit_new_name_renames_an_identical_index() {
            assert_eq!(
                renames(&[title("old_name")], &[named(title("new_name"))]),
                vec![("old_name".to_string(), "new_name".to_string())]
            );
            assert_eq!(
                pair(&[title("old_name")], &[named(title("new_name"))]),
                (none(), none(), vec![])
            );
            assert!(renames(&[title("old_name")], &[title("idx_t_title")]).is_empty());
        }

        /// The database's `N(title)` renamed to `M` while a new `N(body)`
        /// is added: one rename, one add, nothing dropped.
        #[test]
        fn a_freed_name_can_be_taken_by_a_new_index() {
            let body = |name: &str| named(IndexDiff::new(name, "t", vec!["body".into()]));
            let source = [title("N")];
            let target = [named(title("M")), body("N")];
            assert_eq!(
                renames(&source, &target),
                vec![("N".to_string(), "M".to_string())]
            );
            assert_eq!(pair(&source, &target), (vec!["N".into()], none(), vec![]));
        }

        /// The database has `foo(x)` and `bar(y)`; the schema names the
        /// index on `x` `bar` and leaves the one on `y` its derived name.
        /// `bar(y)` would keep its name, so `foo` could not take it: `bar`
        /// is renamed to its derived name first. The same goes for a new
        /// index that wants a name a kept one holds.
        #[test]
        fn a_name_a_kept_index_holds_is_freed_first() {
            let on = |name: &str, column: &str| IndexDiff::new(name, "t", vec![column.into()]);
            let source = [on("foo", "x"), on("bar", "y")];
            let target = [named(on("bar", "x")), on("idx_t_y", "y")];
            assert_eq!(
                renames(&source, &target),
                vec![
                    ("foo".to_string(), "bar".to_string()),
                    ("bar".to_string(), "idx_t_y".to_string()),
                ]
            );
            assert_eq!(pair(&source, &target), (none(), none(), vec![]));

            // A new index wants the name.
            let source = [on("bar", "y")];
            let target = [named(on("bar", "z")), on("idx_t_y", "y")];
            assert_eq!(
                renames(&source, &target),
                vec![("bar".to_string(), "idx_t_y".to_string())]
            );
            assert_eq!(pair(&source, &target), (vec!["bar".into()], none(), vec![]));

            // And the SQL renames `bar` out of the way before `foo` takes
            // the name.
            let source = [on("foo", "x"), on("bar", "y")];
            let target = [named(on("bar", "x")), on("idx_t_y", "y")];
            let (_, _, _, rename_indexes) = pair_indexes(&source, &target, &CanonicalForms::new());
            let mut diff = SchemaDiff::default();
            diff.alter_models.push(ModelAlterDiff {
                name: "T".into(),
                table_name: "t".into(),
                rename_indexes,
                ..Default::default()
            });
            assert_eq!(
                crate::sql::PostgresSqlGenerator.generate(&diff).up,
                "ALTER INDEX \"bar\" RENAME TO \"idx_t_y\";\n\n\
                 ALTER INDEX \"foo\" RENAME TO \"bar\";"
            );
        }

        fn none() -> Vec<String> {
            Vec::new()
        }

        /// Stage 1: identical definitions pair whatever their names, so a
        /// B-tree and a partial index on one column both match.
        #[test]
        fn identical_definitions_pair_first_even_on_the_same_columns() {
            let source = [
                title("doc_title_btree"),
                title("doc_active_title").with_predicate("(active = true)"),
            ];
            let target = [
                title("doc_active_title").with_predicate("(active = true)"),
                title("idx_doc_title"),
            ];
            assert_eq!(pair(&source, &target), (none(), none(), vec![]));
        }

        /// Stage 1 prefers the same name among identical definitions:
        /// duplicates pair with their namesakes, not crosswise.
        #[test]
        fn duplicate_definitions_pair_with_their_namesakes() {
            let source = [title("a"), title("b")];
            let target = [title("b"), title("a")];
            assert_eq!(pair(&source, &target), (none(), none(), vec![]));
            // A third identical index is created, not folded into one.
            let target = [title("b"), title("a"), title("c")];
            assert_eq!(pair(&source, &target), (vec!["c".into()], none(), vec![]));
        }

        /// Stage 2: a changed definition under the same name is a change,
        /// even with another index on the same columns.
        #[test]
        fn a_same_name_change_leaves_the_other_index_on_the_column_alone() {
            let source = [
                title("idx_title"),
                title("doc_active_title").with_predicate("(active = true)"),
            ];
            let target = [
                title("idx_title"),
                title("doc_active_title").with_predicate("(active = false)"),
            ];
            assert_eq!(
                pair(&source, &target),
                (
                    none(),
                    none(),
                    vec![("doc_active_title".into(), "doc_active_title".into())]
                )
            );
        }

        /// Stage 3: an index of the same columns and uniqueness under
        /// another name is a change (the introspected name differs from
        /// the schema's derived one).
        #[test]
        fn a_renamed_index_of_the_same_shape_is_a_change() {
            let source = [title("posts_title_idx").with_type(IndexType::Hash)];
            let target = [title("idx_posts_title")];
            assert_eq!(
                pair(&source, &target),
                (
                    none(),
                    none(),
                    vec![("posts_title_idx".into(), "idx_posts_title".into())]
                )
            );
        }

        /// Stage 4: what is left is created or dropped; adding a B-tree
        /// and a partial index on one column creates both.
        #[test]
        fn leftovers_are_added_and_dropped() {
            let source = [IndexDiff::new("old", "t", vec!["slug".into()])];
            let target = [
                IndexDiff::new("idx_t_body", "t", vec!["body".into()]),
                IndexDiff::new("t_active_body", "t", vec!["body".into()]).with_predicate("active"),
            ];
            assert_eq!(
                pair(&source, &target),
                (
                    vec!["idx_t_body".into(), "t_active_body".into()],
                    vec!["old".into()],
                    vec![]
                )
            );
        }

        /// Two HNSW indexes on one vector column (cosine and inner
        /// product) are two indexes.
        #[test]
        fn two_vector_indexes_on_one_column_stay_two() {
            let emb = |name: &str, ops: VectorOps| {
                IndexDiff::new(name, "t", vec!["embedding".into()])
                    .with_type(IndexType::Hnsw)
                    .with_vector_ops(ops)
            };
            let source = [
                emb("t_embedding_idx", VectorOps::Cosine),
                emb("ip_idx", VectorOps::InnerProduct),
            ];
            let target = [
                emb("idx_t_embedding", VectorOps::Cosine),
                emb("ip_idx", VectorOps::InnerProduct),
            ];
            assert_eq!(pair(&source, &target), (none(), none(), vec![]));
        }

        /// A pgvector parameter left out is pgvector's default: an index
        /// created with `m = 16`, `ef_construction = 64` or `lists = 100`
        /// matches one declared without them, and not one declaring
        /// another value.
        #[test]
        fn pgvector_parameters_default_to_pgvectors_defaults() {
            let hnsw = |name: &str| {
                IndexDiff::new(name, "t", vec!["embedding".into()])
                    .with_type(IndexType::Hnsw)
                    .with_vector_ops(VectorOps::Cosine)
            };
            let ivf = |name: &str| {
                IndexDiff::new(name, "t", vec!["embedding".into()])
                    .with_type(IndexType::IvfFlat)
                    .with_vector_ops(VectorOps::L2)
            };
            let explicit_defaults = [
                hnsw("h").with_hnsw_m(16).with_hnsw_ef_construction(64),
                ivf("i").with_ivfflat_lists(100),
            ];
            assert_eq!(
                pair(&explicit_defaults, &[hnsw("h"), ivf("i")]),
                (none(), none(), vec![])
            );
            assert_eq!(
                pair(&[hnsw("h"), ivf("i")], &explicit_defaults),
                (none(), none(), vec![])
            );
            let changed = pair(
                &explicit_defaults,
                &[hnsw("h").with_hnsw_m(32), ivf("i").with_ivfflat_lists(50)],
            );
            assert_eq!(changed.2.len(), 2, "{changed:?}");
            let changed = pair(&[hnsw("h")], &[hnsw("h").with_hnsw_ef_construction(128)]);
            assert_eq!(changed.2.len(), 1, "{changed:?}");
        }

        fn alter(source: &str, target: &str) -> Option<ModelAlterDiff> {
            let schema = |attrs: &str| {
                prax_schema::validate_schema(&format!(
                    "model T {{\n id Int @id\n title String\n body String\n \
                     active Boolean\n {attrs}\n}}\n"
                ))
                .unwrap()
            };
            SchemaDiffer::new(schema(target))
                .with_source(schema(source))
                .diff()
                .unwrap()
                .alter_models
                .into_iter()
                .next()
        }

        /// End to end through the differ: the docs' B-tree plus partial
        /// index on one column converge, and adding both on another column
        /// creates both.
        #[test]
        fn the_differ_keeps_same_column_indexes_apart() {
            let both = "@@index([title])\n \
                        @@index([title], where: \"active = true\", map: \"doc_active_title\")";
            assert!(alter(both, both).is_none());
            let more = format!(
                "{both}\n @@index([body])\n \
                 @@index([body], where: \"active\", map: \"doc_active_body\")"
            );
            let alter = alter(both, &more).expect("two indexes to add");
            let added: Vec<&str> = alter.add_indexes.iter().map(|i| i.name.as_str()).collect();
            assert_eq!(added, vec!["doc_active_body", "idx_T_body"]);
            assert!(alter.drop_indexes.is_empty() && alter.change_indexes.is_empty());
        }

        /// Recreating a unique index a foreign key references is an error
        /// at generation naming the foreign key; one nothing references is
        /// recreated.
        #[test]
        fn a_unique_index_a_foreign_key_references_is_not_recreated() {
            let schema = |unique: &str| {
                prax_schema::validate_schema(&format!(
                    "model Org {{\n id Int @id\n code String\n slug String\n {unique}\n \
                     @@unique([slug], map: \"org_slug\")\n members Member[]\n}}\n\
                     model Member {{\n id Int @id\n orgCode String\n \
                     org Org @relation(fields: [orgCode], references: [code], map: \"member_org_fk\")\n}}\n"
                ))
                .unwrap()
            };
            let source = schema("@@unique([code], map: \"org_code\", constraint: true)");
            let error = SchemaDiffer::new(schema(
                "@@unique([code], map: \"org_code\", nulls: NotDistinct)",
            ))
            .with_source(source.clone())
            .diff()
            .unwrap_err()
            .to_string();
            assert!(
                error.contains("\"org_code\"")
                    && error.contains("foreign key \"member_org_fk\" on \"Member\""),
                "{error}"
            );
            // An unreferenced unique index changes as usual.
            let diff = SchemaDiffer::new(schema(
                "@@unique([code], map: \"org_code\", constraint: true)\n \
                 @@index([slug], map: \"org_slug_idx\")",
            ))
            .with_source(source)
            .diff()
            .unwrap();
            assert_eq!(diff.alter_models[0].add_indexes.len(), 1);
        }

        /// An index the database has that a schema cannot declare
        /// (`unmanaged: true`) is never dropped, changed or recreated, and
        /// a schema index of its name is taken to be it, with a warning.
        #[test]
        fn unmanaged_indexes_are_left_alone() {
            let schema = |attrs: &str| {
                prax_schema::validate_schema(&format!(
                    "model T {{\n id Int @id\n tenant Int\n name String\n{attrs}}}\n"
                ))
                .unwrap()
            };
            let source = schema(
                " @@index([], map: \"t_tenant_lower_name\", unmanaged: true)\n \
                 @@index([tenant], map: \"t_tenant\")\n",
            );
            // Undeclared: not dropped (the plain index on tenant is).
            let diff = SchemaDiffer::new(schema(""))
                .with_source(source.clone())
                .diff()
                .unwrap();
            let names: Vec<&str> = diff.alter_models[0]
                .drop_indexes
                .iter()
                .map(|i| i.name.as_str())
                .collect();
            assert_eq!(names, vec!["t_tenant"]);
            // Declared by name: nothing to do, with a warning.
            let diff = SchemaDiffer::new(schema(
                " @@index([tenant], map: \"t_tenant_lower_name\")\n \
                 @@index([tenant], map: \"t_tenant\")\n",
            ))
            .with_source(source)
            .diff()
            .unwrap();
            assert!(diff.alter_models.is_empty(), "{:?}", diff.alter_models);
            assert!(
                diff.warnings
                    .iter()
                    .any(|w| w.contains("\"t_tenant_lower_name\"") && w.contains("not compared")),
                "{:?}",
                diff.warnings
            );
        }

        /// A composite foreign key is matched on its full column set (in
        /// any order) against the unique it references.
        #[test]
        fn a_unique_a_composite_foreign_key_references_is_not_recreated() {
            let schema = |unique: &str| {
                prax_schema::validate_schema(&format!(
                    "model Org {{\n id Int @id\n slug String\n {unique}\n members Member[]\n}}\n\
                     model Member {{\n id Int @id\n orgId Int\n orgSlug String\n \
                     org Org @relation(fields: [orgSlug, orgId], references: [slug, id], \
                     map: \"member_org_fk\")\n}}\n"
                ))
                .unwrap()
            };
            let error = SchemaDiffer::new(schema(
                "@@unique([id, slug], map: \"org_key\", nulls: NotDistinct)",
            ))
            .with_source(schema(
                "@@unique([id, slug], map: \"org_key\", constraint: true)",
            ))
            .diff()
            .unwrap_err()
            .to_string();
            assert!(error.contains("foreign key \"member_org_fk\""), "{error}");
        }

        /// A field-level `@unique` and a single-column `@@unique` are the
        /// same UNIQUE constraint; adding or removing `@unique` on an
        /// existing column is a change of the table.
        #[test]
        fn field_level_unique_pairs_with_a_single_column_unique() {
            let field = |unique: &str| {
                prax_schema::validate_schema(&format!(
                    "model T {{\n id Int @id\n email String {unique}\n code String\n}}\n"
                ))
                .unwrap()
            };
            let model = |attr: &str| {
                prax_schema::validate_schema(&format!(
                    "model T {{\n id Int @id\n email String\n code String\n {attr}\n}}\n"
                ))
                .unwrap()
            };
            let diff = |source: Schema, target: Schema| {
                SchemaDiffer::new(target)
                    .with_source(source)
                    .diff()
                    .unwrap()
                    .alter_models
                    .into_iter()
                    .next()
            };
            // The database's `email @unique(map: "uq_T_email")` is the
            // schema's `@@unique([email])`.
            assert!(
                diff(
                    field("@unique(map: \"uq_T_email\")"),
                    model("@@unique([email])")
                )
                .is_none()
            );
            assert!(diff(field("@unique"), field("@unique")).is_none());
            let added = diff(field(""), field("@unique")).expect("a constraint to add");
            assert_eq!(added.add_indexes.len(), 1);
            assert_eq!(added.add_indexes[0].name, "T_email_key");
            assert!(added.add_indexes[0].unique);
            let dropped = diff(field("@unique"), field("")).expect("a constraint to drop");
            assert_eq!(dropped.drop_indexes.len(), 1);
            assert_eq!(dropped.drop_indexes[0].name, "T_email_key");
            assert!(dropped.drop_indexes[0].constraint);
        }
    }

    /// `@@index` / `@@unique` options: method, operator class, predicate,
    /// `NULLS NOT DISTINCT`, storage parameters.
    mod index_options {
        use super::*;

        fn schema(src: &str) -> Schema {
            prax_schema::validate_schema(src).unwrap()
        }

        const COLUMNS: &str = "id Int @id\n tags String[]\n doc Json\n email String\n \
                               active Boolean\n emb Vector @dim(3)\n";

        fn model(attrs: &str) -> Schema {
            schema(&format!("model T {{\n {COLUMNS} {attrs}\n}}\n"))
        }

        fn indexes(attrs: &str) -> Vec<IndexDiff> {
            let schema = model(attrs);
            extract_index_diffs(&schema.models["T"], &schema).unwrap()
        }

        fn error(attrs: &str) -> String {
            let target =
                prax_schema::parse_schema(&format!("model T {{\n {COLUMNS} {attrs}\n}}\n"))
                    .unwrap();
            extract_index_diffs(&target.models["T"], &target)
                .unwrap_err()
                .to_string()
        }

        /// `ops:` names one operator class for every column, or one per
        /// column; a list of another length is an error.
        #[test]
        fn ops_is_one_for_every_column_or_one_per_column() {
            let i = &indexes("@@index([id, email], type: Gin, ops: [int4_ops, gin_trgm_ops])")[0];
            assert_eq!(
                i.column_opclasses(),
                vec![
                    Some("int4_ops".to_string()),
                    Some("gin_trgm_ops".to_string())
                ]
            );
            let e = error("@@index([email, doc], ops: \"text_pattern_ops\")");
            assert!(e.contains("column \"doc\""), "{e}");
            let i = &indexes("@@index([email, active], ops: [\"text_pattern_ops\", bool_ops])")[0];
            assert_eq!(
                i.column_opclasses(),
                vec![
                    Some("text_pattern_ops".to_string()),
                    Some("bool_ops".to_string())
                ]
            );
            let e = error("@@index([id, email, active], ops: [int4_ops, text_ops])");
            assert!(e.contains("lists 2 operator classes for 3 columns"), "{e}");
        }

        /// A well-known operator class on a column of another type is an
        /// error at generation, naming the column and, for one operator
        /// class on several columns, the per-column form.
        #[test]
        fn an_operator_class_for_another_type_is_an_error() {
            let e = error("@@index([id, email], type: Gin, ops: gin_trgm_ops)");
            assert!(
                e.contains("model T")
                    && e.contains("`gin_trgm_ops` does not apply to column \"id\"")
                    && e.contains("ops: [<id's>, gin_trgm_ops]"),
                "{e}"
            );
            let e = error("@@index([doc], type: Gin, ops: gin_trgm_ops)");
            assert!(e.contains("column \"doc\" of type `JSONB`"), "{e}");
            let e = error("@@index([email], type: Gin, ops: jsonb_path_ops)");
            assert!(e.contains("`jsonb_path_ops` does not apply"), "{e}");
            // One unknown to prax is left to PostgreSQL.
            assert_eq!(indexes("@@index([id], ops: my_int_ops)").len(), 1);
        }

        /// Column orders compare as PostgreSQL applies them: one that
        /// spells out a default is the same index, any other is not.
        #[test]
        fn column_orders_compare_with_their_defaults() {
            let matches = |db: &str, schema: &str| {
                let index = |columns: &str| indexes(&format!("@@index([{columns}])")).remove(0);
                index_matches(&index(db), &index(schema), &CanonicalForms::new())
            };
            for same in [
                ("id", "id(sort: Asc)"),
                ("id", "id(sort: Asc, nulls: Last)"),
                ("id(sort: Desc)", "id(sort: Desc, nulls: First)"),
                ("id(nulls: First)", "id(sort: Asc, nulls: First)"),
                (
                    "id, email(sort: Desc)",
                    "id(nulls: Last), email(sort: Desc)",
                ),
            ] {
                assert!(matches(same.0, same.1), "{same:?}");
                assert!(matches(same.1, same.0), "{same:?}");
            }
            for other in [
                ("id", "id(sort: Desc)"),
                ("id", "id(nulls: First)"),
                ("id(sort: Desc)", "id(sort: Desc, nulls: Last)"),
                ("id(sort: Desc), email", "id, email(sort: Desc)"),
            ] {
                assert!(!matches(other.0, other.1), "{other:?}");
                assert!(!matches(other.1, other.0), "{other:?}");
            }
        }

        /// A changed order recreates the index, reversibly; `@@unique` with
        /// one is a unique index, never a constraint.
        #[test]
        fn a_changed_order_recreates_the_index() {
            use crate::sql::PostgresSqlGenerator;
            let sql = |source: &str, target: &str| {
                let diff = SchemaDiffer::new(model(target))
                    .with_source(model(source))
                    .with_backend(SqlBackend::Postgres)
                    .diff()
                    .unwrap();
                PostgresSqlGenerator.generate(&diff)
            };
            let options = "where: \"active\", map: \"i\"";
            let plain = format!("@@index([id, email], {options})");
            let desc = format!("@@index([id, email(sort: Desc)], {options})");
            let changed = sql(&plain, &desc);
            assert!(changed.up.contains("DROP INDEX"), "{}", changed.up);
            let create = "CREATE INDEX \"i\" ON \"T\"(\"id\", \"email\" DESC) WHERE active;";
            assert!(changed.up.contains(create), "{}", changed.up);
            assert!(
                changed
                    .down
                    .contains("CREATE INDEX \"i\" ON \"T\"(\"id\", \"email\") WHERE active;"),
                "{}",
                changed.down
            );
            assert_eq!(sql(&desc, &desc).up, "");
            // Dropped, it comes back in the rollback with its order.
            assert!(sql(&desc, "").down.contains(create));

            let unique = sql("", "@@unique([id, email(sort: Desc)])").up;
            assert_eq!(
                unique,
                "CREATE UNIQUE INDEX \"uq_T_id_email\" ON \"T\"(\"id\", \"email\" DESC);"
            );
            let from_constraint = sql(
                "@@unique([id, email], map: \"u\", constraint: true)",
                "@@unique([id, email(sort: Desc)], map: \"u\")",
            )
            .up;
            assert!(
                from_constraint.contains("DROP CONSTRAINT")
                    && from_constraint.contains("CREATE UNIQUE INDEX \"u\""),
                "{from_constraint}"
            );
        }

        /// The backends without `NULLS FIRST | LAST` in an index refuse a
        /// column's `nulls:`; DuckDB, whose indexes have no order, `sort:
        /// Desc` too. Only a B-tree index has an order at all.
        #[test]
        fn an_order_the_backend_cannot_honour_is_an_error() {
            let refused = |backend, columns: &str| {
                diff_for(backend, &format!("@@index([{columns}])"))
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_default()
            };
            for backend in [SqlBackend::MySql, SqlBackend::Sqlite, SqlBackend::Mssql] {
                assert_eq!(refused(backend, "id, email(sort: Desc)"), "");
                let e = refused(backend, "email(sort: Desc, nulls: Last)");
                assert!(
                    e.contains("`nulls:` on an index column is not supported"),
                    "{e}"
                );
            }
            let e = refused(SqlBackend::DuckDb, "email(sort: Desc)");
            assert!(e.contains("`sort: Desc` on an index column is not"), "{e}");
            assert_eq!(refused(SqlBackend::DuckDb, "email(sort: Asc)"), "");
            // Refused by the validator before this, for a schema it reads.
            let e = error("@@index([doc(sort: Desc)], type: Gin)");
            assert!(e.contains("only a B-tree index sorts its columns"), "{e}");
        }

        /// Operator classes compare column by column: an introspected index
        /// with per-column defaults matches none declared, or the same
        /// ones named; a mixed one matches the same per-column list.
        #[test]
        fn operator_classes_compare_per_column() {
            let matches = |db: &str, schema: &str| {
                index_matches(&indexes(db)[0], &indexes(schema)[0], &CanonicalForms::new())
            };
            let defaults =
                "@@index([email, id], map: \"i\", defaultOps: [\"text_ops\", \"int4_ops\"])";
            assert!(matches(defaults, "@@index([email, id], map: \"i\")"));
            assert!(matches(
                defaults,
                "@@index([email, id], map: \"i\", ops: [text_ops, int4_ops])"
            ));
            assert!(!matches(
                defaults,
                "@@index([email, id], map: \"i\", ops: [text_pattern_ops, int4_ops])"
            ));
            let mixed = "@@index([id, email], type: Gin, map: \"i\", ops: [\"int4_ops\", \"gin_trgm_ops\"])";
            assert!(matches(
                mixed,
                "@@index([id, email], type: Gin, map: \"i\", ops: [int4_ops, gin_trgm_ops])"
            ));
            assert!(!matches(
                mixed,
                "@@index([id, email], type: Gin, map: \"i\")"
            ));
        }

        #[test]
        fn every_documented_option_is_read() {
            let i = &indexes("@@index([email], type: Hash)")[0];
            assert_eq!(i.index_type, Some(IndexType::Hash));
            let i = &indexes("@@index([doc], type: Gin, ops: jsonb_path_ops)")[0];
            assert_eq!(i.index_type, Some(IndexType::Gin));
            assert_eq!(i.column_opclasses()[0].as_deref(), Some("jsonb_path_ops"));
            let i = &indexes("@@index([tags], type: GIN)")[0];
            assert_eq!(i.index_type, Some(IndexType::Gin));
            assert_eq!(i.column_opclasses()[0], None);
            let i = &indexes("@@index([emb], type: Hnsw, ops: L2, m: 32, ef_construction: 128)")[0];
            assert_eq!(i.column_opclasses()[0].as_deref(), Some("vector_l2_ops"));
            assert_eq!((i.hnsw_m, i.hnsw_ef_construction), (Some(32), Some(128)));
            let i = &indexes("@@index([emb], type: IvfFlat, ops: InnerProduct, lists: 100)")[0];
            assert_eq!(i.column_opclasses()[0].as_deref(), Some("vector_ip_ops"));
            assert_eq!(i.ivfflat_lists, Some(100));
            // A vector index without `ops:` is created with Cosine.
            let i = &indexes("@@index([emb], type: Hnsw)")[0];
            assert_eq!(
                i.column_opclasses()[0].as_deref(),
                Some("vector_cosine_ops")
            );
            let i = &indexes("@@index([email], where: \"active = true\")")[0];
            assert_eq!(i.predicate.as_deref(), Some("active = true"));
            let i = &indexes("@@unique([email], where: \"active\", nulls: NotDistinct)")[0];
            assert!(i.unique && i.nulls_not_distinct);
            assert_eq!(i.predicate.as_deref(), Some("active"));
            let i = &indexes("@@index([email], type: SpGist)")[0];
            assert_eq!(i.index_type, Some(IndexType::SpGist));
        }

        #[test]
        fn a_malformed_or_misplaced_option_is_an_error_naming_model_and_index() {
            for (attrs, problem) in [
                (
                    "@@index([email], type: Bogus)",
                    "unknown index type `Bogus`",
                ),
                (
                    "@@index([doc], type: Gin, ops: Cosine)",
                    "needs `type: Hnsw`",
                ),
                ("@@index([email], m: 16)", "`m:` needs `type: Hnsw`"),
                (
                    "@@index([emb], type: Hnsw, lists: 10)",
                    "`lists:` needs `type: IvfFlat`",
                ),
                ("@@index([email], nulls: NotDistinct)", "@@unique only"),
                (
                    "@@unique([email], nulls: Sometimes)",
                    "unknown `nulls: Sometimes`",
                ),
                ("@@index([email], where: 3)", "not a condition"),
                ("@@index([email], where: \"\")", "`where:` must be"),
            ] {
                let err = error(attrs);
                assert!(
                    err.contains("model T") && (err.contains("idx_T_") || err.contains("uq_T_")),
                    "{attrs}: {err}"
                );
                assert!(err.contains(problem), "{attrs}: {err}");
            }
        }

        fn diff_for(backend: SqlBackend, attrs: &str) -> MigrateResult<SchemaDiff> {
            SchemaDiffer::new(model(attrs)).with_backend(backend).diff()
        }

        #[test]
        fn an_option_the_backend_cannot_honour_is_an_error() {
            let err = diff_for(
                SqlBackend::MySql,
                "@@index([doc], type: Gin, map: \"t_doc\")",
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("\"t_doc\"") && err.contains("model T") && err.contains("Gin"),
                "{err}"
            );
            for backend in [SqlBackend::Sqlite, SqlBackend::Mssql, SqlBackend::DuckDb] {
                let err = diff_for(backend, "@@index([email], where: \"active\")")
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("`where:`"), "{backend:?}: {err}");
            }
            let err = diff_for(SqlBackend::Postgres, "@@index([email], type: FullText)")
                .unwrap_err()
                .to_string();
            assert!(err.contains("FullText") && err.contains("model T"), "{err}");
            // What each backend honours passes.
            diff_for(SqlBackend::MySql, "@@index([email], type: FullText)").unwrap();
            diff_for(
                SqlBackend::Postgres,
                "@@index([emb], type: Hnsw, ops: Cosine)\n @@unique([email], where: \"active\")",
            )
            .unwrap();
        }

        /// A `@@unique` without `where:` (and without a method, operator
        /// class or parameters) is a UNIQUE constraint whether its table
        /// is created or altered, `NULLS NOT DISTINCT` included; a database
        /// that has it either way (constraint or unique index) does not
        /// change.
        #[test]
        fn a_plain_unique_is_a_constraint_when_created_and_when_added() {
            use crate::sql::PostgresSqlGenerator;
            let g = PostgresSqlGenerator;
            for (attrs, nulls) in [
                ("@@unique([email, active])", ""),
                (
                    "@@unique([email, active], nulls: NotDistinct)",
                    " NULLS NOT DISTINCT",
                ),
            ] {
                let diff = SchemaDiffer::new(model(attrs)).diff().unwrap();
                assert!(diff.create_indexes.is_empty(), "{attrs}");
                let sql = g.generate(&diff).up;
                assert!(
                    sql.contains(&format!(
                        "CONSTRAINT \"uq_T_email_active\" UNIQUE{nulls} (\"email\", \"active\")"
                    )),
                    "{sql}"
                );

                let diff = SchemaDiffer::new(model(attrs))
                    .with_source(model(""))
                    .diff()
                    .unwrap();
                let add = &diff.alter_models[0].add_indexes;
                assert!(add.len() == 1 && add[0].constraint, "{add:?}");
                let sql = g.generate(&diff).up;
                assert_eq!(
                    sql,
                    format!(
                        "ALTER TABLE \"T\" ADD CONSTRAINT \"uq_T_email_active\" UNIQUE{nulls} \
                         (\"email\", \"active\");"
                    )
                );

                // Read back as a constraint, or as a unique index made by
                // hand: nothing to do.
                for source in [attrs.replace(')', ", constraint: true)"), attrs.to_string()] {
                    let diff = SchemaDiffer::new(model(attrs))
                        .with_source(model(&source))
                        .diff()
                        .unwrap();
                    assert!(diff.alter_models.is_empty(), "{source}: {diff:?}");
                }
            }
            // One with a method stays an index.
            let diff = SchemaDiffer::new(model("@@unique([email], type: Hash)"))
                .with_source(model(""))
                .diff();
            if let Ok(diff) = diff {
                assert!(
                    diff.alter_models[0]
                        .add_indexes
                        .iter()
                        .all(|i| !i.constraint)
                );
            }
        }

        #[test]
        fn a_partial_unique_is_created_as_an_index() {
            let diff = SchemaDiffer::new(model("@@unique([email], where: \"active\")"))
                .diff()
                .unwrap();
            assert!(diff.create_models[0].unique_constraints.is_empty());
            assert_eq!(diff.create_indexes.len(), 1);
            assert!(diff.create_indexes[0].unique);
        }

        /// The database's index (as introspection describes it) against the
        /// schema's.
        fn changes(source: &str, target: &str, forms: CanonicalForms) -> Vec<IndexChange> {
            let source =
                prax_schema::parse_schema(&format!("model T {{\n {COLUMNS} {source}\n}}\n"))
                    .unwrap();
            SchemaDiffer::new(model(target))
                .with_source(source)
                .with_canonical_forms(forms)
                .diff()
                .unwrap()
                .alter_models
                .into_iter()
                .flat_map(|a| {
                    assert!(
                        a.add_indexes.is_empty() && a.drop_indexes.is_empty(),
                        "{a:?}"
                    );
                    a.change_indexes
                })
                .collect()
        }

        #[test]
        fn a_definition_change_is_a_recreate_and_no_change_is_none() {
            let none = CanonicalForms::new;
            // Method.
            let c = changes(
                "@@index([email], type: hash, map: \"t_email\")",
                "@@index([email])",
                none(),
            );
            assert_eq!(c.len(), 1);
            assert_eq!(c[0].old.name, "t_email");
            assert_eq!(c[0].old.index_type, Some(IndexType::Hash));
            assert_eq!(c[0].new.index_type, None);
            assert!(
                changes("@@index([email], type: btree)", "@@index([email])", none()).is_empty()
            );
            assert!(
                changes(
                    "@@index([email], type: hash)",
                    "@@index([email], type: Hash)",
                    none()
                )
                .is_empty()
            );
            // Operator class: an explicit default one matches; another does not.
            let introspected = "@@index([doc], type: gin, defaultOps: \"jsonb_ops\")";
            assert!(changes(introspected, "@@index([doc], type: Gin)", none()).is_empty());
            assert!(
                changes(
                    introspected,
                    "@@index([doc], type: Gin, ops: jsonb_ops)",
                    none()
                )
                .is_empty()
            );
            assert_eq!(
                changes(
                    introspected,
                    "@@index([doc], type: Gin, ops: jsonb_path_ops)",
                    none()
                )
                .len(),
                1
            );
            assert!(
                changes(
                    "@@index([emb], type: hnsw, ops: \"vector_cosine_ops\")",
                    "@@index([emb], type: Hnsw, ops: Cosine)",
                    none()
                )
                .is_empty()
            );
            assert_eq!(
                changes(
                    "@@index([emb], type: hnsw, ops: \"vector_cosine_ops\")",
                    "@@index([emb], type: Hnsw, ops: L2)",
                    none()
                )
                .len(),
                1
            );
            // Storage parameters and NULLS NOT DISTINCT.
            assert_eq!(
                changes(
                    "@@index([emb], type: hnsw, ops: \"vector_cosine_ops\")",
                    "@@index([emb], type: Hnsw, m: 32)",
                    none()
                )
                .len(),
                1
            );
            assert_eq!(
                changes(
                    "@@unique([email, active])",
                    "@@unique([email, active], nulls: NotDistinct)",
                    none()
                )
                .len(),
                1
            );
        }

        #[test]
        fn predicates_compare_in_postgres_form() {
            // One prax reads itself needs no rendering.
            let same = "@@index([email], where: \"(active = true)\")";
            let typed = "@@index([email], where: active = true)";
            assert!(changes(same, typed, CanonicalForms::new()).is_empty());
            assert!(canonical_requests(&model(same), &model(typed)).is_empty());
            let source = "@@index([email], where: \"(email ~~ 'a%'::text)\")";
            let target = "@@index([email], where: \"email LIKE 'a%'\")";
            assert_eq!(changes(source, target, CanonicalForms::new()).len(), 1);
            let request = CanonicalRequest {
                kind: CanonicalKind::Predicate { table: "T".into() },
                expression: "email LIKE 'a%'".into(),
            };
            let source_schema =
                prax_schema::parse_schema(&format!("model T {{\n {COLUMNS} {source}\n}}\n"))
                    .unwrap();
            assert_eq!(
                canonical_requests(&source_schema, &model(target)),
                vec![request.clone()]
            );
            let mut forms = CanonicalForms::new();
            forms.insert(&request, "(email ~~ 'a%'::text)");
            assert!(changes(source, target, forms.clone()).is_empty());
            // A real predicate change is a change.
            let mut other = CanonicalForms::new();
            let request = CanonicalRequest {
                expression: "email LIKE 'b%'".into(),
                ..request
            };
            other.insert(&request, "(email ~~ 'b%'::text)");
            assert_eq!(
                changes(
                    source,
                    "@@index([email], where: \"email LIKE 'b%'\")",
                    other
                )
                .len(),
                1
            );
            // Unchanged as written: nothing to render.
            assert!(canonical_requests(&model(target), &model(target)).is_empty());
        }
    }

    /// Sort-ordered indexes a migration drops, and UNIQUE constraints SQLite
    /// cannot.
    mod lost_indexes {
        use super::*;

        fn doc(attributes: &str) -> Schema {
            prax_schema::parse_schema(&format!(
                "model Doc {{\n  id Int @id\n  userId Int @map(\"user_id\")\n  at DateTime\n\n  \
                 {attributes}\n  @@map(\"docs\")\n}}\n"
            ))
            .unwrap()
        }

        fn diff(from: &str, to: &str) -> MigrateResult<SchemaDiff> {
            SchemaDiffer::new(doc(to)).with_source(doc(from)).diff()
        }

        fn warnings(from: &str, to: &str) -> Vec<String> {
            lost_index_order_warnings(&diff(from, to).unwrap(), &doc(to))
        }

        /// The warning names the index, and the line it shows keeps it.
        #[test]
        fn a_dropped_sort_order_is_warned_about_with_its_declaration() {
            for declared in [
                "@@index([userId, at(sort: Desc)], where: id > 0, map: \"docs_recent\")",
                "@@unique([at(sort: Desc, nulls: Last)], ops: x_ops, nulls: NotDistinct, map: \
                 \"docs_recent\")",
                "@@index([userId, at(nulls: First)], ops: [a_ops, b_ops], map: \"docs_recent\")",
            ] {
                let found = warnings(declared, "");
                assert_eq!(found.len(), 1, "{found:?}");
                assert!(found[0].contains("\"docs_recent\" on \"docs\" is dropped"));
                assert!(
                    found[0].contains(&format!("`{declared}` on model Doc")),
                    "{found:?}"
                );
                assert!(warnings(declared, declared).is_empty());
            }
        }

        /// Losing only the order is said too; choosing another is not, nor
        /// is dropping an index without one.
        #[test]
        fn only_a_lost_sort_order_is_warned_about() {
            let desc = "@@index([at(sort: Desc)], map: \"docs_at\")";
            let found = warnings(desc, "@@index([at], map: \"docs_at\")");
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].contains("without its sort order"), "{found:?}");
            let last = "@@index([at(sort: Desc, nulls: Last)], map: \"docs_at\")";
            assert!(warnings(desc, last).is_empty());
            assert!(warnings("@@index([at], map: \"docs_at\")", "").is_empty());
        }

        /// An index on a column the schema no longer has is reported without
        /// an `@@index` to keep it, which could not name the column.
        #[test]
        fn an_index_of_a_dropped_column_has_no_suggestion() {
            let desc = "@@index([at(sort: Desc)], map: \"docs_at\")";
            let mut to = doc("");
            for model in to.models.values_mut() {
                model.fields.shift_remove("at");
            }
            let diff = SchemaDiffer::new(to.clone())
                .with_source(doc(desc))
                .diff()
                .unwrap();
            let found = lost_index_order_warnings(&diff, &to);
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].contains("is dropped"), "{found:?}");
            assert!(!found[0].contains("@@index"), "{found:?}");
        }

        const CONSTRAINT: &str = "@@unique([userId, at], map: \"sqlite_autoindex_docs_1\")";

        /// SQLite cannot drop or change a UNIQUE constraint of an existing
        /// table, so the diff fails instead of the migration.
        #[test]
        fn a_sqlite_unique_constraint_is_not_dropped_or_changed() {
            for to in ["", "@@unique([userId, at(sort: Desc)], map: \"docs_ua\")"] {
                let error = diff(CONSTRAINT, to).unwrap_err().to_string();
                assert!(
                    error.contains("\"docs\" (user_id, at)") && error.contains("rebuild the table"),
                    "{error}"
                );
            }
            // An index created on its own can be.
            let index = "@@unique([userId, at], map: \"docs_ua\")";
            assert_eq!(
                diff(index, "").unwrap().alter_models[0].drop_indexes.len(),
                1
            );
        }

        /// SQLite does not report the constraint's name, so a schema naming
        /// it changes nothing.
        #[test]
        fn a_named_sqlite_unique_constraint_is_not_renamed() {
            let named = diff(CONSTRAINT, "@@unique([userId, at], map: \"docs_ua\")").unwrap();
            assert!(named.is_empty(), "{}", named.summary());
        }
    }

    /// Column types: introspected types prax has no mapping for, native
    /// `@db.*` types, scalar lists and the PostgreSQL-only checks.
    mod column_types {
        use super::*;
        use prax_schema::ast::{Ident, Span, TypeModifier};

        fn schema(src: &str) -> Schema {
            prax_schema::validate_schema(src).unwrap()
        }

        /// `src` with a column of introspected type `udt` prax cannot map
        /// added to model `model`.
        fn with_unsupported(src: &str, model: &str, column: &str, udt: &str) -> Schema {
            let mut s = schema(src);
            let m = s.models.get_mut(model).unwrap();
            let span = Span::new(0, 0);
            m.add_field(Field::new(
                Ident::new(column, span),
                FieldType::Unsupported(udt.into()),
                TypeModifier::Required,
                vec![],
                span,
            ));
            s
        }

        const BASE: &str = "model Doc {\n id Int @id\n}\n";

        #[test]
        fn an_unsupported_column_missing_from_the_target_is_never_dropped() {
            let source = with_unsupported(BASE, "Doc", "span", "interval");
            let diff = SchemaDiffer::new(schema(BASE))
                .with_source(source)
                .diff()
                .unwrap();
            assert!(diff.alter_models.is_empty(), "{:?}", diff.alter_models);
            assert!(diff.warnings.is_empty(), "{:?}", diff.warnings);
        }

        #[test]
        fn an_unsupported_column_declared_with_its_native_type_compares_equal() {
            let source = with_unsupported(BASE, "Doc", "span", "interval");
            let target = schema("model Doc {\n id Int @id\n span String @db.Interval\n}\n");
            let diff = SchemaDiffer::new(target)
                .with_source(source)
                .diff()
                .unwrap();
            assert!(diff.alter_models.is_empty(), "{:?}", diff.alter_models);
            assert!(diff.warnings.is_empty(), "{:?}", diff.warnings);
        }

        #[test]
        fn an_unsupported_column_declared_with_another_type_warns_without_ddl() {
            let source = with_unsupported(BASE, "Doc", "span", "interval");
            let target = schema("model Doc {\n id Int @id\n span String\n}\n");
            let diff = SchemaDiffer::new(target)
                .with_source(source)
                .diff()
                .unwrap();
            assert!(diff.alter_models.is_empty(), "{:?}", diff.alter_models);
            assert_eq!(diff.warnings.len(), 1, "{:?}", diff.warnings);
            let w = &diff.warnings[0];
            assert!(
                w.contains("\"Doc\".\"span\"") && w.contains("interval"),
                "{w}"
            );
            assert!(w.contains("TEXT"), "{w}");
        }

        /// An unsupported list (`String[] @db.Interval`) is the introspected
        /// `interval[]`: equal, no warning.
        #[test]
        fn an_unsupported_list_declared_with_its_native_type_compares_equal() {
            let source = with_unsupported(BASE, "Doc", "spans", "interval[]");
            let target = schema("model Doc {\n id Int @id\n spans String[] @db.Interval\n}\n");
            let diff = SchemaDiffer::new(target)
                .with_source(source)
                .diff()
                .unwrap();
            assert!(diff.alter_models.is_empty(), "{:?}", diff.alter_models);
            assert!(diff.warnings.is_empty(), "{:?}", diff.warnings);
            // A list is not its element.
            let source = with_unsupported(BASE, "Doc", "spans", "interval");
            let target = schema("model Doc {\n id Int @id\n spans String[] @db.Interval\n}\n");
            let diff = SchemaDiffer::new(target)
                .with_source(source)
                .diff()
                .unwrap();
            assert!(diff.alter_models.is_empty(), "{:?}", diff.alter_models);
            assert_eq!(diff.warnings.len(), 1, "{:?}", diff.warnings);
        }

        /// A nullability or default change on an unsupported column is not
        /// applied, and says so.
        #[test]
        fn a_nullability_or_default_change_on_an_unsupported_column_warns_without_ddl() {
            let source = with_unsupported(BASE, "Doc", "span", "interval");
            for (target, what) in [
                (
                    "model Doc {\n id Int @id\n span String? @db.Interval\n}\n",
                    "nullability",
                ),
                (
                    "model Doc {\n id Int @id\n span String @db.Interval \
                     @default(dbgenerated(\"'1 day'::interval\"))\n}\n",
                    "default",
                ),
            ] {
                let diff = SchemaDiffer::new(schema(target))
                    .with_source(source.clone())
                    .diff()
                    .unwrap();
                assert!(diff.alter_models.is_empty(), "{:?}", diff.alter_models);
                assert_eq!(diff.warnings.len(), 1, "{target}: {:?}", diff.warnings);
                let w = &diff.warnings[0];
                assert!(
                    w.contains("\"Doc\".\"span\"") && w.contains("interval") && w.contains(what),
                    "{w}"
                );
            }
        }

        /// An index covering an unsupported column is managed on neither
        /// side: the schema's is not created (a warning says so), the
        /// database's is not dropped.
        #[test]
        fn an_index_on_an_unsupported_column_is_left_alone_with_a_warning() {
            let mut source = schema(
                "model Doc {\n id Int @id\n span String\n n Int\n \
                 @@index([span, n], map: \"doc_span_idx\")\n}\n",
            );
            source
                .models
                .get_mut("Doc")
                .unwrap()
                .fields
                .get_mut("span")
                .unwrap()
                .field_type = FieldType::Unsupported("interval".into());
            // The database's index is not dropped.
            let diff = SchemaDiffer::new(schema(
                "model Doc {\n id Int @id\n span String @db.Interval\n n Int\n}\n",
            ))
            .with_source(source.clone())
            .diff()
            .unwrap();
            assert!(diff.alter_models.is_empty(), "{:?}", diff.alter_models);
            assert!(diff.warnings.is_empty(), "{:?}", diff.warnings);
            // The schema's is not created, and the warning names it.
            let diff = SchemaDiffer::new(schema(
                "model Doc {\n id Int @id\n span String @db.Interval\n n Int\n \
                 @@index([n, span], map: \"doc_n_span_idx\")\n}\n",
            ))
            .with_source(source)
            .diff()
            .unwrap();
            assert!(diff.alter_models.is_empty(), "{:?}", diff.alter_models);
            assert_eq!(diff.warnings.len(), 1, "{:?}", diff.warnings);
            let w = &diff.warnings[0];
            assert!(
                w.contains("doc_n_span_idx") && w.contains("\"Doc\"") && w.contains("span"),
                "{w}"
            );
        }

        #[test]
        fn creating_a_column_of_an_unknown_native_type_is_an_error() {
            let target = schema("model Doc {\n id Int @id\n span String @db.Interval\n}\n");
            let err = SchemaDiffer::new(target).diff().unwrap_err().to_string();
            assert!(
                err.contains("Doc.span") && err.contains("Interval"),
                "{err}"
            );

            let source = schema(BASE);
            let target = schema("model Doc {\n id Int @id\n span String @db.Interval\n}\n");
            let err = SchemaDiffer::new(target)
                .with_source(source)
                .diff()
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("Doc.span") && err.contains("Interval"),
                "{err}"
            );
        }

        fn created_type(src: &str, field: &str) -> String {
            let diff = SchemaDiffer::new(schema(src)).diff().unwrap();
            diff.create_models[0]
                .fields
                .iter()
                .find(|f| f.name == field)
                .unwrap()
                .sql_type
                .clone()
        }

        #[test]
        fn postgres_native_types_render_natively() {
            let src = "model T {
 id  Int @id
 a   String  @db.Inet
 b   String  @db.Cidr
 c   String  @db.MacAddr
 d   String  @db.MacAddr8
 e   String  @db.Xml
 f   Decimal @db.Money
 g   String  @db.TsVector
 h   Json    @db.Json
 i   Json    @db.JsonB
 j   Json
 k   DateTime @db.Timetz
 l   DateTime @db.Timetz(3)
 m   String  @db.Citext
}
datasource db {
 provider = \"postgresql\"
 extensions = [citext]
}
";
            for (field, sql) in [
                ("a", "INET"),
                ("b", "CIDR"),
                ("c", "MACADDR"),
                ("d", "MACADDR8"),
                ("e", "XML"),
                ("f", "MONEY"),
                ("g", "TSVECTOR"),
                ("h", "JSON"),
                ("i", "JSONB"),
                ("j", "JSONB"),
                ("k", "TIME WITH TIME ZONE"),
                ("l", "TIME(3) WITH TIME ZONE"),
                ("m", "CITEXT"),
            ] {
                assert_eq!(created_type(src, field), sql, "{field}");
            }
        }

        #[test]
        fn scalar_lists_render_as_arrays() {
            let src = "enum Flag {\n A\n B\n}\nmodel T {
 id Int @id
 a  String[]
 b  Int[]
 c  BigInt[]
 d  Boolean[]
 e  String[] @db.VarChar(10)
 f  Flag[]
 g  DateTime[]
}
";
            for (field, sql) in [
                ("a", "TEXT[]"),
                ("b", "INTEGER[]"),
                ("c", "BIGINT[]"),
                ("d", "BOOLEAN[]"),
                ("e", "VARCHAR(10)[]"),
                ("f", "TEXT[]"),
                ("g", "TIMESTAMP WITH TIME ZONE[]"),
            ] {
                assert_eq!(created_type(src, field), sql, "{field}");
            }
        }

        #[test]
        fn json_and_jsonb_and_time_and_timetz_differ() {
            for (a, b) in [
                ("Json @db.Json", "Json"),
                ("DateTime @db.Time", "DateTime @db.Timetz"),
                ("String[]", "String"),
            ] {
                let source = schema(&format!("model T {{\n id Int @id\n x {a}\n}}\n"));
                let target = schema(&format!("model T {{\n id Int @id\n x {b}\n}}\n"));
                let diff = SchemaDiffer::new(target)
                    .with_source(source)
                    .diff()
                    .unwrap();
                assert_eq!(diff.alter_models.len(), 1, "{a} vs {b}");
                assert!(diff.alter_models[0].alter_fields[0].new_type.is_some());
            }
        }

        #[test]
        fn a_postgres_diff_refuses_types_postgres_lacks() {
            for ty in [
                "String @db.TinyText",
                "Int @db.MediumInt",
                "String @db.NVarChar(20)",
            ] {
                let target = schema(&format!("model T {{\n id Int @id\n x {ty}\n}}\n"));
                let err = SchemaDiffer::new(target)
                    .with_backend(crate::dialect::SqlBackend::Postgres)
                    .diff()
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("T.x"), "{ty}: {err}");
            }
            // Without a backend (or for MySQL) they are left to the generator.
            let target = schema("model T {\n id Int @id\n x String @db.TinyText\n}\n");
            let diff = SchemaDiffer::new(target)
                .with_backend(crate::dialect::SqlBackend::MySql)
                .diff()
                .unwrap();
            assert_eq!(diff.create_models[0].fields[1].sql_type, "TINYTEXT");
        }

        #[test]
        fn citext_needs_the_extension() {
            let target = schema("model T {\n id Int @id\n x String @db.Citext\n}\n");
            let err = SchemaDiffer::new(target)
                .with_backend(crate::dialect::SqlBackend::Postgres)
                .diff()
                .unwrap_err()
                .to_string();
            assert!(err.contains("T.x") && err.contains("citext"), "{err}");
        }

        #[test]
        fn array_types_canonicalize_their_element() {
            assert_eq!(
                canonical_sql_type("CHAR[]"),
                canonical_sql_type("character(1)[]")
            );
            assert_ne!(canonical_sql_type("TEXT[]"), canonical_sql_type("TEXT"));
        }
    }

    /// Defaults: removal, client-side generators, `dbgenerated`, serial
    /// sequences.
    mod defaults {
        use super::*;

        fn schema(src: &str) -> Schema {
            prax_schema::validate_schema(src).unwrap()
        }

        fn created_default(decl: &str) -> (Option<String>, bool) {
            let diff =
                SchemaDiffer::new(schema(&format!("model T {{\n id Int @id\n x {decl}\n}}\n")))
                    .diff()
                    .unwrap();
            let f = &diff.create_models[0].fields[1];
            (f.default.clone(), f.is_auto_increment)
        }

        #[test]
        fn client_side_generators_emit_no_sql_default() {
            for decl in [
                "String @default(cuid())",
                "String @default(cuid2())",
                "String @default(ulid())",
                "String @default(nanoid())",
            ] {
                assert_eq!(created_default(decl), (None, false), "{decl}");
            }
            assert_eq!(
                created_default("Int @default(autoincrement())"),
                (None, true)
            );
            assert_eq!(
                created_default("String @default(uuid())").0.as_deref(),
                Some("gen_random_uuid()")
            );
            assert_eq!(
                created_default("String @default(dbgenerated(\"lower('X')\"))")
                    .0
                    .as_deref(),
                Some("lower('X')")
            );
        }

        fn alter_of(source: &str, target: &str) -> Vec<FieldAlterDiff> {
            let diff = SchemaDiffer::new(schema(&format!(
                "model T {{\n id Int @id\n x {target}\n}}\n"
            )))
            .with_source(schema(&format!(
                "model T {{\n id Int @id\n x {source}\n}}\n"
            )))
            .diff()
            .unwrap();
            diff.alter_models
                .into_iter()
                .flat_map(|a| a.alter_fields)
                .collect()
        }

        /// `[true, false]` parses as bare words; it is a Boolean list,
        /// rendered as PostgreSQL prints it (`'{t,f}'`), so it matches the
        /// database's default.
        #[test]
        fn boolean_list_defaults_render_as_postgres_prints_them() {
            assert_eq!(
                created_default("Boolean[] @default([true, false])")
                    .0
                    .as_deref(),
                Some("'{t,f}'")
            );
            // Introspection reads `'{t,f}'::boolean[]` as the string `{t,f}`
            // (not a valid schema default, so the source is not validated).
            let source = prax_schema::parse_schema(
                "model T {\n id Int @id\n x Boolean[] @default(\"{t,f}\")\n}\n",
            )
            .unwrap();
            let diff = SchemaDiffer::new(schema(
                "model T {\n id Int @id\n x Boolean[] @default([true, false])\n}\n",
            ))
            .with_source(source)
            .diff()
            .unwrap();
            assert!(diff.alter_models.is_empty(), "{:?}", diff.alter_models);
        }

        /// A type change carries the column's default, changed or not:
        /// PostgreSQL drops it before the type change and sets it after.
        #[test]
        fn a_type_change_carries_an_unchanged_default() {
            let alters = alter_of("Int @default(1)", "BigInt @default(1)");
            assert_eq!(alters.len(), 1);
            assert_eq!(alters[0].old_default.as_deref(), Some("1"));
            assert_eq!(alters[0].new_default.as_deref(), Some("1"));
            let alters = alter_of("Int", "BigInt");
            assert_eq!(
                (
                    alters[0].old_default.as_deref(),
                    alters[0].new_default.as_deref()
                ),
                (None, None)
            );
        }

        /// Expression defaults compare in PostgreSQL's form when it was
        /// read: the request lists the expression with the column's type,
        /// the answer makes it equal, and a real change is still one.
        #[test]
        fn expression_defaults_compare_in_postgres_form() {
            let source = schema(
                "model T {\n id Int @id\n x DateTime \
                 @default(dbgenerated(\"(now() + '1 day'::interval)\"))\n}\n",
            );
            let written = "now() + interval '1 day'";
            let target = schema(&format!(
                "model T {{\n id Int @id\n x DateTime @default(dbgenerated(\"{written}\"))\n}}\n"
            ));
            let requests = canonical_requests(&source, &target);
            assert_eq!(
                requests,
                vec![CanonicalRequest {
                    kind: CanonicalKind::Default {
                        table: "T".into(),
                        column: "x".into(),
                        sql_type: "TIMESTAMP WITH TIME ZONE".into(),
                    },
                    expression: written.into(),
                }]
            );
            // As written, it differs.
            let diff = SchemaDiffer::new(target.clone())
                .with_source(source.clone())
                .diff()
                .unwrap();
            assert_eq!(diff.alter_models.len(), 1);
            // In PostgreSQL's form, it does not.
            let forms =
                CanonicalForms::from_rows(&requests, [(0, "(now() + '1 day'::interval)".into())]);
            let diff = SchemaDiffer::new(target)
                .with_source(source.clone())
                .with_canonical_forms(forms)
                .diff()
                .unwrap();
            assert!(diff.alter_models.is_empty(), "{:?}", diff.alter_models);

            // A real change is still a change, and keeps the schema's text.
            let changed = "now() + interval '2 days'";
            let target = schema(&format!(
                "model T {{\n id Int @id\n x DateTime @default(dbgenerated(\"{changed}\"))\n}}\n"
            ));
            let requests = canonical_requests(&source, &target);
            let forms =
                CanonicalForms::from_rows(&requests, [(0, "(now() + '2 days'::interval)".into())]);
            let diff = SchemaDiffer::new(target)
                .with_source(source)
                .with_canonical_forms(forms)
                .diff()
                .unwrap();
            let alters: Vec<_> = diff
                .alter_models
                .into_iter()
                .flat_map(|a| a.alter_fields)
                .collect();
            assert_eq!(alters.len(), 1);
            assert_eq!(alters[0].new_default.as_deref(), Some(changed));
        }

        /// Equal defaults, and columns or tables the database lacks, need no
        /// rendering; an enum column's type is its enum's.
        #[test]
        fn only_differing_defaults_of_existing_columns_are_requested() {
            let source = schema(
                "enum Role {\n a\n b\n}\nmodel T {\n id Int @id\n same Int @default(1)\n \
                 role Role @default(a)\n}\n",
            );
            let target = schema(
                "enum Role {\n a\n b\n}\nmodel T {\n id Int @id\n same Int @default(1)\n \
                 role Role @default(b)\n fresh Int @default(2)\n}\n\
                 model U {\n id Int @id\n y Int @default(3)\n}\n",
            );
            let requests = canonical_requests(&source, &target);
            assert_eq!(requests.len(), 1, "{requests:?}");
            assert_eq!(
                requests[0].kind,
                CanonicalKind::Default {
                    table: "T".into(),
                    column: "role".into(),
                    sql_type: "\"Role\"".into(),
                }
            );
        }

        #[test]
        fn a_removed_default_is_a_change() {
            let alters = alter_of("Float @default(1.5)", "Float");
            assert_eq!(alters.len(), 1);
            assert_eq!(alters[0].old_default.as_deref(), Some("1.5"));
            assert_eq!(alters[0].new_default, None);
        }

        #[test]
        fn equivalent_defaults_do_not_churn() {
            // PostgreSQL reports `nextval('s')` as `nextval('s'::regclass)`.
            assert!(
                alter_of(
                    "Int @default(dbgenerated(\"nextval('s'::regclass)\"))",
                    "Int @default(dbgenerated(\"nextval('s')\"))",
                )
                .is_empty()
            );
            // A serial column's sequence default is its auto-increment.
            assert!(
                alter_of(
                    "Int @default(dbgenerated(\"nextval('t_x_seq'::regclass)\"))",
                    "Int @default(autoincrement())",
                )
                .is_empty()
            );
            assert!(alter_of("String", "String @default(cuid())").is_empty());
            assert!(
                alter_of(
                    "String @default(dbgenerated(\"lower('X'::text)\"))",
                    "String @default(dbgenerated(\"lower('X')\"))",
                )
                .is_empty()
            );
            // A literal's text is never rewritten.
            assert!(
                !alter_of("String @default(\"a::text\")", "String @default(\"a\")",).is_empty()
            );
        }
    }
}

#[cfg(test)]
mod index_expression_tests {
    use super::*;

    fn schema(fields: &str, indexes: &str) -> Schema {
        prax_schema::validate_schema(&format!(
            "enum Mood {{\n  Good\n  Bad\n}}\n\nmodel T {{\n  id Int @id\n  email String\n  \
             mood Mood?\n  {fields}\n  {indexes}\n}}\n"
        ))
        .unwrap()
    }

    fn changes(from: &Schema, to: &Schema) -> (Vec<String>, Vec<String>, Vec<String>) {
        let diff = SchemaDiffer::new(to.clone())
            .with_source(from.clone())
            .diff()
            .unwrap();
        let alters = diff.alter_models.iter();
        let mut names = (Vec::new(), Vec::new(), Vec::new());
        for alter in alters {
            names
                .0
                .extend(alter.add_indexes.iter().map(|i| i.name.clone()));
            names
                .1
                .extend(alter.drop_indexes.iter().map(|i| i.name.clone()));
            names
                .2
                .extend(alter.change_indexes.iter().map(|c| c.new.name.clone()));
        }
        names
    }

    #[test]
    fn index_expressions_are_compared() {
        let lower = schema("", "@@index([lower(email)], map: \"i\")");
        let none = (vec![], vec![], vec![]);
        assert_eq!(changes(&lower, &lower), none);
        let i = || vec!["i".to_string()];
        assert_eq!(changes(&schema("", ""), &lower), (i(), vec![], vec![]));
        assert_eq!(changes(&lower, &schema("", "")), (vec![], i(), vec![]));
        for other in ["[email]", "[lower(email), id]", "[coalesce(email, \"\")]"] {
            let other = schema("", &format!("@@index({other}, map: \"i\")"));
            assert_eq!(changes(&lower, &other), (vec![], vec![], i()));
        }
        // The type it was made for changes.
        let on_code = |kind: &str| {
            schema(
                &format!("code String {kind}"),
                "@@index([lower(code)], map: \"i\")",
            )
        };
        let other = on_code("@db.VarChar(9)");
        assert_eq!(changes(&on_code(""), &other), (vec![], vec![], i()));
    }

    /// A unique one is never a constraint, which has columns only.
    #[test]
    fn a_unique_expression_is_an_index_in_a_new_table() {
        let diff = SchemaDiffer::new(schema("", "@@unique([lower(email)])\n  @@unique([true])"))
            .diff()
            .unwrap();
        let sql =
            crate::dialect::SqlDialect::for_backend(SqlBackend::Postgres).generate_migration(&diff);
        for statement in [
            "CREATE UNIQUE INDEX \"uq_T_lower_email\" ON \"T\"((LOWER(\"email\")));",
            "CREATE UNIQUE INDEX \"uq_T_true\" ON \"T\"((TRUE));",
        ] {
            assert!(sql.up.contains(statement), "{statement}\n{}", sql.up);
        }
        assert!(!sql.up.contains("CONSTRAINT \"uq"), "{}", sql.up);
    }

    /// `coalesce(mood, Bad)` means the field where one is called `Bad`.
    #[test]
    fn an_index_the_schemas_names_cannot_say_is_left_alone() {
        let from = schema("", "@@index([coalesce(mood, Bad)], map: \"i\")");
        let to = schema("Bad Mood? @map(\"bad\")", "");
        assert_eq!(changes(&from, &to), (vec![], vec![], vec![]));
        assert_eq!(changes(&from, &schema("", "")).1, ["i"]);
    }

    #[test]
    fn a_dropped_expression_index_is_warned_about() {
        let from = schema("", "@@unique([id, lower(email)], map: \"i\")");
        let to = schema("", "");
        let diff = SchemaDiffer::new(to.clone())
            .with_source(from)
            .diff()
            .unwrap();
        let warnings = lost_index_order_warnings(&diff, &to);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("`@@unique([id, lower(email)], map: \"i\")`"),
            "{warnings:?}"
        );
    }

    #[test]
    fn drift_in_an_index_expression_is_reported() {
        let a = schema("", "@@index([lower(email)], map: \"i\")");
        let b = schema("", "@@index([coalesce(email, \"\")], map: \"i\")");
        let drift =
            |a: &Schema, b: &Schema| crate::shadow::detect_drift(a, b).index_differences.len();
        assert_eq!(drift(&a, &a), 0);
        assert_eq!(drift(&a, &b), 2);
        assert_eq!(drift(&a, &schema("", "")), 1);
    }
}
