//! CLI configuration handling.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::error::CliResult;

/// Default config file name (lives in project root)
pub const CONFIG_FILE_NAME: &str = "prax.toml";

/// Default Prax directory name
pub const PRAX_DIR: &str = "prax";

/// Default schema file name (relative to prax directory)
pub const SCHEMA_FILE_NAME: &str = "schema.prax";

/// Default schema file path (relative to project root)
pub const SCHEMA_FILE_PATH: &str = "prax/schema.prax";

/// Default migrations directory (relative to project root)
pub const MIGRATIONS_DIR: &str = "prax/migrations";

/// Default seeds directory (relative to project root)
pub const SEEDS_DIR: &str = "prax/seeds";

/// Prax CLI configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct Config {
    /// Database configuration
    pub database: DatabaseConfig,

    /// Generator configuration
    pub generator: GeneratorConfig,

    /// Migration configuration
    pub migrations: MigrationConfig,

    /// Seed configuration
    pub seed: SeedConfig,

    /// Migration runtime (`migrate deploy` and friends)
    pub migrate: MigrateConfig,
}

impl Config {
    /// Load configuration from a file
    pub fn load(path: &Path) -> CliResult<Self> {
        let content = std::fs::read_to_string(path)?;
        let config: Config = toml::from_str(&content)?;
        Ok(config)
    }

    /// Save configuration to a file
    pub fn save(&self, path: &Path) -> CliResult<()> {
        let content = toml::to_string_pretty(self)?;
        std::fs::write(path, content)?;
        Ok(())
    }

    /// Create a default config for a specific provider
    pub fn default_for_provider(provider: &str) -> Self {
        let mut config = Self::default();
        config.database.provider = provider.to_string();
        config
    }
}

/// Database configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DatabaseConfig {
    /// Database provider (postgresql, mysql, sqlite)
    pub provider: String,

    /// Database connection URL
    pub url: Option<String>,

    /// Shadow database URL (for safe migrations)
    pub shadow_url: Option<String>,

    /// Direct database URL (bypasses connection pooling)
    pub direct_url: Option<String>,

    /// Path to seed file
    pub seed_path: Option<PathBuf>,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            provider: "postgresql".to_string(),
            url: None,
            shadow_url: None,
            direct_url: None,
            seed_path: None,
        }
    }
}

/// Generator configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneratorConfig {
    /// Output directory for generated code
    pub output: String,

    /// Features to enable (serde, graphql, etc.)
    pub features: Option<Vec<String>>,

    /// Custom prelude imports
    pub prelude: Option<Vec<String>>,
}

impl Default for GeneratorConfig {
    fn default() -> Self {
        Self {
            output: "./src/generated".to_string(),
            features: None,
            prelude: None,
        }
    }
}

/// Migration configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MigrationConfig {
    /// Directory for migration files
    pub directory: String,

    /// Migration table name
    pub table_name: String,

    /// Schema for migration table (PostgreSQL only)
    pub schema: Option<String>,
}

impl Default for MigrationConfig {
    fn default() -> Self {
        Self {
            directory: MIGRATIONS_DIR.to_string(),
            table_name: "_prax_migrations".to_string(),
            schema: None,
        }
    }
}

/// Migration runtime configuration (`[migrate]`).
///
/// Every field is optional; an absent field keeps the `prax-migrate`
/// default.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MigrateConfig {
    /// Schema holding the event log and migrated objects. When absent,
    /// `[migrations].schema` is used, then `public`; set one or the other.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,

    /// Advisory lock key serialising concurrent deploys
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_key: Option<i64>,

    /// Per-statement `lock_timeout`, in milliseconds
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_timeout_ms: Option<u64>,

    /// Retries after a lock timeout
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_retries: Option<u32>,

    /// Pause between retries, in milliseconds
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_backoff_ms: Option<u64>,

    /// Adoption of a legacy migration tracking table
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adopt: Option<MigrateAdoptConfig>,
}

impl MigrateConfig {
    /// The lock retry policy: configured values over the library defaults.
    pub fn lock_retry_policy(&self) -> prax_migrate::LockRetryPolicy {
        let mut policy = prax_migrate::LockRetryPolicy::default();
        if let Some(ms) = self.lock_timeout_ms {
            policy.timeout = std::time::Duration::from_millis(ms);
        }
        if let Some(retries) = self.lock_retries {
            policy.retries = retries;
        }
        if let Some(ms) = self.lock_backoff_ms {
            policy.backoff = std::time::Duration::from_millis(ms);
        }
        policy
    }
}

/// `[migrate.adopt]`: take over a legacy tracking table.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MigrateAdoptConfig {
    /// Legacy tracking table (in the migrate schema)
    pub legacy_table: String,

    /// Column holding one entry per applied legacy migration
    pub key_column: String,

    /// Name the legacy table is renamed to (library default when absent)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rename_to: Option<String>,

    /// File with the expected legacy entries, one per line. Relative paths
    /// are resolved against the project root (the directory of `prax.toml`).
    pub expected_entries_file: PathBuf,

    /// The baseline migration recorded as adopted: its id (timestamp) or
    /// directory name
    pub baseline: String,

    /// Legacy objects tolerated until a `drop_legacy` step removes them
    #[serde(default)]
    pub legacy_objects: Vec<LegacyObjectConfig>,
}

