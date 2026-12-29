//! Adoption of a legacy migration tracking table.
//!
//! A database whose schema was built by an older, filename-keyed migration
//! runner has a tracking table (e.g. `_prax_migrations (filename, applied_at)`)
//! but no prax event log. Adoption takes such a database over without
//! re-running anything: after every verifier agrees that the database is
//! exactly what the baseline migration describes, the legacy table is renamed
//! out of the way, the event log is created, and the baseline migration is
//! recorded as `adopted` (applied without running), all in one transaction.
//!
//! This module holds the dialect-neutral configuration. The PostgreSQL
//! runtime, including the `AdoptionVerifier` trait, lives in
//! `crate::postgres` (feature `postgres`).

use std::collections::BTreeSet;
use std::path::Path;

use crate::error::{MigrateResult, MigrationError};
use crate::file::MigrationFile;
use crate::step::{LegacyObject, MigrationStep};

/// Default name the legacy table is renamed to.
pub const DEFAULT_RENAME_TO: &str = "_prax_migrations_legacy";

/// How to adopt a legacy tracking table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionConfig {
    /// Legacy tracking table, in the migrator's schema (e.g. `_prax_migrations`).
    pub legacy_table: String,
    /// Column holding one entry per applied legacy migration (e.g. `filename`).
    pub key_column: String,
    /// Name the legacy table is renamed to (default `_prax_migrations_legacy`).
    pub rename_to: String,
    /// Exactly the entries the legacy table must hold.
    pub expected_entries: BTreeSet<String>,
    /// Id of the migration recorded as adopted. It must be marked
    /// `baseline = true` and be the first migration.
    pub baseline_id: String,
    /// Legacy objects (triggers, functions) that verifiers tolerate: a later
    /// `drop_legacy` step removes them.
    pub legacy_objects: Vec<LegacyObject>,
    /// Whether the database must match the baseline's snapshot, the
    /// `catalog.txt` in its directory (default `true`).
    pub verify_catalog: bool,
}

impl AdoptionConfig {
    /// A config with the default `rename_to` and no legacy objects.
    pub fn new(
        legacy_table: impl Into<String>,
        key_column: impl Into<String>,
        expected_entries: BTreeSet<String>,
        baseline_id: impl Into<String>,
    ) -> Self {
        Self {
            legacy_table: legacy_table.into(),
            key_column: key_column.into(),
            rename_to: DEFAULT_RENAME_TO.to_string(),
            expected_entries,
            baseline_id: crate::file::normalize_migration_id(&baseline_id.into()),
            legacy_objects: Vec::new(),
            verify_catalog: true,
        }
    }

    /// Read expected entries from a file: one per line, surrounding
    /// whitespace trimmed, blank lines and lines starting with `#` ignored.
    /// A repeated entry is an error (it usually means a copy-paste mistake).
    pub fn expected_entries_from_file(path: &Path) -> MigrateResult<BTreeSet<String>> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            MigrationError::InvalidMigration(format!(
                "cannot read adoption entries file '{}': {e}",
                path.display()
            ))
        })?;
        parse_expected_entries(&text).map_err(|msg| {
            MigrationError::InvalidMigration(format!(
                "invalid adoption entries file '{}': {msg}",
                path.display()
            ))
        })
    }
}

fn parse_expected_entries(text: &str) -> Result<BTreeSet<String>, String> {
    let mut entries = BTreeSet::new();
    for (n, line) in text.lines().enumerate() {
        let entry = line.trim();
        if entry.is_empty() || entry.starts_with('#') {
            continue;
        }
        if !entries.insert(entry.to_string()) {
            return Err(format!("line {}: duplicate entry '{entry}'", n + 1));
        }
    }
    Ok(entries)
}

/// Problems with the legacy table's entries compared to the expected set:
/// expected entries that are missing, entries that are not expected, entries
/// that appear more than once, and `NULL` keys. Empty when they match exactly.
pub fn entry_set_problems(config: &AdoptionConfig, actual: &[Option<String>]) -> Vec<String> {
    let mut problems = Vec::new();
    if config.expected_entries.is_empty() {
        problems.push(
            "adoption expects no entries: configure the legacy table's expected entries"
                .to_string(),
        );
    }
    let mut seen = BTreeSet::new();
    let mut duplicates = BTreeSet::new();
    let mut nulls = 0usize;
    for value in actual {
        match value {
            Some(v) => {
                if !seen.insert(v.as_str()) {
                    duplicates.insert(v.as_str());
                }
            }
            None => {
                nulls += 1;
            }
        }
    }
    let table = &config.legacy_table;
    let column = &config.key_column;
    for missing in config
        .expected_entries
        .iter()
        .filter(|e| !seen.contains(e.as_str()))
    {
        problems.push(format!(
            "{table}.{column}: expected entry '{missing}' is missing"
        ));
    }
    for extra in seen
        .iter()
        .filter(|e| !config.expected_entries.contains(**e))
    {
        problems.push(format!("{table}.{column}: unexpected entry '{extra}'"));
    }
    for dup in duplicates {
        problems.push(format!(
            "{table}.{column}: entry '{dup}' appears more than once"
        ));
    }
    if nulls > 0 {
        let rows = if nulls == 1 { "row" } else { "rows" };
        problems.push(format!("{table}.{column}: {nulls} {rows} with a NULL key"));
    }
    problems
}

