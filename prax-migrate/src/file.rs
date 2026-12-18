//! Migration file management.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::macros::format_description;

use crate::error::{MigrateResult, MigrationError};
use crate::sql::MigrationSql;
use crate::step::{LegacyObject, MigrationStep};

/// Timestamp format for migration IDs: `YYYYMMDDHHMMSS` (14 digits).
const MIGRATION_ID_FORMAT: &[time::format_description::FormatItem<'_>] =
    format_description!("[year][month][day][hour][minute][second]");

/// Name of the optional manifest inside a migration directory.
const MANIFEST_FILE: &str = "migration.toml";

/// Read-time alias for `up.sql`, written by older versions of the CLI. Only
/// used when a directory has neither `up.sql` nor a manifest; its content
/// checksums exactly as the same content in `up.sql` would.
const LEGACY_UP_FILE: &str = "migration.sql";

/// Separator between the manifest and SQL steps in the checksummed content.
const STEP_SEPARATOR: &str = "\n--prax-step--\n";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    #[serde(default)]
    baseline: bool,
    snapshot: Option<String>,
    #[serde(default)]
    steps: Vec<RawStep>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    sql: Option<String>,
    rust: Option<String>,
    drop_legacy: Option<Vec<RawLegacyObject>>,
    transactional: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLegacyObject {
    trigger: Option<String>,
    table: Option<String>,
    function: Option<String>,
    args: Option<String>,
    schema: Option<String>,
}

impl RawLegacyObject {
    fn into_object(self, manifest_path: &Path) -> MigrateResult<LegacyObject> {
        let invalid = |msg: &str| {
            MigrationError::InvalidMigration(format!(
                "invalid manifest '{}': {}",
                manifest_path.display(),
                msg
            ))
        };

        match (self.trigger, self.function) {
            (Some(name), None) => {
                let table = self
                    .table
                    .ok_or_else(|| invalid("`drop_legacy` trigger requires `table`"))?;
                Ok(LegacyObject::Trigger {
                    name,
                    table,
                    schema: self.schema,
                })
            }
            (None, Some(name)) => {
                let args = self.args.unwrap_or_default();
                if !is_valid_function_args(&args) {
                    return Err(invalid(&format!(
                        "invalid `args` for function '{name}': {args:?} is not a comma-separated list of type names"
                    )));
                }
                Ok(LegacyObject::Function {
                    name,
                    args,
                    schema: self.schema,
                })
            }
            _ => Err(invalid(
                "each `drop_legacy` object needs exactly one of `trigger` or `function`",
            )),
        }
    }
}

/// Resolve `rel` inside `dir`, rejecting absolute paths, `..` components and
/// anything (e.g. a symlink) that canonicalizes to a location outside `dir`.
fn resolve_in_dir(dir: &Path, rel: &str, what: &str) -> MigrateResult<PathBuf> {
    use std::path::Component;

    let rel_path = Path::new(rel);
    let escapes = rel_path.is_absolute()
        || rel_path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        });
    if escapes {
        return Err(MigrationError::InvalidMigration(format!(
            "{what} '{rel}' must be a relative path inside the migration directory"
        )));
    }

    let joined = dir.join(rel_path);
    let unreadable = |e: std::io::Error| {
        MigrationError::InvalidMigration(format!(
            "cannot read {what} '{}': {}",
            joined.display(),
            e
        ))
    };
    let canonical_dir = dir.canonicalize().map_err(unreadable)?;
    let canonical = joined.canonicalize().map_err(unreadable)?;
    if !canonical.starts_with(&canonical_dir) {
        return Err(MigrationError::InvalidMigration(format!(
            "{what} '{rel}' resolves outside the migration directory"
        )));
    }
    Ok(canonical)
}

/// Whether `args` is a comma-separated list of type names, e.g.
/// `integer, text`, `numeric(10,2)`, `int[]` or `"My Type"`. Empty is valid.
fn is_valid_function_args(args: &str) -> bool {
    if args.contains("--") || args.contains("/*") || args.contains(';') {
        return false;
    }
    let mut in_quotes = false;
    let mut depth = 0usize;
    let mut chars = args.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                } else {
                    in_quotes = false;
                }
            }
            continue;
        }
        match c {
            '"' => in_quotes = true,
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            c if c.is_ascii_alphanumeric() => {}
            '_' | ' ' | '.' | '[' | ']' | ',' => {}
            _ => return false,
        }
    }
    !in_quotes && depth == 0
}

