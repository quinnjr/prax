//! Migration file management.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::macros::format_description;

use crate::error::{MigrateResult, MigrationError};
use crate::sql::MigrationSql;

/// Timestamp format for migration IDs: `YYYYMMDDHHMMSS` (14 digits).
const MIGRATION_ID_FORMAT: &[time::format_description::FormatItem<'_>] =
    format_description!("[year][month][day][hour][minute][second]");

/// A migration file on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationFile {
    /// Path to the migration file.
    pub path: PathBuf,
    /// Migration ID (extracted from filename).
    pub id: String,
    /// Migration name (human readable).
    pub name: String,
    /// Up SQL content.
    pub up_sql: String,
    /// Down SQL content.
    pub down_sql: String,
    /// Checksum of the migration content.
    pub checksum: String,
}

impl MigrationFile {
    /// Create a new migration file.
    pub fn new(id: impl Into<String>, name: impl Into<String>, sql: MigrationSql) -> Self {
        let id = id.into();
        let name = name.into();
        let checksum = compute_checksum(&sql.up);

        Self {
            path: PathBuf::new(),
            id,
            name,
            up_sql: sql.up,
            down_sql: sql.down,
            checksum,
        }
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

/// Whether a stored checksum matches `content`, in either the current
/// SHA-256 form or the legacy form.
pub fn checksums_match(stored: &str, content: &str) -> bool {
    stored == compute_checksum(content) || stored == legacy_checksum(content)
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
            if path.is_dir() && is_migration_dir(&path) {
                paths.push(path);
            }
        }

        // Sort by name (which should be timestamp-prefixed)
        paths.sort();

        for path in paths {
            let migration = self.read_migration(&path).await.map_err(|e| {
                MigrationError::InvalidMigration(format!(
                    "Failed to read migration at '{}': {}",
                    path.display(),
                    e
                ))
            })?;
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

        let up_path = path.join("up.sql");
        let down_path = path.join("down.sql");

        let up_sql = tokio::fs::read_to_string(&up_path)
            .await
            .map_err(MigrationError::Io)?;

        let down_sql = if down_path.exists() {
            tokio::fs::read_to_string(&down_path)
                .await
                .map_err(MigrationError::Io)?
        } else {
            String::new()
        };

        let checksum = compute_checksum(&up_sql);

        Ok(MigrationFile {
            path: path.to_path_buf(),
            id,
            name,
            up_sql,
            down_sql,
            checksum,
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

    // Must have an up.sql file
    path.join("up.sql").exists()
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
        assert!(checksums_match(&legacy_checksum("x"), "x"));
    }

    #[test]
    fn different_content_mismatches() {
        assert!(!checksums_match(&compute_checksum("a"), "b"));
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
        };

        let migration = MigrationFile::new("20231215120000", "create_users", sql);
        assert_eq!(migration.id, "20231215120000");
        assert_eq!(migration.name, "create_users");
        assert!(!migration.checksum.is_empty());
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
}