/// The problem for a baseline migration whose manifest does not say
/// `baseline = true`, with the exact `migration.toml` to write.
fn baseline_not_marked(baseline: &MigrationFile) -> String {
    let manifest_path = baseline.path.join("migration.toml");
    let manifest = indent(&baseline_manifest(baseline), "        ");
    if baseline.has_manifest {
        format!(
            "migration '{}' is the adoption baseline but is not marked as one: add \
             `baseline = true` as the first line of {}, so it reads:\n\n{manifest}",
            baseline.id,
            manifest_path.display()
        )
    } else {
        format!(
            "migration '{}' is the adoption baseline but is not marked as one: it has no \
             manifest, so create {} with:\n\n{manifest}",
            baseline.id,
            manifest_path.display()
        )
    }
}

/// `baseline = true` followed by one `[[steps]]` table per step of
/// `migration` (for a migration without a manifest, its `up.sql`).
fn baseline_manifest(migration: &MigrationFile) -> String {
    let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let mut out = String::from("baseline = true\n");
    for step in &migration.steps {
        out.push_str("\n[[steps]]\n");
        match step {
            MigrationStep::Sql { name, .. } => {
                out.push_str(&format!("sql = {}\n", quote(name)));
            }
            MigrationStep::Rust { name, .. } => {
                out.push_str(&format!("rust = {}\n", quote(name)));
            }
            MigrationStep::DropLegacy { objects, .. } => {
                let objects: Vec<String> = objects
                    .iter()
                    .map(|o| match o {
                        LegacyObject::Trigger {
                            name,
                            table,
                            schema,
                        } => {
                            let mut fields =
                                format!("trigger = {}, table = {}", quote(name), quote(table));
                            if let Some(schema) = schema {
                                fields.push_str(&format!(", schema = {}", quote(schema)));
                            }
                            format!("{{ {fields} }}")
                        }
                        LegacyObject::Function { name, args, schema } => {
                            let mut fields =
                                format!("function = {}, args = {}", quote(name), quote(args));
                            if let Some(schema) = schema {
                                fields.push_str(&format!(", schema = {}", quote(schema)));
                            }
                            format!("{{ {fields} }}")
                        }
                    })
                    .collect();
                out.push_str(&format!("drop_legacy = [{}]\n", objects.join(", ")));
            }
        }
        if !step.transactional() {
            out.push_str("transactional = false\n");
        }
    }
    out
}