/// A migration file on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "MigrationFileRepr")]
pub struct MigrationFile {
    /// Path to the migration file.
    pub path: PathBuf,
    /// Migration ID (extracted from filename).
    pub id: String,
    /// Migration name (human readable).
    pub name: String,
    /// SQL of the migration's first SQL step: `up.sql`, or with a
    /// `migration.toml`, the first `sql` step (empty when there is none).
    /// Kept for display and the legacy checksum; execution runs [`steps`](Self::steps).
    pub up_sql: String,
    /// Down SQL content.
    pub down_sql: String,
    /// Checksum of the migration content (manifest and all SQL steps).
    pub checksum: String,
    /// Steps in execution order. Without a `migration.toml` manifest this is
    /// exactly one SQL step for `up.sql`.
    ///
    /// A value serialized before 0.16 has no `steps`; deserializing it
    /// rebuilds the single `up.sql` step from `up_sql`.
    pub steps: Vec<MigrationStep>,
    /// Whether this migration is a baseline (`baseline = true` in the manifest).
    pub baseline: bool,
    /// Schema snapshot referenced by the manifest, if any.
    pub snapshot: Option<serde_json::Value>,
    /// Whether the migration directory has a `migration.toml` manifest.
    /// Only migrations without one accept the legacy checksum form.
    pub has_manifest: bool,
}

/// Deserialized form of [`MigrationFile`]: the fields added in 0.16 default,
/// so values serialized by earlier versions still load.
#[derive(Deserialize)]
struct MigrationFileRepr {
    path: PathBuf,
    id: String,
    name: String,
    up_sql: String,
    down_sql: String,
    checksum: String,
    #[serde(default)]
    steps: Vec<MigrationStep>,
    #[serde(default)]
    baseline: bool,
    #[serde(default)]
    snapshot: Option<serde_json::Value>,
    #[serde(default)]
    has_manifest: bool,
}

impl From<MigrationFileRepr> for MigrationFile {
    fn from(r: MigrationFileRepr) -> Self {
        // Before 0.16 a migration was exactly its `up.sql`.
        let steps = if r.steps.is_empty() && !r.has_manifest {
            vec![up_sql_step(&r.up_sql)]
        } else {
            r.steps
        };
        Self {
            path: r.path,
            id: r.id,
            name: r.name,
            up_sql: r.up_sql,
            down_sql: r.down_sql,
            checksum: r.checksum,
            steps,
            baseline: r.baseline,
            snapshot: r.snapshot,
            has_manifest: r.has_manifest,
        }
    }
}

/// The single step of a migration without a manifest: `up.sql`, in a
/// transaction.
fn up_sql_step(up_sql: &str) -> MigrationStep {
    MigrationStep::Sql {
        name: "up.sql".to_string(),
        sql: up_sql.to_string(),
        transactional: true,
    }
}

impl MigrationFile {
    /// Create a new migration file.
    pub fn new(id: impl Into<String>, name: impl Into<String>, sql: MigrationSql) -> Self {
        let id = id.into();
        let name = name.into();
        let checksum = compute_checksum(&sql.up);
        let steps = vec![up_sql_step(&sql.up)];

        Self {
            path: PathBuf::new(),
            id,
            name,
            up_sql: sql.up,
            down_sql: sql.down,
            checksum,
            steps,
            baseline: false,
            snapshot: None,
            has_manifest: false,
        }
    }

    /// Checksum forms under which a stored checksum still counts as current.
    ///
    /// Always the current checksum. A migration without a manifest
    /// additionally accepts the legacy `DefaultHasher` form of `up.sql`.
    pub fn current_checksums(&self) -> Vec<String> {
        let mut forms = vec![self.checksum.clone()];
        if !self.has_manifest {
            forms.push(legacy_checksum(&self.up_sql));
        }
        forms
    }

    /// Whether `stored` (a checksum recorded in history) matches this migration.
    pub fn checksum_matches(&self, stored: &str) -> bool {
        self.current_checksums().iter().any(|c| c == stored)
    }

    /// Set the path for this migration file.
    pub fn with_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.path = path.into();
        self
    }
}

/// Compute a stable checksum for migration content: lowercase hex SHA-256.
pub fn compute_checksum(content: &str) -> String {
    use sha2::{Digest, Sha256};

    hex::encode(Sha256::digest(content.as_bytes()))
}