/// A legacy object in `[migrate.adopt]`: either
/// `{ trigger = "name", table = "t", schema = "s" }` or
/// `{ function = "name", args = "int, text", schema = "s" }`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegacyObjectConfig {
    /// Trigger name
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,

    /// Table the trigger is attached to
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,

    /// Function name
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,

    /// Function argument types, as in `DROP FUNCTION name(args)`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,

    /// Schema of the table or function
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
}

impl LegacyObjectConfig {
    /// Convert to the library type, validating the field combination.
    pub fn to_legacy_object(&self) -> CliResult<prax_migrate::LegacyObject> {
        match (&self.trigger, &self.function) {
            (Some(name), None) => {
                let table = self.table.clone().ok_or_else(|| {
                    crate::error::CliError::Config(format!(
                        "migrate.adopt.legacy_objects: trigger '{name}' needs a `table`"
                    ))
                })?;
                Ok(prax_migrate::LegacyObject::Trigger {
                    name: name.clone(),
                    table,
                    schema: self.schema.clone(),
                })
            }
            (None, Some(name)) => Ok(prax_migrate::LegacyObject::Function {
                name: name.clone(),
                args: self.args.clone().unwrap_or_default(),
                schema: self.schema.clone(),
            }),
            _ => Err(crate::error::CliError::Config(
                "migrate.adopt.legacy_objects: each entry needs exactly one of `trigger` or \
                 `function`"
                    .to_string(),
            )),
        }
    }
}

/// Seed configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SeedConfig {
    /// Directory for seed files
    pub directory: String,

    /// Path to seed script (relative to seeds directory or absolute)
    pub script: Option<PathBuf>,

    /// Run seed automatically after migrations
    pub auto_seed: bool,

    /// Environment-specific seeding
    /// Key: environment name, Value: whether to seed in that environment
    pub environments: std::collections::HashMap<String, bool>,
}

impl Default for SeedConfig {
    fn default() -> Self {
        let mut environments = std::collections::HashMap::new();
        environments.insert("development".to_string(), true);
        environments.insert("test".to_string(), true);
        environments.insert("staging".to_string(), false);
        environments.insert("production".to_string(), false);

        Self {
            directory: SEEDS_DIR.to_string(),
            script: None,
            auto_seed: false,
            environments,
        }
    }
}

impl SeedConfig {
    /// Check if seeding should run for the given environment
    pub fn should_seed(&self, environment: &str) -> bool {
        self.environments.get(environment).copied().unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_parses_migrate_table() {
        let config: Config = toml::from_str(
            r#"
[migrate]
schema = "app"
lock_key = 7164774469752940402
lock_timeout_ms = 5000
lock_retries = 9
lock_backoff_ms = 4000

[migrate.adopt]
legacy_table = "_prax_migrations"
key_column = "filename"
rename_to = "_prax_migrations_legacy"
expected_entries_file = "prax/legacy_migrations.txt"
baseline = "20261216000000_baseline"
legacy_objects = [{ trigger = "users_credential_epoch", table = "users" }]
"#,
        )
        .unwrap();
        let m = &config.migrate;
        assert_eq!(m.schema.as_deref(), Some("app"));
        assert_eq!(m.lock_key, Some(7164774469752940402));
        assert_eq!(m.lock_timeout_ms, Some(5000));
        assert_eq!(m.lock_retries, Some(9));
        assert_eq!(m.lock_backoff_ms, Some(4000));
        let adopt = m.adopt.as_ref().unwrap();
        assert_eq!(adopt.legacy_table, "_prax_migrations");
        assert_eq!(adopt.key_column, "filename");
        assert_eq!(adopt.rename_to.as_deref(), Some("_prax_migrations_legacy"));
        assert_eq!(adopt.baseline, "20261216000000_baseline");
        assert_eq!(adopt.legacy_objects.len(), 1);
        assert_eq!(
            adopt.legacy_objects[0].to_legacy_object().unwrap(),
            prax_migrate::LegacyObject::Trigger {
                name: "users_credential_epoch".into(),
                table: "users".into(),
                schema: None,
            }
        );
    }

    #[test]
    fn migrate_table_rejects_unknown_fields() {
        assert!(toml::from_str::<Config>("[migrate]\nschem = \"x\"\n").is_err());
        assert!(
            toml::from_str::<Config>(
                "[migrate.adopt]\nlegacy_table = \"a\"\nkey_column = \"b\"\n\
                 expected_entries_file = \"c\"\nbaseline = \"d\"\nbaselin = \"e\"\n"
            )
            .is_err()
        );
    }

    #[test]
    fn legacy_object_rejects_unknown_keys() {
        let doc = |obj: &str| {
            format!(
                "[migrate.adopt]\nlegacy_table = \"a\"\nkey_column = \"b\"\n\
                 expected_entries_file = \"c\"\nbaseline = \"d\"\nlegacy_objects = [{obj}]\n"
            )
        };
        assert!(toml::from_str::<Config>(&doc("{ trigger = \"x\", table = \"users\" }")).is_ok());
        assert!(toml::from_str::<Config>(&doc("{ triger = \"x\", table = \"users\" }")).is_err());
    }

    #[test]
    fn migrate_table_is_optional() {
        let config: Config = toml::from_str("[database]\nurl = \"x\"\n").unwrap();
        assert!(config.migrate.schema.is_none());
        assert!(config.migrate.adopt.is_none());
    }
}
