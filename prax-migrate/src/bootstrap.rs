//! Bootstrap module for migrating from V1 to V2 migration table format.
//!
//! The V1 format used a single boolean `rolled_back` column to track state.
//! The V2 format uses an event sourcing approach with `event_type` and structured event data.
//!
//! Nothing upgrades a V1 table automatically: `PgMigrator` (deploy, dev,
//! status) refuses one, and adoption never takes it over. The upgrade is
//! the SQL [`Bootstrap::upgrade_sql`] returns, run once by hand.

use crate::history::POSTGRES_EVENT_LOG_INIT_SQL;

/// SQL to check if a V1 format migration table exists in schema `$1`.
/// V1 tables have a `rolled_back` boolean column. Reads `pg_catalog`, so the
/// answer does not depend on privileges on the table.
pub const CHECK_V1_FORMAT_SQL: &str = r#"
SELECT EXISTS (
    SELECT 1
    FROM pg_catalog.pg_attribute a
    JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname = $1
      AND c.relname = '_prax_migrations'
      AND c.relkind IN ('r', 'p')
      AND a.attname = 'rolled_back'
      AND a.atttypid = 'boolean'::regtype
      AND a.attnum > 0
      AND NOT a.attisdropped
) AS has_v1_format;
"#;

/// SQL to check if a V2 format migration table exists in schema `$1`.
/// V2 tables have an `event_type` column. Reads `pg_catalog`, so the answer
/// does not depend on privileges on the table.
pub const CHECK_V2_FORMAT_SQL: &str = r#"
SELECT EXISTS (
    SELECT 1
    FROM pg_catalog.pg_attribute a
    JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname = $1
      AND c.relname = '_prax_migrations'
      AND c.relkind IN ('r', 'p')
      AND a.attname = 'event_type'
      AND a.attnum > 0
      AND NOT a.attisdropped
) AS has_v2_format;
"#;

/// Generic shape probe: the columns of table `$2` in schema `$1`, with
/// their types (`format_type`, e.g. `boolean`, `text`,
/// `timestamp with time zone`). No rows means there is no such table.
///
/// Reads `pg_catalog` rather than `information_schema`, so the answer does
/// not depend on the current user's privileges on the table.
pub const TABLE_COLUMNS_SQL: &str = r#"
SELECT a.attname::text AS column_name,
       format_type(a.atttypid, NULL)::text AS data_type
FROM pg_catalog.pg_attribute a
JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname = $1
  AND c.relname = $2
  AND c.relkind IN ('r', 'p', 'v', 'm', 'f')
  AND a.attnum > 0
  AND NOT a.attisdropped
ORDER BY a.attnum;
"#;

/// What a migration tracking table is, judged by its columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrackingTableShape {
    /// No such table.
    Absent,
    /// The prax event log (has `event_type`).
    EventLog,
    /// The prax V1 table (`rolled_back` boolean); see [`Bootstrap`].
    V1,
    /// A foreign tracking table with the given key column.
    Keyed,
    /// A table that is none of the above.
    Unknown,
}

impl TrackingTableShape {
    /// Classify a table from its `(column_name, data_type)` pairs, as
    /// returned by [`TABLE_COLUMNS_SQL`]. `key_column` is the column a
    /// foreign (legacy) tracking table keys its entries on, if known.
    pub fn classify(columns: &[(String, String)], key_column: Option<&str>) -> Self {
        if columns.is_empty() {
            return Self::Absent;
        }
        let has = |name: &str| columns.iter().any(|(c, _)| c == name);
        if has("event_type") {
            return Self::EventLog;
        }
        if columns
            .iter()
            .any(|(c, t)| c == "rolled_back" && t == "boolean")
        {
            return Self::V1;
        }
        match key_column {
            Some(key) if has(key) => Self::Keyed,
            _ => Self::Unknown,
        }
    }
}

/// SQL to rename the V1 table to a backup name.
pub const RENAME_V1_TABLE_SQL: &str = r#"
ALTER TABLE _prax_migrations
RENAME TO _prax_migrations_v1_backup;
"#;