/// The legacy `DefaultHasher` checksum (16 hex characters).
///
/// Its output is not stable across Rust releases; it is kept only so
/// migrations recorded before SHA-256 checksums still compare equal.
pub fn legacy_checksum(content: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Migration file reader/writer.
pub struct MigrationFileManager {
    /// Directory where migrations are stored.
    migrations_dir: PathBuf,
}

impl MigrationFileManager {
    /// Create a new file manager.
    pub fn new(migrations_dir: impl Into<PathBuf>) -> Self {
        Self {
            migrations_dir: migrations_dir.into(),
        }
    }

    /// Get the migrations directory.
    pub fn migrations_dir(&self) -> &Path {
        &self.migrations_dir
    }

    /// Ensure the migrations directory exists.
    pub async fn ensure_dir(&self) -> MigrateResult<()> {
        tokio::fs::create_dir_all(&self.migrations_dir)
            .await
            .map_err(MigrationError::Io)?;
        Ok(())
    }

    /// List all migration files in order.
    ///
    /// Fails loudly: if any migration directory cannot be read (corrupt name,
    /// unreadable `up.sql`, etc.), the first error is returned with path
    /// context rather than silently skipping the migration.
    pub async fn list_migrations(&self) -> MigrateResult<Vec<MigrationFile>> {
        let mut migrations = Vec::new();

        if !self.migrations_dir.exists() {
            return Ok(migrations);
        }

        let mut entries = tokio::fs::read_dir(&self.migrations_dir)
            .await
            .map_err(MigrationError::Io)?;

        let mut paths = Vec::new();
        while let Some(entry) = entries.next_entry().await.map_err(MigrationError::Io)? {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if is_migration_dir(&path) {
                paths.push(path);
            } else if has_migration_name(&path) {
                // A migration directory whose files are missing (a partial
                // checkout, a typo in a file name): refuse rather than skip
                // it, which would leave a hole in the history.
                return Err(MigrationError::InvalidMigration(format!(
                    "migration directory '{}' has none of up.sql, {LEGACY_UP_FILE} or \
                     {MANIFEST_FILE}; add its migration file or remove the directory",
                    path.display()
                )));
            }
        }

        // Sort by name (which should be timestamp-prefixed)
        paths.sort();

        let mut seen: std::collections::HashMap<String, PathBuf> = std::collections::HashMap::new();
        for path in paths {
            let migration = self.read_migration(&path).await.map_err(|e| {
                // An invalid migration's own message, without its
                // "Invalid migration:" prefix: the wrapper states it.
                let detail = match e {
                    MigrationError::InvalidMigration(msg) => msg,
                    other => other.to_string(),
                };
                MigrationError::InvalidMigration(format!(
                    "Failed to read migration at '{}': {detail}",
                    path.display(),
                ))
            })?;
            if let Some(first) = seen.insert(migration.id.clone(), path.clone()) {
                return Err(MigrationError::InvalidMigration(format!(
                    "two migration directories share the id '{}': '{}' and '{}'; \
                     give one of them a different timestamp",
                    migration.id,
                    first.display(),
                    path.display()
                )));
            }
            migrations.push(migration);
        }

        Ok(migrations)
    }

    /// Read a migration from a directory.
    async fn read_migration(&self, path: &Path) -> MigrateResult<MigrationFile> {
        let dir_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| MigrationError::InvalidMigration("Invalid path".to_string()))?;

        let (id, name) = parse_migration_name(dir_name)?;

        let mut up_path = path.join("up.sql");
        if !up_path.exists() && !path.join(MANIFEST_FILE).exists() {
            let legacy = path.join(LEGACY_UP_FILE);
            if legacy.exists() {
                up_path = legacy;
            }
        }
        let down_path = path.join("down.sql");
        let manifest_path = path.join(MANIFEST_FILE);

        let down_sql = if down_path.exists() {
            tokio::fs::read_to_string(&down_path)
                .await
                .map_err(MigrationError::Io)?
        } else {
            String::new()
        };
        check_down_sql(&down_sql)?;

        if !manifest_path.exists() {
            let up_sql = tokio::fs::read_to_string(&up_path)
                .await
                .map_err(MigrationError::Io)?;
            let step_name = up_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("up.sql");
            check_has_statement(path, step_name, &up_sql)?;
            check_transactional_sql(step_name, &up_sql)?;
            let checksum = compute_checksum(&up_sql);
            let steps = vec![up_sql_step(&up_sql)];

            return Ok(MigrationFile {
                path: path.to_path_buf(),
                id,
                name,
                up_sql,
                down_sql,
                checksum,
                steps,
                baseline: false,
                snapshot: None,
                has_manifest: false,
            });
        }

        let manifest_text = tokio::fs::read_to_string(&manifest_path)
            .await
            .map_err(MigrationError::Io)?;
        let manifest: Manifest = toml::from_str(&manifest_text).map_err(|e| {
            MigrationError::InvalidMigration(format!(
                "invalid manifest '{}': {}",
                manifest_path.display(),
                e
            ))
        })?;

        if manifest.steps.is_empty() {
            return Err(MigrationError::InvalidMigration(format!(
                "invalid manifest '{}': `steps` must contain at least one step",
                manifest_path.display()
            )));
        }

        let mut steps = Vec::with_capacity(manifest.steps.len());
        let mut checksum_parts = vec![manifest_text];
        for raw in manifest.steps {
            let transactional = raw.transactional.unwrap_or(true);
            let kinds = usize::from(raw.sql.is_some())
                + usize::from(raw.rust.is_some())
                + usize::from(raw.drop_legacy.is_some());
            if kinds != 1 {
                return Err(MigrationError::InvalidMigration(format!(
                    "invalid manifest '{}': each step needs exactly one of `sql`, `rust` or `drop_legacy`",
                    manifest_path.display()
                )));
            }

            if let Some(file) = raw.sql {
                let sql_path = resolve_in_dir(path, &file, "SQL step file")?;
                let sql = tokio::fs::read_to_string(&sql_path).await.map_err(|e| {
                    MigrationError::InvalidMigration(format!(
                        "cannot read SQL step file '{}': {}",
                        sql_path.display(),
                        e
                    ))
                })?;
                check_has_statement(path, &file, &sql)?;
                if transactional {
                    check_transactional_sql(&file, &sql)?;
                }
                checksum_parts.push(sql.clone());
                steps.push(MigrationStep::Sql {
                    name: file,
                    sql,
                    transactional,
                });
            } else if let Some(name) = raw.rust {
                steps.push(MigrationStep::Rust {
                    name,
                    transactional,
                });
            } else if let Some(objects) = raw.drop_legacy {
                if objects.is_empty() {
                    return Err(MigrationError::InvalidMigration(format!(
                        "invalid manifest '{}': `drop_legacy` must list at least one object",
                        manifest_path.display()
                    )));
                }
                let objects = objects
                    .into_iter()
                    .map(|o| o.into_object(&manifest_path))
                    .collect::<MigrateResult<Vec<_>>>()?;
                steps.push(MigrationStep::DropLegacy {
                    objects,
                    transactional,
                });
            }
        }

        let snapshot = match manifest.snapshot {
            Some(file) => {
                let snapshot_path = resolve_in_dir(path, &file, "snapshot file")?;
                let text = tokio::fs::read_to_string(&snapshot_path)
                    .await
                    .map_err(|e| {
                        MigrationError::InvalidMigration(format!(
                            "cannot read snapshot file '{}': {}",
                            snapshot_path.display(),
                            e
                        ))
                    })?;
                let value = serde_json::from_str(&text).map_err(|e| {
                    MigrationError::InvalidMigration(format!(
                        "invalid snapshot file '{}': {}",
                        snapshot_path.display(),
                        e
                    ))
                })?;
                Some(value)
            }
            None => None,
        };

        let up_sql = steps
            .iter()
            .find_map(|step| match step {
                MigrationStep::Sql { sql, .. } => Some(sql.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let checksum = compute_checksum(&checksum_parts.join(STEP_SEPARATOR));

        Ok(MigrationFile {
            path: path.to_path_buf(),
            id,
            name,
            up_sql,
            down_sql,
            checksum,
            steps,
            baseline: manifest.baseline,
            snapshot,
            has_manifest: true,
        })
    }

    /// Write a migration to disk.
    pub async fn write_migration(&self, migration: &MigrationFile) -> MigrateResult<PathBuf> {
        self.ensure_dir().await?;

        let timestamp = OffsetDateTime::now_utc()
            .format(MIGRATION_ID_FORMAT)
            .unwrap_or_default();
        let dir_name = format!("{}_{}", timestamp, migration.name);
        let migration_dir = self.migrations_dir.join(&dir_name);

        tokio::fs::create_dir_all(&migration_dir)
            .await
            .map_err(MigrationError::Io)?;

        let up_path = migration_dir.join("up.sql");
        let down_path = migration_dir.join("down.sql");

        tokio::fs::write(&up_path, &migration.up_sql)
            .await
            .map_err(MigrationError::Io)?;

        if !migration.down_sql.is_empty() {
            tokio::fs::write(&down_path, &migration.down_sql)
                .await
                .map_err(MigrationError::Io)?;
        }

        Ok(migration_dir)
    }

    /// Generate a new migration ID.
    pub fn generate_id(&self) -> String {
        OffsetDateTime::now_utc()
            .format(MIGRATION_ID_FORMAT)
            .unwrap_or_default()
    }
}

/// Check if a path is a migration directory.
fn is_migration_dir(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }

    // Must have an up.sql file (or its legacy alias) or a manifest
    path.join("up.sql").exists()
        || path.join(LEGACY_UP_FILE).exists()
        || path.join(MANIFEST_FILE).exists()
}

/// Whether `path`'s directory name has the `<timestamp>_<name>` form of a
/// migration directory.
fn has_migration_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| parse_migration_name(n).is_ok())
}