/// Every line of `text` prefixed with `prefix` (blank lines stay blank).
fn indent(text: &str, prefix: &str) -> String {
    text.lines()
        .map(|l| {
            if l.is_empty() {
                String::new()
            } else {
                format!("{prefix}{l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

/// Problems with the adoption setup itself, independent of the database's
/// contents: the baseline must be marked `baseline = true` and be the first
/// of `files` (anything ordered before it could never be adopted), and
/// `rename_to` must be free and differ from the legacy table and the event
/// log (`event_log_table`). `rename_target_exists` says whether a relation
/// named `rename_to` already exists in the schema.
pub fn config_problems(
    config: &AdoptionConfig,
    files: &[MigrationFile],
    baseline: &MigrationFile,
    event_log_table: &str,
    rename_target_exists: bool,
) -> Vec<String> {
    let mut problems = Vec::new();
    if !baseline.baseline {
        problems.push(baseline_not_marked(baseline));
    }
    let earlier: Vec<&str> = files
        .iter()
        .take_while(|f| f.id != baseline.id)
        .map(|f| f.id.as_str())
        .collect();
    if !earlier.is_empty() {
        problems.push(format!(
            "migrations ordered before baseline '{}' would never be adopted: {}",
            baseline.id,
            earlier.join(", ")
        ));
    }
    if config.rename_to == event_log_table || config.rename_to == config.legacy_table {
        problems.push(format!(
            "rename target `{}` must differ from the legacy table and the event log",
            config.rename_to
        ));
    } else if rename_target_exists {
        problems.push(format!(
            "rename target `{}` already exists",
            config.rename_to
        ));
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(entries: &[&str]) -> AdoptionConfig {
        AdoptionConfig::new(
            "_prax_migrations",
            "filename",
            entries.iter().map(|s| s.to_string()).collect(),
            "20260101000000",
        )
    }

    fn some(values: &[&str]) -> Vec<Option<String>> {
        values.iter().map(|v| Some(v.to_string())).collect()
    }

    #[test]
    fn new_uses_default_rename_target() {
        let c = config(&["a"]);
        assert_eq!(c.rename_to, "_prax_migrations_legacy");
        assert!(c.legacy_objects.is_empty());
    }

    #[test]
    fn parses_entries_skipping_comments_and_blanks() {
        let entries =
            parse_expected_entries("# legacy files\n001_init.sql\n\n  002_users.sql  \n  # x\n")
                .unwrap();
        let expected: BTreeSet<String> = ["001_init.sql", "002_users.sql"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(entries, expected);
    }

    #[test]
    fn duplicate_entry_in_file_is_an_error() {
        let err = parse_expected_entries("a.sql\nb.sql\na.sql\n").unwrap_err();
        assert!(err.contains("line 3"), "{err}");
        assert!(err.contains("a.sql"), "{err}");
    }

    #[test]
    fn entries_from_file_reads_and_reports_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("entries.txt");
        std::fs::write(&path, "a.sql\n# c\nb.sql\n").unwrap();
        let entries = AdoptionConfig::expected_entries_from_file(&path).unwrap();
        assert_eq!(entries.len(), 2);

        let missing = dir.path().join("missing.txt");
        let err = AdoptionConfig::expected_entries_from_file(&missing).unwrap_err();
        assert!(err.to_string().contains("missing.txt"), "{err}");
    }

    #[test]
    fn exact_match_has_no_problems() {
        assert!(entry_set_problems(&config(&["a", "b"]), &some(&["b", "a"])).is_empty());
    }

    #[test]
    fn missing_and_unexpected_entries_are_each_reported() {
        let problems = entry_set_problems(&config(&["a", "b"]), &some(&["a", "c"]));
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("'b' is missing")));
        assert!(problems.iter().any(|p| p.contains("unexpected entry 'c'")));
    }

    #[test]
    fn duplicates_and_nulls_are_reported() {
        let mut actual = some(&["a", "a"]);
        actual.push(None);
        let problems = entry_set_problems(&config(&["a"]), &actual);
        assert!(
            problems.iter().any(|p| p.contains("more than once")),
            "{problems:?}"
        );
        assert!(problems.iter().any(|p| p.contains("NULL")), "{problems:?}");
    }

    #[test]
    fn empty_expected_set_is_a_problem() {
        let problems = entry_set_problems(&config(&[]), &[]);
        assert_eq!(problems.len(), 1, "{problems:?}");
    }

    fn file(id: &str, baseline: bool) -> MigrationFile {
        let mut f = MigrationFile::new(
            id,
            "m",
            crate::sql::MigrationSql {
                up: "SELECT 1;".to_string(),
                down: String::new(),
                warnings: Vec::new(),
                irreversible: Vec::new(),
            },
        );
        f.baseline = baseline;
        f
    }

    #[test]
    fn valid_setup_has_no_config_problems() {
        let files = vec![file("1", true), file("2", false)];
        let problems = config_problems(
            &config(&["a"]),
            &files,
            &files[0],
            "_prax_migrations",
            false,
        );
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn baseline_not_marked_is_a_config_problem() {
        let files = vec![file("1", false)];
        let problems = config_problems(
            &config(&["a"]),
            &files,
            &files[0],
            "_prax_migrations",
            false,
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
        // No manifest yet: the exact migration.toml to write.
        let problem = &problems[0];
        assert!(problem.contains("migration.toml"), "{problem}");
        assert!(
            problem.contains(
                "\n        baseline = true\n\n        [[steps]]\n        sql = \"up.sql\"\n"
            ),
            "{problem}"
        );
    }

    #[test]
    fn baseline_with_a_manifest_but_not_marked_says_what_to_add() {
        let mut baseline = file("1", false);
        baseline.has_manifest = true;
        baseline.steps = vec![
            crate::step::MigrationStep::Sql {
                name: "schema.sql".to_string(),
                sql: "SELECT 1;".to_string(),
                transactional: true,
            },
            crate::step::MigrationStep::Sql {
                name: "index.sql".to_string(),
                sql: "SELECT 2;".to_string(),
                transactional: false,
            },
        ];
        let files = vec![baseline];
        let problems = config_problems(
            &config(&["a"]),
            &files,
            &files[0],
            "_prax_migrations",
            false,
        );
        let problem = &problems[0];
        assert!(
            problem.contains("add `baseline = true` as the first line"),
            "{problem}"
        );
        assert!(
            problem.contains(
                "        baseline = true\n\n        [[steps]]\n        sql = \"schema.sql\"\n\n        \
                 [[steps]]\n        sql = \"index.sql\"\n        transactional = false\n"
            ),
            "{problem}"
        );
    }

    #[test]
    fn migrations_before_baseline_are_a_config_problem() {
        let files = vec![file("0a", false), file("0b", false), file("1", true)];
        let problems = config_problems(
            &config(&["a"]),
            &files,
            &files[2],
            "_prax_migrations",
            false,
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("0a, 0b"), "{problems:?}");
    }

    #[test]
    fn existing_or_clashing_rename_target_is_a_config_problem() {
        let files = vec![file("1", true)];
        let problems =
            config_problems(&config(&["a"]), &files, &files[0], "_prax_migrations", true);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("already exists"), "{problems:?}");

        let mut clash = config(&["a"]);
        clash.rename_to = "_prax_migrations".to_string();
        let problems = config_problems(&clash, &files, &files[0], "_prax_migrations", true);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("must differ"), "{problems:?}");
    }
}