/// SQL to migrate V1 records to V2 event format.
/// Creates Applied events from all V1 records where rolled_back = false.
/// Unqualified (it uses the `search_path`); [`Bootstrap::upgrade_sql`] is
/// the complete, schema-qualified upgrade.
pub const MIGRATE_V1_TO_V2_SQL: &str = r#"
INSERT INTO _prax_migrations (
    migration_id,
    event_type,
    event_data,
    created_at
)
SELECT
    id AS migration_id,
    'applied' AS event_type,
    jsonb_build_object(
        'type', 'applied',
        'checksum', checksum,
        'duration_ms', duration_ms,
        'applied_by', NULL,
        'up_sql_preview', NULL,
        'auto_generated', false
    ) AS event_data,
    applied_at AS created_at
FROM _prax_migrations_v1_backup
WHERE rolled_back = false
ORDER BY applied_at ASC;
"#;

/// SQL to verify migration from V1 to V2.
/// Counts records in both tables to ensure data consistency.
pub const VERIFY_MIGRATION_SQL: &str = r#"
SELECT
    (SELECT COUNT(*) FROM _prax_migrations_v1_backup WHERE rolled_back = false) AS v1_applied_count,
    (SELECT COUNT(*) FROM _prax_migrations) AS v2_event_count;
"#;

/// The name a V1 table is renamed to by the upgrade
/// ([`Bootstrap::upgrade_sql`]): `<v1_table>_v1_backup`.
pub fn backup_table(v1_table: &str) -> String {
    format!("{v1_table}_v1_backup")
}