/// Refuse a transactional SQL step holding a top-level transaction-control
/// statement (`BEGIN`, `START TRANSACTION`, `COMMIT`, `ROLLBACK`, `ABORT`,
/// `END`, `PREPARE TRANSACTION`): prax runs the step in its own transaction
/// together with its `StepApplied` event, which such a statement would end
/// or break. See [`crate::txscan`] for what counts as top-level.
/// Refuse a SQL step (`up.sql`, or a manifest's SQL step) with no
/// statement: empty, or only whitespace, comments and `;`. An empty
/// migration is almost always a mistake (a file saved before it was
/// written), and applying it would record a migration that did nothing.
fn check_has_statement(dir: &Path, step_name: &str, sql: &str) -> MigrateResult<()> {
    if crate::txscan::has_statement(sql) {
        return Ok(());
    }
    Err(MigrationError::InvalidMigration(format!(
        "SQL step '{step_name}' of migration '{}' has no SQL statement (it is empty, or only \
         whitespace and comments); write its SQL, or delete the migration directory",
        dir.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| dir.display().to_string())
    )))
}

fn check_transactional_sql(step_name: &str, sql: &str) -> MigrateResult<()> {
    if let Some(keyword) = crate::txscan::transaction_control_statement(sql) {
        return Err(MigrationError::InvalidMigration(format!(
            "SQL step '{step_name}' is transactional but contains a top-level `{keyword}` \
             statement; prax runs each transactional step in a transaction of its own \
             (with its StepApplied event), which transaction control would break. Remove \
             the statement, or run the SQL as a step with `transactional = false` in \
             {MANIFEST_FILE}"
        )));
    }
    Ok(())
}

/// Refuse a `down.sql` holding a top-level transaction-control statement:
/// rollback runs it in one transaction together with its `RolledBack`
/// event, which such a statement would end or break.
fn check_down_sql(sql: &str) -> MigrateResult<()> {
    if let Some(keyword) = crate::txscan::transaction_control_statement(sql) {
        return Err(MigrationError::InvalidMigration(format!(
            "'down.sql' contains a top-level `{keyword}` statement; prax runs it in a \
             transaction of its own (with its RolledBack event), which transaction control \
             would break. Remove the statement"
        )));
    }
    Ok(())
}

/// The migration id for `name_or_id`, which may be a bare id (the
/// timestamp) or a full directory name (`<timestamp>_<name>`). Anything that
/// is not a valid directory name is returned unchanged.
pub fn normalize_migration_id(name_or_id: &str) -> String {
    match parse_migration_name(name_or_id) {
        Ok((id, _)) => id,
        Err(_) => name_or_id.to_string(),
    }
}

/// Parse a migration directory name into (id, name).
fn parse_migration_name(name: &str) -> MigrateResult<(String, String)> {
    // Expected format: YYYYMMDDHHMMSS_name
    let parts: Vec<&str> = name.splitn(2, '_').collect();

    if parts.len() != 2 {
        return Err(MigrationError::InvalidMigration(format!(
            "Invalid migration name format: {}",
            name
        )));
    }

    let id = parts[0].to_string();
    let name = parts[1].to_string();

    // Validate ID looks like a timestamp
    if id.len() != 14 || !id.chars().all(|c| c.is_ascii_digit()) {
        return Err(MigrationError::InvalidMigration(format!(
            "Invalid migration ID (expected timestamp): {}",
            id
        )));
    }

    Ok((id, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_migration_name() {
        let (id, name) = parse_migration_name("20231215120000_create_users").unwrap();
        assert_eq!(id, "20231215120000");
        assert_eq!(name, "create_users");
    }

    #[test]
    fn test_parse_migration_name_invalid() {
        assert!(parse_migration_name("invalid").is_err());
        assert!(parse_migration_name("abc_test").is_err());
    }

    #[test]
    fn checksum_is_sha256_hex() {
        use sha2::{Digest, Sha256};
        let expected = hex::encode(Sha256::digest(b"SELECT 1;"));
        let got = compute_checksum("SELECT 1;");
        assert_eq!(got, expected);
        assert_eq!(got.len(), 64);
    }

    #[test]
    fn checksum_is_stable() {
        assert_eq!(
            compute_checksum(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn checksum_matches_known_vector() {
        assert_eq!(
            compute_checksum("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn legacy_checksum_still_matches() {
        let file = MigrationFile::new(
            "20240101000000",
            "x",
            MigrationSql {
                up: "x".to_string(),
                down: String::new(),
                warnings: Vec::new(),
                irreversible: Vec::new(),
            },
        );
        assert!(file.checksum_matches(&legacy_checksum("x")));
        assert!(file.checksum_matches(&compute_checksum("x")));
    }

    #[test]
    fn different_content_mismatches() {
        let file = MigrationFile::new(
            "20240101000000",
            "b",
            MigrationSql {
                up: "b".to_string(),
                down: String::new(),
                warnings: Vec::new(),
                irreversible: Vec::new(),
            },
        );
        assert!(!file.checksum_matches(&compute_checksum("a")));
    }

    #[test]
    fn test_compute_checksum() {
        let checksum1 = compute_checksum("CREATE TABLE users();");
        let checksum2 = compute_checksum("CREATE TABLE users();");
        let checksum3 = compute_checksum("DROP TABLE users;");

        assert_eq!(checksum1, checksum2);
        assert_ne!(checksum1, checksum3);
    }

    #[test]
    fn test_migration_file_new() {
        let sql = MigrationSql {
            up: "CREATE TABLE users();".to_string(),
            down: "DROP TABLE users;".to_string(),
            warnings: Vec::new(),
            irreversible: Vec::new(),
        };

        let migration = MigrationFile::new("20231215120000", "create_users", sql);
        assert_eq!(migration.id, "20231215120000");
        assert_eq!(migration.name, "create_users");
        assert!(!migration.checksum.is_empty());
    }

    /// An `up.sql` or SQL step with no statement (empty, whitespace,
    /// comments or bare semicolons) is refused at load, naming it.
    #[tokio::test]
    async fn empty_sql_steps_are_refused_at_load() {
        for (files, needle) in [
            (vec![("up.sql", "")], "up.sql"),
            (vec![("up.sql", "  \n\t\n")], "up.sql"),
            (
                vec![("up.sql", "-- nothing yet\n/* still /* nothing */ */\n;\n")],
                "up.sql",
            ),
            (
                vec![("migration.sql", "-- legacy, empty\n")],
                "migration.sql",
            ),
            (
                vec![
                    (
                        "migration.toml",
                        "[[steps]]\nsql = \"a.sql\"\n\n[[steps]]\nsql = \"b.sql\"\ntransactional = false\n",
                    ),
                    ("a.sql", "SELECT 1;"),
                    ("b.sql", "-- todo\n"),
                ],
                "b.sql",
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let d = temp.path().join("20240101000000_empty");
            std::fs::create_dir_all(&d).unwrap();
            for (name, content) in &files {
                std::fs::write(d.join(name), content).unwrap();
            }
            let err = MigrationFileManager::new(temp.path())
                .list_migrations()
                .await
                .unwrap_err();
            assert!(
                matches!(err, MigrationError::InvalidMigration(_)),
                "{files:?}: {err:?}"
            );
            let msg = err.to_string();
            assert!(msg.contains(needle), "{msg}");
            assert!(msg.contains("no SQL statement"), "{msg}");
            assert!(msg.contains("20240101000000_empty"), "{msg}");
        }
    }

    /// A manifest that does not parse is reported once as an invalid
    /// migration: "Invalid migration:" is not repeated inside it.
    #[tokio::test]
    async fn an_unparseable_manifest_says_invalid_migration_once() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path().join("20240101000000_bad");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("migration.toml"), "[[steps]\n").unwrap();
        let msg = MigrationFileManager::new(temp.path())
            .list_migrations()
            .await
            .unwrap_err()
            .to_string();
        assert!(
            msg.starts_with("Invalid migration: Failed to read migration at '"),
            "{msg}"
        );
        assert_eq!(msg.matches("Invalid migration").count(), 1, "{msg}");
        assert!(msg.contains("invalid manifest '"), "{msg}");
    }

    /// A manifest whose steps are all Rust steps has no SQL to check.
    #[tokio::test]
    async fn a_rust_only_manifest_is_not_empty() {
        let temp = tempfile::tempdir().unwrap();
        let d = temp.path().join("20240101000000_rust");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("migration.toml"),
            "[[steps]]\nrust = \"backfill\"\ntransactional = false\n",
        )
        .unwrap();
        let files = MigrationFileManager::new(temp.path())
            .list_migrations()
            .await
            .unwrap();
        assert_eq!(files.len(), 1);
    }

    #[tokio::test]
    async fn list_migrations_rejects_duplicate_ids() {
        let temp = tempfile::tempdir().unwrap();
        for dir in ["20231215120000_create_users", "20231215120000_create_posts"] {
            let d = temp.path().join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("up.sql"), "SELECT 1;").unwrap();
        }
        let err = MigrationFileManager::new(temp.path())
            .list_migrations()
            .await
            .unwrap_err();
        assert!(
            matches!(err, MigrationError::InvalidMigration(_)),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("'20231215120000'"), "{msg}");
        assert!(msg.contains("20231215120000_create_users"), "{msg}");
        assert!(msg.contains("20231215120000_create_posts"), "{msg}");
    }

    #[test]
    fn pre_0_16_serialized_migration_file_deserializes() {
        // A MigrationFile as serialized before 0.16: no steps, baseline,
        // snapshot or has_manifest.
        let json = r#"{"path":"m/20231215120000_a","id":"20231215120000","name":"a",
            "up_sql":"CREATE TABLE a();","down_sql":"","checksum":"abc"}"#;
        let m: MigrationFile = serde_json::from_str(json).unwrap();
        assert_eq!(m.id, "20231215120000");
        assert!(!m.baseline && !m.has_manifest && m.snapshot.is_none());
        assert_eq!(
            m.steps,
            vec![MigrationStep::Sql {
                name: "up.sql".to_string(),
                sql: "CREATE TABLE a();".to_string(),
                transactional: true,
            }]
        );
        // A current value round-trips unchanged.
        let current = MigrationFile::new(
            "20231215120000",
            "a",
            MigrationSql {
                up: "SELECT 1;".to_string(),
                down: String::new(),
                warnings: Vec::new(),
                irreversible: Vec::new(),
            },
        );
        let back: MigrationFile =
            serde_json::from_str(&serde_json::to_string(&current).unwrap()).unwrap();
        assert_eq!(back.steps, current.steps);
        assert_eq!(back.checksum, current.checksum);
    }

    #[tokio::test]
    async fn test_list_migrations_fails_loudly_on_corrupt_migration() {
        let temp = tempfile::tempdir().unwrap();
        let manager = MigrationFileManager::new(temp.path());

        // A valid migration alongside a corrupt one (bad directory name).
        let valid_dir = temp.path().join("20231215120000_create_users");
        std::fs::create_dir_all(&valid_dir).unwrap();
        std::fs::write(valid_dir.join("up.sql"), "CREATE TABLE users();").unwrap();

        let corrupt_dir = temp.path().join("not_a_timestamp_broken");
        std::fs::create_dir_all(&corrupt_dir).unwrap();
        std::fs::write(corrupt_dir.join("up.sql"), "SELECT 1;").unwrap();

        let err = manager.list_migrations().await.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("not_a_timestamp_broken"),
            "error should include the corrupt migration path, got: {msg}"
        );
    }

    #[test]
    fn normalize_migration_id_accepts_id_or_directory_name() {
        assert_eq!(normalize_migration_id("20261216000000"), "20261216000000");
        assert_eq!(
            normalize_migration_id("20261216000000_baseline"),
            "20261216000000"
        );
        assert_eq!(
            normalize_migration_id("20261216000000_two_words"),
            "20261216000000"
        );
        assert_eq!(normalize_migration_id("whatever"), "whatever");
        assert_eq!(normalize_migration_id("abc_def"), "abc_def");
    }

    #[tokio::test]
    async fn legacy_migration_sql_is_read_as_up_sql_with_same_checksum() {
        let temp = tempfile::tempdir().unwrap();
        let sql = "CREATE TABLE t (id INT);";

        let legacy = temp.path().join("20240101000000_legacy");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("migration.sql"), sql).unwrap();

        let current = temp.path().join("20240102000000_current");
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(current.join("up.sql"), sql).unwrap();

        let files = MigrationFileManager::new(temp.path())
            .list_migrations()
            .await
            .unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].up_sql, sql);
        assert_eq!(files[0].checksum, files[1].checksum);
        assert_eq!(files[0].steps, files[1].steps);
    }

    /// `list_migrations` over one directory `dir_name` holding `files`.
    async fn list_one(dir_name: &str, files: &[(&str, &str)]) -> MigrateResult<Vec<MigrationFile>> {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(dir_name);
        std::fs::create_dir_all(&dir).unwrap();
        for (name, content) in files {
            std::fs::write(dir.join(name), content).unwrap();
        }
        MigrationFileManager::new(temp.path())
            .list_migrations()
            .await
    }

    #[tokio::test]
    async fn timestamp_directory_without_migration_files_is_an_error() {
        let err = list_one("20240101000000_empty", &[("down.sql", "SELECT 1;")])
            .await
            .unwrap_err();
        assert!(
            matches!(err, MigrationError::InvalidMigration(_)),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("20240101000000_empty"), "{msg}");
        assert!(msg.contains("up.sql"), "{msg}");
        let err = list_one("20240101000000_bare", &[]).await.unwrap_err();
        assert!(err.to_string().contains("20240101000000_bare"), "{err}");
    }

    #[tokio::test]
    async fn non_timestamp_directory_without_migration_files_is_ignored() {
        let files = list_one("notes", &[("readme.txt", "hi")]).await.unwrap();
        assert!(files.is_empty());
        let files = list_one("2024_draft", &[]).await.unwrap();
        assert!(files.is_empty());
    }

    /// A directory without a timestamp name that holds a migration file is
    /// refused (deliberately: a misnamed migration would otherwise be
    /// skipped without a word), naming the directory.
    #[tokio::test]
    async fn non_timestamp_directory_with_a_migration_file_is_refused() {
        for file in ["up.sql", "migration.sql", "migration.toml"] {
            let err = list_one("add_users", &[(file, "SELECT 1;")])
                .await
                .unwrap_err();
            assert!(
                matches!(err, MigrationError::InvalidMigration(_)),
                "{err:?}"
            );
            assert!(err.to_string().contains("add_users"), "{file}: {err}");
        }
    }

    #[tokio::test]
    async fn transactional_step_with_transaction_control_is_refused() {
        // Plain up.sql: one transactional step.
        let err = list_one(
            "20240101000000_tx",
            &[("up.sql", "BEGIN;\nCREATE TABLE t (id INT);\nCOMMIT;\n")],
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, MigrationError::InvalidMigration(_)),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("BEGIN"), "{msg}");
        assert!(msg.contains("up.sql"), "{msg}");
        assert!(msg.contains("transactional = false"), "{msg}");

        // A manifest step (transactional by default).
        let err = list_one(
            "20240101000000_tx",
            &[
                ("migration.toml", "[[steps]]\nsql = \"01.sql\"\n"),
                ("01.sql", "CREATE TABLE t (id INT);\nCOMMIT;"),
            ],
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("COMMIT") && msg.contains("01.sql"), "{msg}");
        assert!(msg.contains("transactional = false"), "{msg}");
    }

    #[tokio::test]
    async fn down_sql_with_transaction_control_is_refused() {
        // Rollback runs down.sql in one transaction with its RolledBack event.
        for manifest in [false, true] {
            let mut files = vec![
                ("up.sql", "CREATE TABLE t (id INT);"),
                ("down.sql", "DROP TABLE t;\nCOMMIT;\n"),
            ];
            if manifest {
                files.push(("migration.toml", "[[steps]]\nsql = \"up.sql\"\n"));
            }
            let err = list_one("20240101000000_tx", &files).await.unwrap_err();
            assert!(
                matches!(err, MigrationError::InvalidMigration(_)),
                "{err:?}"
            );
            let msg = err.to_string();
            assert!(msg.contains("down.sql") && msg.contains("COMMIT"), "{msg}");
            assert!(msg.contains("RolledBack"), "{msg}");
        }
        // A clean down.sql loads.
        let files = list_one(
            "20240101000000_ok",
            &[
                ("up.sql", "CREATE TABLE t (id INT);"),
                ("down.sql", "DROP TABLE t;"),
            ],
        )
        .await
        .unwrap();
        assert_eq!(files.len(), 1);
    }

    #[tokio::test]
    async fn non_transactional_step_may_hold_transaction_control() {
        let files = list_one(
            "20240101000000_tx",
            &[
                (
                    "migration.toml",
                    "[[steps]]\nsql = \"01.sql\"\ntransactional = false\n",
                ),
                ("01.sql", "BEGIN; CREATE TABLE t (id INT); COMMIT;"),
            ],
        )
        .await
        .unwrap();
        assert_eq!(files.len(), 1);
    }

    #[tokio::test]
    async fn function_bodies_are_not_transaction_control() {
        let up = "CREATE FUNCTION touch() RETURNS trigger AS $$\nBEGIN\n  RETURN NEW;\nEND;\n$$ \
                  LANGUAGE plpgsql;\nCOMMENT ON FUNCTION touch() IS 'COMMIT';\n";
        let files = list_one("20240101000000_fn", &[("up.sql", up)])
            .await
            .unwrap();
        assert_eq!(files.len(), 1);
    }

    #[tokio::test]
    async fn up_sql_wins_over_migration_sql() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("20240101000000_both");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("up.sql"), "SELECT 1;").unwrap();
        std::fs::write(dir.join("migration.sql"), "SELECT 2;").unwrap();

        let files = MigrationFileManager::new(temp.path())
            .list_migrations()
            .await
            .unwrap();
        assert_eq!(files[0].up_sql, "SELECT 1;");
    }
}