/// A quoted identifier.
fn quote(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// `schema.name`, both quoted.
fn qualify(schema: &str, name: &str) -> String {
    format!("{}.{}", quote(schema), quote(name))
}

/// Bootstrap helper for V1-to-V2 migration.
pub struct Bootstrap;

impl Bootstrap {
    /// Returns formatted instructions for the manual V1-to-V2 upgrade of
    /// `public._prax_migrations` (see [`upgrade_sql`](Self::upgrade_sql)
    /// for another schema or table).
    pub fn migration_instructions() -> String {
        Self::migration_instructions_for("public", "_prax_migrations", "_prax_migrations")
    }

    /// Instructions for upgrading V1 table `v1_table` in `schema` into
    /// event log `log_table`: what happens, and the SQL to run.
    pub fn migration_instructions_for(schema: &str, v1_table: &str, log_table: &str) -> String {
        format!(
            "prax does not upgrade a V1 migration table automatically: deploy, dev and \
             status refuse it, and adoption cannot take it over. Back up the database, then \
             run this SQL once (for example with psql). It renames the V1 table to {backup}, \
             creates the event log {log}, and records each migration the V1 table lists as \
             applied (rows with rolled_back = false) as an `applied` event, all in one \
             transaction:\n\n{sql}\n\nAfterwards `prax migrate status` lists those \
             migrations as applied, and `prax migrate deploy` applies only the newer ones. \
             Drop {backup} once you no longer need it.",
            backup = qualify(schema, &backup_table(v1_table)),
            log = qualify(schema, log_table),
            sql = Self::upgrade_sql(schema, v1_table, log_table).trim_end(),
        )
    }

    /// The complete V1-to-V2 upgrade, in one transaction: rename V1 table
    /// `v1_table` in `schema` to `<v1_table>_v1_backup` (its primary key
    /// too, so the event log can create its own), create event log
    /// `log_table` in `schema` if it does not exist, and append an
    /// `applied` event (with the recorded checksum, duration and time) for
    /// each V1 row with `rolled_back = false` that the log does not record
    /// yet.
    pub fn upgrade_sql(schema: &str, v1_table: &str, log_table: &str) -> String {
        let backup_name = backup_table(v1_table);
        let backup = qualify(schema, &backup_name);
        let log = qualify(schema, log_table);
        let create_log = POSTGRES_EVENT_LOG_INIT_SQL.replace("\"_prax_migrations\"", &log);
        let backup_literal = backup.replace('\'', "''");
        let pkey_literal = format!("{backup_name}_pkey").replace('\'', "''");
        format!(
            "BEGIN;\n\
             ALTER TABLE {v1} RENAME TO {backup_ident};\n\
             DO $prax$ DECLARE pk text; BEGIN\n\
             \x20   SELECT conname INTO pk FROM pg_constraint\n\
             \x20       WHERE conrelid = '{backup_literal}'::regclass AND contype = 'p';\n\
             \x20   IF pk IS NOT NULL THEN\n\
             \x20       EXECUTE format('ALTER TABLE %s RENAME CONSTRAINT %I TO %I',\n\
             \x20           '{backup_literal}'::regclass, pk, '{pkey_literal}');\n\
             \x20   END IF;\n\
             END $prax$;\n\
             {create_log}\n\
             INSERT INTO {log} (migration_id, event_type, event_data, created_at)\n\
             SELECT v1.id, 'applied',\n\
             \x20   jsonb_build_object('type', 'applied', 'checksum', v1.checksum,\n\
             \x20       'duration_ms', v1.duration_ms, 'applied_by', NULL,\n\
             \x20       'up_sql_preview', NULL, 'auto_generated', false),\n\
             \x20   v1.applied_at\n\
             FROM {backup} v1\n\
             WHERE v1.rolled_back = false\n\
             \x20 AND NOT EXISTS (SELECT 1 FROM {log} e WHERE e.migration_id = v1.id)\n\
             ORDER BY v1.applied_at, v1.id;\n\
             COMMIT;\n",
            v1 = qualify(schema, v1_table),
            backup_ident = quote(&backup_name),
            create_log = create_log.trim(),
        )
    }

    /// Determines if migration from V1 to V2 is needed.
    ///
    /// # Arguments
    /// * `has_v1` - Whether V1 format table exists (has `rolled_back` column)
    /// * `has_v2` - Whether V2 format table exists (has `event_type` column)
    ///
    /// # Returns
    /// `true` if V1 exists but V2 doesn't (migration needed)
    pub fn needs_migration(has_v1: bool, has_v2: bool) -> bool {
        has_v1 && !has_v2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_check_v1_format_sql_contains_rolled_back() {
        assert!(CHECK_V1_FORMAT_SQL.contains("rolled_back"));
        assert!(CHECK_V1_FORMAT_SQL.contains("boolean"));
    }

    #[test]
    fn test_check_v2_format_sql_contains_event_type() {
        assert!(CHECK_V2_FORMAT_SQL.contains("event_type"));
    }

    #[test]
    fn test_format_checks_are_schema_scoped() {
        for sql in [CHECK_V1_FORMAT_SQL, CHECK_V2_FORMAT_SQL, TABLE_COLUMNS_SQL] {
            assert!(sql.contains("n.nspname = $1"), "{sql}");
            assert!(sql.contains("pg_catalog"), "{sql}");
            assert!(!sql.contains("information_schema"), "{sql}");
        }
        assert!(TABLE_COLUMNS_SQL.contains("n.nspname = $1"));
        assert!(TABLE_COLUMNS_SQL.contains("c.relname = $2"));
        assert!(TABLE_COLUMNS_SQL.contains("pg_catalog"));
    }

    fn cols(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(c, t)| (c.to_string(), t.to_string()))
            .collect()
    }

    #[test]
    fn test_classify_tracking_table() {
        use TrackingTableShape as S;
        assert_eq!(S::classify(&[], Some("filename")), S::Absent);
        let event_log = cols(&[("event_id", "bigint"), ("event_type", "character varying")]);
        assert_eq!(S::classify(&event_log, Some("filename")), S::EventLog);
        let v1 = cols(&[("id", "character varying"), ("rolled_back", "boolean")]);
        // V1 wins even when its columns include the key column.
        assert_eq!(S::classify(&v1, Some("id")), S::V1);
        let legacy = cols(&[
            ("filename", "text"),
            ("applied_at", "timestamp with time zone"),
        ]);
        assert_eq!(S::classify(&legacy, Some("filename")), S::Keyed);
        assert_eq!(S::classify(&legacy, Some("name")), S::Unknown);
        assert_eq!(S::classify(&legacy, None), S::Unknown);
        // A text `rolled_back` is not the V1 shape.
        let odd = cols(&[("filename", "text"), ("rolled_back", "text")]);
        assert_eq!(S::classify(&odd, Some("filename")), S::Keyed);
    }

    #[test]
    fn test_rename_v1_table_sql() {
        assert!(RENAME_V1_TABLE_SQL.contains("_prax_migrations_v1_backup"));
        assert!(RENAME_V1_TABLE_SQL.contains("ALTER TABLE"));
    }

    #[test]
    fn test_migrate_v1_to_v2_sql_structure() {
        assert!(MIGRATE_V1_TO_V2_SQL.contains("INSERT INTO _prax_migrations"));
        assert!(MIGRATE_V1_TO_V2_SQL.contains("event_type"));
        assert!(MIGRATE_V1_TO_V2_SQL.contains("event_data"));
        assert!(MIGRATE_V1_TO_V2_SQL.contains("rolled_back = false"));

        // The event_type literal must match the V2 CHECK constraint and
        // `EventType::from_str` (both lowercase-only).
        let expected = format!("'{}'", crate::event::EventType::Applied.as_str());
        assert!(MIGRATE_V1_TO_V2_SQL.contains(&expected));
        assert!(!MIGRATE_V1_TO_V2_SQL.contains("'Applied'"));
    }

    #[test]
    fn test_verify_migration_sql() {
        assert!(VERIFY_MIGRATION_SQL.contains("v1_applied_count"));
        assert!(VERIFY_MIGRATION_SQL.contains("v2_event_count"));
    }

    /// Every `prax ...` command the V1 instructions name exists; they do
    /// not claim an automatic upgrade.
    #[test]
    fn test_migration_instructions_name_only_real_commands() {
        let instructions = Bootstrap::migration_instructions();
        assert!(
            instructions.contains("Back up the database"),
            "{instructions}"
        );
        assert!(instructions.contains("does not upgrade"), "{instructions}");
        let commands = prax_commands(&instructions);
        assert_eq!(commands.len(), 2, "{commands:?}");
        for command in commands {
            assert!(
                matches!(
                    command.as_str(),
                    "prax migrate status" | "prax migrate deploy"
                ),
                "{command} is not a prax command: {instructions}"
            );
        }
        assert!(!instructions.contains("migrate init"), "{instructions}");
        assert!(
            !instructions.contains("migrate bootstrap"),
            "{instructions}"
        );
    }

    /// The commands in `text`: each backticked span starting with `prax `.
    pub(crate) fn prax_commands(text: &str) -> Vec<String> {
        text.split('`')
            .skip(1)
            .step_by(2)
            .filter(|span| span.starts_with("prax "))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn test_upgrade_sql_is_qualified_and_transactional() {
        let sql = Bootstrap::upgrade_sql("app", "_prax_migrations", "_prax_migrations");
        assert!(sql.starts_with("BEGIN;"), "{sql}");
        assert!(sql.trim_end().ends_with("COMMIT;"), "{sql}");
        assert!(
            sql.contains(
                "ALTER TABLE \"app\".\"_prax_migrations\" RENAME TO \"_prax_migrations_v1_backup\""
            ),
            "{sql}"
        );
        assert!(
            sql.contains("CREATE TABLE IF NOT EXISTS \"app\".\"_prax_migrations\""),
            "{sql}"
        );
        assert!(sql.contains("'type', 'applied'"), "{sql}");
        assert!(
            sql.contains("FROM \"app\".\"_prax_migrations_v1_backup\" v1"),
            "{sql}"
        );
        assert!(!sql.contains(" _prax_migrations "), "{sql}");
    }

    #[test]
    fn test_needs_migration_v1_only() {
        assert!(Bootstrap::needs_migration(true, false));
    }

    #[test]
    fn test_needs_migration_v2_exists() {
        assert!(!Bootstrap::needs_migration(true, true));
    }

    #[test]
    fn test_needs_migration_no_v1() {
        assert!(!Bootstrap::needs_migration(false, false));
        assert!(!Bootstrap::needs_migration(false, true));
    }
}
