//! Shadow database support for safe migration testing.
//!
//! Shadow databases are intended to be temporary databases used to:
//! - Test migrations before applying them to production
//! - Validate migration correctness and rollback safety
//! - Generate accurate diffs by comparing desired schema vs actual state
//! - Detect drift between schema definition and database state
//!
//! # Implementation status
//!
//! With the `postgres` feature the lifecycle operations
//! (`ShadowDatabase::create`, `apply_migration`, `apply_migrations`, `reset`,
//! `drop`, and `ShadowDatabaseManager::cleanup_all`) run against a real
//! PostgreSQL server. DDL goes through an admin connection to the database
//! named in [`ShadowConfig::base_url`]; migrations are applied over a
//! connection to the shadow database itself, and
//! `ShadowDatabase::migrator` / `migrator_builder` give a `PgMigrator`
//! pointed at it.
//!
//! Each step runs the way `PgMigrator::deploy` runs it, so the shadow
//! predicts deploy failures: a transactional step runs in a transaction with
//! `SET LOCAL lock_timeout`, a `transactional = false` step runs as one
//! plain batch on a session whose `lock_timeout` is set first, and session
//! state is reset (`RESET ALL`) between steps. So a `CREATE INDEX
//! CONCURRENTLY` in a transactional step fails on the shadow as it would in
//! deploy (SQLSTATE `25001`). There is no lock-timeout retry: nothing else
//! uses a shadow database.
//!
//! [`ShadowConfig::base_url`] must be a URL (`postgres://...`); key=value
//! connection strings are refused, since the shadow's URL is derived by
//! replacing the URL's database.
//!
//! Database names are interpolated into DDL, so every name is validated
//! (ASCII letters, digits and `_`, at most 63 bytes) and double-quoted.
//! `cleanup_all` drops only databases whose name starts with the
//! configured prefix, compared literally (not as a `LIKE` pattern), and
//! continues in the generated shape (`{prefix}{hex}_{hex}`).
//!
//! Without the `postgres` feature the lifecycle operations return
//! [`MigrationError::ExecutionUnavailable`] instead of reporting success.
//!
//! The offline helpers work either way:
//! - Shadow database name/URL generation (`ShadowConfig`)
//! - DDL statement generation (`create_sql`, `drop_sql`, `verify_schema_sql`)
//! - Schema drift detection (`detect_drift`, `SchemaDrift`)

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use prax_schema::Schema;
use prax_schema::ast::IndexKey;

use crate::checks::{Unread, declared_checks};
use crate::error::{MigrateResult, MigrationError};
use crate::expr::normalized;
use crate::file::MigrationFile;

/// Hex digits of the millisecond timestamp in a generated shadow name
/// (enough until the year 2527).
const SHADOW_TIMESTAMP_HEX_DIGITS: usize = 11;
/// Hex digits of the random part of a generated shadow name (a `u32`).
const SHADOW_RANDOM_HEX_DIGITS: usize = 8;

/// Configuration for shadow database operations.
#[derive(Debug, Clone)]
pub struct ShadowConfig {
    /// Connection URL (`postgres://...`) of the admin database the shadow
    /// databases are created from. The shadow's URL replaces its database.
    /// Key=value connection strings are not supported.
    pub base_url: String,
    /// Prefix for shadow database names.
    pub prefix: String,
    /// Drop a shadow database that is still `Ready` when its
    /// [`ShadowDatabase`] is dropped (default `true`). The drop runs on a
    /// separate thread with its own runtime, and `Drop` waits for it for at
    /// most 10 seconds (connect plus `DROP DATABASE`), independent of
    /// [`timeout_seconds`](Self::timeout_seconds); if it fails or times
    /// out, a warning naming the database is logged (with the `tracing`
    /// feature): it may be left behind. Call
    /// [`ShadowDatabase::drop`] to handle errors yourself.
    pub auto_cleanup: bool,
    /// Connect timeout, in seconds, for the connections `ShadowDatabase` and
    /// `ShadowDatabaseManager` open (admin and migration connections); `0`
    /// leaves the driver's default. A migrator from
    /// [`ShadowDatabase::migrator_builder`] uses its own settings instead.
    pub timeout_seconds: u64,
    /// Statement timeout, in seconds, on the connections that run
    /// migrations (not on the admin connection's `CREATE` and `DROP
    /// DATABASE`, which wait for a checkpoint). `None` (the default) sets
    /// none, like `PgMigrator::deploy`, so a shadow run behaves as deploy
    /// will; opt in with
    /// [`with_statement_timeout`](Self::with_statement_timeout).
    pub statement_timeout_seconds: Option<u64>,
}

/// How long [`ShadowDatabase`]'s `Drop` waits for its auto-cleanup
/// (connect plus `DROP DATABASE`): 10 seconds, independent of
/// [`ShadowConfig::timeout_seconds`] (1 second in this crate's unit tests).
#[cfg(feature = "postgres")]
const DROP_CLEANUP_TIMEOUT: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_secs(1)
} else {
    std::time::Duration::from_secs(10)
};

impl Default for ShadowConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            prefix: "_prax_shadow_".to_string(),
            auto_cleanup: true,
            timeout_seconds: 300, // 5 minutes
            statement_timeout_seconds: None,
        }
    }
}

impl ShadowConfig {
    /// Create a new shadow database config.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            ..Default::default()
        }
    }

    /// Set a custom prefix for shadow database names.
    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self
    }

    /// Disable auto-cleanup (for debugging).
    pub fn no_auto_cleanup(mut self) -> Self {
        self.auto_cleanup = false;
        self
    }

    /// Set the connect timeout ([`timeout_seconds`](Self::timeout_seconds)).
    pub fn with_timeout(mut self, seconds: u64) -> Self {
        self.timeout_seconds = seconds;
        self
    }

    /// Set a statement timeout on the shadow connections that run migrations
    /// ([`statement_timeout_seconds`](Self::statement_timeout_seconds));
    /// off by default.
    pub fn with_statement_timeout(mut self, seconds: u64) -> Self {
        self.statement_timeout_seconds = Some(seconds);
        self
    }

    /// Generate a unique shadow database name: the prefix, the Unix time in
    /// milliseconds as 11 lowercase hex digits, `_`, and 8 random lowercase
    /// hex digits.
    pub fn generate_name(&self) -> String {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let random: u32 = rand_simple();
        // Fixed widths, so `is_shadow_database` can require this exact shape.
        format!(
            "{}{:0ts$x}_{:0rnd$x}",
            self.prefix,
            timestamp,
            random,
            ts = SHADOW_TIMESTAMP_HEX_DIGITS,
            rnd = SHADOW_RANDOM_HEX_DIGITS
        )
    }

    /// Fail unless [`base_url`](Self::base_url) is a URL (`scheme://...`).
    /// A key=value connection string (`host=... dbname=...`) has no
    /// database segment to replace, so it cannot name a shadow database.
    pub fn validate_base_url(&self) -> MigrateResult<()> {
        if self.base_url.contains("://") {
            return Ok(());
        }
        Err(MigrationError::ShadowDatabaseError(
            "shadow databases need a URL base (postgres://user@host/db); \
             key=value connection strings are not supported"
                .to_string(),
        ))
    }

    /// Get the full connection URL for a shadow database.
    ///
    /// The database name replaces the last path segment of the base URL; the
    /// query string (`?sslmode=...`) is kept. The base must be a URL (see
    /// [`validate_base_url`](Self::validate_base_url)); for a key=value
    /// string the result is meaningless, and every operation refuses it.
    pub fn shadow_url(&self, db_name: &str) -> String {
        let (base, query) = match self.base_url.split_once('?') {
            Some((base, query)) => (base, Some(query)),
            None => (self.base_url.as_str(), None),
        };
        // After `://` the first `/` starts the path; without one there is
        // no database segment to replace.
        let authority_start = base.find("://").map_or(0, |i| i + 3);
        let prefix = match base[authority_start..].find('/') {
            Some(i) => &base[..authority_start + i],
            None => base,
        };
        match query {
            Some(query) => format!("{prefix}/{db_name}?{query}"),
            None => format!("{prefix}/{db_name}"),
        }
    }
}

/// Simple random number generator for unique names.
fn rand_simple() -> u32 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::thread::current().id().hash(&mut hasher);
    SystemTime::now().hash(&mut hasher);
    hasher.finish() as u32
}

/// Current state of a shadow database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShadowState {
    /// Shadow database not yet created.
    NotCreated,
    /// Shadow database exists and is ready.
    Ready,
    /// Shadow database has been dropped.
    Dropped,
    /// Shadow database is in an error state.
    Error,
}

/// A shadow database instance for testing migrations.
#[derive(Debug)]
pub struct ShadowDatabase {
    config: ShadowConfig,
    db_name: String,
    state: ShadowState,
    applied_migrations: Vec<String>,
    /// Set by [`ShadowDatabaseManager::cleanup_all`] when it drops this
    /// database, so [`state`](Self::state) reports `Dropped`.
    dropped_by_manager: Arc<AtomicBool>,
}

impl ShadowDatabase {
    /// Create a new shadow database manager.
    pub fn new(config: ShadowConfig) -> Self {
        let db_name = config.generate_name();
        Self {
            config,
            db_name,
            state: ShadowState::NotCreated,
            applied_migrations: Vec::new(),
            dropped_by_manager: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Get the shadow database name.
    pub fn name(&self) -> &str {
        &self.db_name
    }

    /// Get the full connection URL for this shadow database.
    pub fn url(&self) -> String {
        self.config.shadow_url(&self.db_name)
    }

    /// Get the current state. `Dropped` once [`drop`](Self::drop) or the
    /// [`ShadowDatabaseManager::cleanup_all`] of the manager that created it
    /// dropped the database.
    pub fn state(&self) -> ShadowState {
        if self.dropped_by_manager.load(Ordering::SeqCst) {
            ShadowState::Dropped
        } else {
            self.state
        }
    }

    /// Get list of applied migrations.
    pub fn applied_migrations(&self) -> &[String] {
        &self.applied_migrations
    }

    /// Create the shadow database.
    ///
    /// Connects to the admin database named in the config's base URL and
    /// runs [`Self::create_sql`]. Returns the shadow database name.
    ///
    /// Without the `postgres` feature this always returns
    /// [`MigrationError::ExecutionUnavailable`].
    pub async fn create(&mut self) -> MigrateResult<String> {
        if self.state() != ShadowState::NotCreated {
            return Err(MigrationError::ShadowDatabaseError(format!(
                "Shadow database already in state {:?}",
                self.state()
            )));
        }

        #[cfg(feature = "postgres")]
        {
            pg::validate_prefix(&self.config.prefix)?;
            pg::validate_name(&self.db_name)?;
            self.config.validate_base_url()?;
            let admin = pg::admin_client(&self.config).await?;
            self.create_with(&admin).await?;
            Ok(self.db_name.clone())
        }
        #[cfg(not(feature = "postgres"))]
        {
            Err(MigrationError::execution_unavailable(format!(
                "cannot create shadow database '{}': the `postgres` feature is not enabled",
                self.db_name
            )))
        }
    }

    /// Generate the SQL to create this shadow database.
    pub fn create_sql(&self) -> String {
        format!(
            "CREATE DATABASE {} WITH TEMPLATE template0 ENCODING 'UTF8'",
            quote_identifier(&self.db_name)
        )
    }

    /// Generate the SQL to drop this shadow database.
    ///
    /// Uses `WITH (FORCE)` (PostgreSQL 13+) so open connections do not block
    /// the drop.
    pub fn drop_sql(&self) -> String {
        format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            quote_identifier(&self.db_name)
        )
    }

    /// Apply a migration to the shadow database.
    ///
    /// Runs each of the migration's steps in order over a connection to the
    /// shadow database, the way `PgMigrator::deploy` runs them (see the
    /// module docs). `Rust` steps cannot run here (there is no step
    /// registry) and fail the call; use [`Self::migrator_builder`] with
    /// registered data steps for those. A failed step leaves the migration
    /// unrecorded.
    ///
    /// Without the `postgres` feature this always returns
    /// [`MigrationError::ExecutionUnavailable`].
    pub async fn apply_migration(&mut self, migration: &MigrationFile) -> MigrateResult<()> {
        self.apply_migrations(std::slice::from_ref(migration)).await
    }

    /// Apply multiple migrations to the shadow database, in order, over one
    /// connection, stopping at the first failure.
    pub async fn apply_migrations(&mut self, migrations: &[MigrationFile]) -> MigrateResult<()> {
        #[cfg(feature = "postgres")]
        {
            self.require_ready("apply migration to")?;
            if migrations.is_empty() {
                return Ok(());
            }
            let mut client = pg::connect_url(&self.url(), &self.config).await?;
            let policy = crate::retry::LockRetryPolicy::default();
            for migration in migrations {
                pg::apply_steps(&mut client, migration, &policy)
                    .await
                    .map_err(|e| {
                        MigrationError::ShadowDatabaseError(format!(
                            "migration '{}' failed on shadow database '{}': {e}",
                            migration.id, self.db_name
                        ))
                    })?;
                self.applied_migrations.push(migration.id.clone());
            }
            Ok(())
        }
        #[cfg(not(feature = "postgres"))]
        {
            match migrations.first() {
                Some(migration) => Err(MigrationError::execution_unavailable(format!(
                    "cannot apply migration '{}' to shadow database '{}': the `postgres` feature is not enabled",
                    migration.id, self.db_name
                ))),
                None => Ok(()),
            }
        }
    }

    /// A [`PgMigratorBuilder`](crate::postgres::PgMigratorBuilder) whose URL
    /// is this shadow database (same host and credentials, shadow name
    /// substituted). Set the migrations directory and anything else, then
    /// `build()`.
    #[cfg(feature = "postgres")]
    pub fn migrator_builder(&self) -> crate::postgres::PgMigratorBuilder {
        crate::postgres::PgMigrator::builder().url(self.url())
    }

    /// A [`PgMigrator`](crate::postgres::PgMigrator) connected to this shadow
    /// database, reading migrations from the builder's default directory
    /// (`./migrations`, which must exist). Use [`Self::migrator_builder`] to
    /// choose the directory.
    #[cfg(feature = "postgres")]
    pub async fn migrator(&self) -> MigrateResult<crate::postgres::PgMigrator> {
        self.require_ready("build a migrator for")?;
        self.migrator_builder().build().await
    }

    #[cfg(feature = "postgres")]
    fn require_ready(&self, action: &str) -> MigrateResult<()> {
        if self.state() == ShadowState::Ready {
            Ok(())
        } else {
            Err(MigrationError::ShadowDatabaseError(format!(
                "cannot {action} shadow database '{}' in state {:?}",
                self.db_name,
                self.state()
            )))
        }
    }

    /// `CREATE DATABASE` over `admin`; the state becomes `Ready`.
    #[cfg(feature = "postgres")]
    async fn create_with(&mut self, admin: &tokio_postgres::Client) -> MigrateResult<()> {
        admin
            .batch_execute(&self.create_sql())
            .await
            .map_err(|e| pg::db_error(&format!("create shadow database '{}'", self.db_name), &e))?;
        self.state = ShadowState::Ready;
        self.dropped_by_manager.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// `DROP DATABASE` over `admin`; the state becomes `Dropped`.
    #[cfg(feature = "postgres")]
    async fn drop_with(&mut self, admin: &tokio_postgres::Client) -> MigrateResult<()> {
        admin
            .batch_execute(&self.drop_sql())
            .await
            .map_err(|e| pg::db_error(&format!("drop shadow database '{}'", self.db_name), &e))?;
        self.state = ShadowState::Dropped;
        self.applied_migrations.clear();
        Ok(())
    }

    /// Check if the shadow database is ready for introspection.
    ///
    /// The actual introspection should be done through a concrete `Introspector`
    /// implementation connected to this shadow database's URL.
    pub fn is_ready_for_introspection(&self) -> bool {
        self.state() == ShadowState::Ready
    }

    /// Get SQL to verify the shadow database schema matches expected structure.
    ///
    /// This can be used to validate migrations before applying to production.
    pub fn verify_schema_sql(&self, table_name: &str) -> String {
        format!(
            "SELECT column_name, data_type, is_nullable \
             FROM information_schema.columns \
             WHERE table_schema = 'public' AND table_name = '{}' \
             ORDER BY ordinal_position",
            table_name.replace('\'', "''")
        )
    }

    /// Reset the shadow database (drop and recreate), leaving it empty under
    /// the same name.
    ///
    /// Without the `postgres` feature this always returns
    /// [`MigrationError::ExecutionUnavailable`].
    pub async fn reset(&mut self) -> MigrateResult<()> {
        #[cfg(feature = "postgres")]
        {
            pg::validate_prefix(&self.config.prefix)?;
            pg::validate_name(&self.db_name)?;
            self.config.validate_base_url()?;
            let admin = pg::admin_client(&self.config).await?;
            self.drop_with(&admin).await?;
            self.create_with(&admin).await
        }
        #[cfg(not(feature = "postgres"))]
        {
            Err(MigrationError::execution_unavailable(format!(
                "cannot reset shadow database '{}': the `postgres` feature is not enabled",
                self.db_name
            )))
        }
    }

    /// Drop the shadow database (`DROP DATABASE IF EXISTS ... WITH (FORCE)`,
    /// so open connections are terminated). Dropping one that is already gone
    /// succeeds.
    ///
    /// Without the `postgres` feature this always returns
    /// [`MigrationError::ExecutionUnavailable`].
    pub async fn drop(&mut self) -> MigrateResult<()> {
        #[cfg(feature = "postgres")]
        {
            pg::validate_name(&self.db_name)?;
            self.config.validate_base_url()?;
            let admin = pg::admin_client(&self.config).await?;
            self.drop_with(&admin).await
        }
        #[cfg(not(feature = "postgres"))]
        {
            Err(MigrationError::execution_unavailable(format!(
                "cannot drop shadow database '{}': the `postgres` feature is not enabled",
                self.db_name
            )))
        }
    }
}

impl Drop for ShadowDatabase {
    /// With [`ShadowConfig::auto_cleanup`], drop a database that is still
    /// `Ready`. The `DROP DATABASE` runs on a new thread with its own
    /// runtime (so this works inside or outside a Tokio runtime, and cannot
    /// deadlock one), and this waits for it, for at most 10 seconds
    /// (connect plus drop) whatever `timeout_seconds` is. On failure or
    /// timeout a warning names the database, which may be left behind.
    // Without the `postgres` feature nothing follows the early return.
    #[cfg_attr(not(feature = "postgres"), allow(clippy::needless_return))]
    fn drop(&mut self) {
        if !self.config.auto_cleanup || self.state() != ShadowState::Ready {
            return;
        }
        #[cfg(feature = "postgres")]
        {
            let config = self.config.clone();
            let name = self.db_name.clone();
            let sql = self.drop_sql();
            let outcome = std::thread::spawn(move || -> MigrateResult<()> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(MigrationError::Io)?;
                let cleanup = async move {
                    pg::validate_name(&name)?;
                    config.validate_base_url()?;
                    let admin = pg::admin_client(&config).await?;
                    admin
                        .batch_execute(&sql)
                        .await
                        .map_err(|e| pg::db_error(&format!("drop shadow database '{name}'"), &e))
                };
                // Bounded on its own, not by `timeout_seconds`: Drop must
                // not hang on an unresponsive server.
                let outcome = runtime
                    .block_on(async { tokio::time::timeout(DROP_CLEANUP_TIMEOUT, cleanup).await });
                // Do not wait on a stuck blocking task (e.g. DNS) either.
                runtime.shutdown_timeout(std::time::Duration::from_millis(100));
                outcome.unwrap_or_else(|_| {
                    Err(MigrationError::ShadowDatabaseError(format!(
                        "auto-cleanup timed out after {}s; the database may be left behind",
                        DROP_CLEANUP_TIMEOUT.as_secs()
                    )))
                })
            })
            .join();
            let failure = match outcome {
                Ok(Ok(())) => {
                    self.state = ShadowState::Dropped;
                    None
                }
                Ok(Err(e)) => Some(e.to_string()),
                Err(_) => Some("cleanup thread panicked".to_string()),
            };
            if let Some(_reason) = failure {
                #[cfg(feature = "tracing")]
                tracing::warn!(
                    database = %self.db_name,
                    error = %_reason,
                    "could not confirm the shadow database was dropped; it may be left behind"
                );
            }
        }
    }
}

/// Quote a PostgreSQL identifier.
fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Postgres-backed lifecycle helpers.
#[cfg(feature = "postgres")]
mod pg {
    use std::time::Duration;

    use prax_postgres::PgConfig;

    use super::ShadowConfig;
    use crate::error::{MigrateResult, MigrationError};
    use crate::file::MigrationFile;
    use crate::retry::LockRetryPolicy;

    /// Longest identifier Postgres accepts (`NAMEDATALEN - 1`).
    const MAX_IDENT_BYTES: usize = 63;
    /// Room left for the generated `{timestamp:x}_{random:x}` suffix.
    const MAX_PREFIX_BYTES: usize = 40;

    fn is_safe(name: &str) -> bool {
        name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    }

    /// A shadow database name: non-empty, at most 63 bytes, ASCII letters,
    /// digits and `_` only.
    pub(super) fn validate_name(name: &str) -> MigrateResult<()> {
        if name.is_empty() || name.len() > MAX_IDENT_BYTES || !is_safe(name) {
            return Err(MigrationError::ShadowDatabaseError(format!(
                "invalid shadow database name {name:?}: expected 1-{MAX_IDENT_BYTES} ASCII letters, digits or '_'"
            )));
        }
        Ok(())
    }

    /// A shadow prefix: as for names, but non-empty and short enough to
    /// leave room for the generated suffix. An empty prefix would match
    /// every database on the server.
    pub(super) fn validate_prefix(prefix: &str) -> MigrateResult<()> {
        if prefix.is_empty() || prefix.len() > MAX_PREFIX_BYTES || !is_safe(prefix) {
            return Err(MigrationError::ShadowDatabaseError(format!(
                "invalid shadow database prefix {prefix:?}: expected 1-{MAX_PREFIX_BYTES} ASCII letters, digits or '_'"
            )));
        }
        Ok(())
    }

    /// Keep the server's message: the driver's own `Display` is often just
    /// "db error".
    pub(super) fn db_error(context: &str, e: &dyn std::error::Error) -> MigrationError {
        let mut message = format!("{context}: {e}");
        let mut source = e.source();
        while let Some(cause) = source {
            let text = cause.to_string();
            if !message.contains(&text) {
                message.push_str(": ");
                message.push_str(&text);
            }
            source = cause.source();
        }
        MigrationError::ShadowDatabaseError(message)
    }

    /// The connection settings for `url`: `shadow`'s connect timeout, and,
    /// unless `admin`, its statement timeout, if one is set. An admin
    /// session's `CREATE` and `DROP DATABASE` wait for a checkpoint, which
    /// takes seconds while other databases are created or dropped: the
    /// statement timeout bounds the migrations, not that wait.
    pub(super) fn connection_config(
        url: &str,
        shadow: &ShadowConfig,
        admin: bool,
    ) -> MigrateResult<PgConfig> {
        let mut config = PgConfig::from_url(url).map_err(|e| {
            MigrationError::ShadowDatabaseError(format!("invalid database url: {e}"))
        })?;
        if shadow.timeout_seconds > 0 {
            config.connect_timeout = Duration::from_secs(shadow.timeout_seconds);
        }
        // No statement timeout unless asked for, as in `PgMigrator::deploy`.
        config.statement_timeout = if admin {
            None
        } else {
            shadow
                .statement_timeout_seconds
                .filter(|seconds| *seconds > 0)
                .map(Duration::from_secs)
        };
        Ok(config)
    }

    /// Connect to `url` to run migrations ([`connection_config`]).
    pub(super) async fn connect_url(
        url: &str,
        shadow: &ShadowConfig,
    ) -> MigrateResult<tokio_postgres::Client> {
        connect_with(&connection_config(url, shadow, false)?).await
    }

    async fn connect_with(config: &PgConfig) -> MigrateResult<tokio_postgres::Client> {
        prax_postgres::connect_standalone(config)
            .await
            .map_err(|e| db_error("connect", &e))
    }

    /// Connection to the admin (maintenance) database from the base URL,
    /// without the statement timeout ([`connection_config`]).
    pub(super) async fn admin_client(
        config: &ShadowConfig,
    ) -> MigrateResult<tokio_postgres::Client> {
        config.validate_base_url()?;
        connect_with(&connection_config(&config.base_url, config, true)?).await
    }

    /// Run every step of `migration` on `client`, as `PgMigrator::deploy`
    /// runs it (see the module docs), resetting session state after each.
    pub(super) async fn apply_steps(
        client: &mut tokio_postgres::Client,
        migration: &MigrationFile,
        policy: &LockRetryPolicy,
    ) -> MigrateResult<()> {
        for step in &migration.steps {
            let Some(sql) = step.sql_batch() else {
                return Err(MigrationError::ShadowDatabaseError(format!(
                    "step '{}' is a Rust data step, which shadow databases cannot run; use migrator_builder() and register it",
                    step.name()
                )));
            };
            let context = format!("step '{}'", step.name());
            let outcome = run_step(client, &sql, step.transactional(), policy).await;
            // Like deploy, no step sees another step's session settings
            // (`SET search_path`, ...). A failed transaction has already
            // rolled back, so the reset can run.
            let reset = client.batch_execute("RESET ALL").await;
            outcome.map_err(|e| db_error(&context, &e))?;
            reset.map_err(|e| db_error("reset session after step", &e))?;
        }
        Ok(())
    }

    /// One step: in a transaction with `SET LOCAL lock_timeout`, or (not
    /// transactional) as one plain batch after a session `lock_timeout`.
    async fn run_step(
        client: &mut tokio_postgres::Client,
        sql: &str,
        transactional: bool,
        policy: &LockRetryPolicy,
    ) -> Result<(), tokio_postgres::Error> {
        if transactional {
            let tx = client.transaction().await?;
            tx.batch_execute(&policy.lock_timeout_sql()).await?;
            if !sql.is_empty() {
                tx.batch_execute(sql).await?;
            }
            tx.commit().await
        } else {
            client
                .batch_execute(&format!("SET lock_timeout = '{}ms'", policy.timeout_ms()))
                .await?;
            if sql.is_empty() {
                return Ok(());
            }
            client.batch_execute(sql).await
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn names_and_prefixes_are_validated() {
            assert!(validate_name("_prax_shadow_18c_1f").is_ok());
            for bad in ["", "a\"b", "a b", "a;DROP", "é", &"a".repeat(64)] {
                assert!(validate_name(bad).is_err(), "{bad:?}");
            }
            assert!(validate_prefix("_prax_shadow_").is_ok());
            for bad in ["", "x\"", "a%", &"a".repeat(41)] {
                assert!(validate_prefix(bad).is_err(), "{bad:?}");
            }
        }
    }
}

/// Manager for shadow database operations.
#[derive(Debug)]
pub struct ShadowDatabaseManager {
    config: ShadowConfig,
    active_shadows: Vec<String>,
    /// Per shadow handed out by `create_shadow`: its name and the flag
    /// `cleanup_all` sets when it drops that database.
    handles: Vec<(String, Arc<AtomicBool>)>,
}

impl ShadowDatabaseManager {
    /// Create a new shadow database manager.
    pub fn new(config: ShadowConfig) -> Self {
        Self {
            config,
            active_shadows: Vec::new(),
            handles: Vec::new(),
        }
    }

    /// Create a new shadow database. When [`cleanup_all`](Self::cleanup_all)
    /// drops it, the returned value's state becomes `Dropped`.
    pub fn create_shadow(&mut self) -> ShadowDatabase {
        let shadow = ShadowDatabase::new(self.config.clone());
        self.active_shadows.push(shadow.name().to_string());
        self.handles.push((
            shadow.name().to_string(),
            Arc::clone(&shadow.dropped_by_manager),
        ));
        shadow
    }

    /// Drop every database on the server whose name has the shape of a
    /// generated shadow name: this config's prefix, then `{hex}_{hex}` (see
    /// [`is_shadow_database`](Self::is_shadow_database)).
    ///
    /// The prefix is validated and compared literally, never as a `LIKE`
    /// pattern; the admin database and template databases are never dropped.
    /// Databases the manager did not create but that carry the prefix and
    /// shape (left over from a crashed run) are dropped too; one with the
    /// prefix but another shape (`app_production` for prefix `app`) is not.
    ///
    /// A [`ShadowDatabase`] from this manager's
    /// [`create_shadow`](Self::create_shadow) reports `Dropped` afterwards.
    /// One created any other way (`ShadowDatabase::new`) is not told: its
    /// [`state`](ShadowDatabase::state) stays `Ready` although the database
    /// is gone.
    ///
    /// Without the `postgres` feature this always returns
    /// [`MigrationError::ExecutionUnavailable`].
    pub async fn cleanup_all(&mut self) -> MigrateResult<()> {
        #[cfg(feature = "postgres")]
        {
            pg::validate_prefix(&self.config.prefix)?;
            self.config.validate_base_url()?;
            let admin = pg::admin_client(&self.config).await?;
            let rows = admin
                .query(
                    "SELECT datname FROM pg_database \
                     WHERE left(datname, length($1::text)) = $1::text \
                       AND NOT datistemplate \
                       AND datname <> current_database()",
                    &[&self.config.prefix],
                )
                .await
                .map_err(|e| pg::db_error("list shadow databases", &e))?;
            let mut first_error = None;
            for row in rows {
                let name: String = row.get(0);
                // Only generated shadow names (prefix plus `{hex}_{hex}`),
                // and never a name that fails validation.
                if !self.is_shadow_database(&name) || pg::validate_name(&name).is_err() {
                    continue;
                }
                let sql = format!(
                    "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                    quote_identifier(&name)
                );
                match admin.batch_execute(&sql).await {
                    Ok(()) => {
                        self.active_shadows.retain(|n| n != &name);
                        for (handle_name, dropped) in &self.handles {
                            if handle_name == &name {
                                dropped.store(true, Ordering::SeqCst);
                            }
                        }
                        self.handles.retain(|(n, _)| n != &name);
                    }
                    Err(e) => {
                        first_error.get_or_insert_with(|| {
                            pg::db_error(&format!("drop shadow database '{name}'"), &e)
                        });
                    }
                }
            }
            match first_error {
                Some(e) => Err(e),
                None => {
                    self.active_shadows.clear();
                    Ok(())
                }
            }
        }
        #[cfg(not(feature = "postgres"))]
        {
            Err(MigrationError::execution_unavailable(
                "cannot clean up shadow databases: the `postgres` feature is not enabled",
            ))
        }
    }

    /// Get list of active shadow database names.
    pub fn active_shadows(&self) -> &[String] {
        &self.active_shadows
    }

    /// Whether `name` has the exact shape of a name
    /// [`ShadowConfig::generate_name`] produces: the prefix, 11 lowercase
    /// hex digits, `_`, and 8 lowercase hex digits.
    ///
    /// The prefix alone is not enough, so a prefix such as `app` never
    /// matches a database such as `app_production`.
    pub fn is_shadow_database(&self, name: &str) -> bool {
        let Some(rest) = name.strip_prefix(&self.config.prefix) else {
            return false;
        };
        let is_hex = |s: &str, len: usize| {
            s.len() == len
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        match rest.split_once('_') {
            Some((timestamp, random)) => {
                is_hex(timestamp, SHADOW_TIMESTAMP_HEX_DIGITS)
                    && is_hex(random, SHADOW_RANDOM_HEX_DIGITS)
            }
            None => false,
        }
    }
}

/// Result of comparing schemas using a shadow database.
#[derive(Debug)]
pub struct ShadowDiffResult {
    /// The desired schema (from Prax schema files).
    pub desired: prax_schema::Schema,
    /// The actual schema (from shadow database after migrations).
    pub actual: prax_schema::Schema,
    /// Drift detected between schemas.
    pub drift: SchemaDrift,
}

/// Detected drift between desired and actual schema.
#[derive(Debug, Default)]
pub struct SchemaDrift {
    /// Models in desired but not in actual.
    pub missing_models: Vec<String>,
    /// Models in actual but not in desired.
    pub extra_models: Vec<String>,
    /// Fields that differ between schemas.
    pub field_differences: Vec<FieldDrift>,
    /// Index differences.
    pub index_differences: Vec<IndexDrift>,
    /// CHECK constraint differences.
    pub check_differences: Vec<CheckDrift>,
}

impl SchemaDrift {
    /// Check if there's any drift.
    pub fn has_drift(&self) -> bool {
        !self.missing_models.is_empty()
            || !self.extra_models.is_empty()
            || !self.field_differences.is_empty()
            || !self.index_differences.is_empty()
            || !self.check_differences.is_empty()
    }

    /// Get a summary of the drift.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();

        if !self.missing_models.is_empty() {
            parts.push(format!("{} missing models", self.missing_models.len()));
        }
        if !self.extra_models.is_empty() {
            parts.push(format!("{} extra models", self.extra_models.len()));
        }
        if !self.field_differences.is_empty() {
            parts.push(format!(
                "{} field differences",
                self.field_differences.len()
            ));
        }
        if !self.index_differences.is_empty() {
            parts.push(format!(
                "{} index differences",
                self.index_differences.len()
            ));
        }
        if !self.check_differences.is_empty() {
            parts.push(format!(
                "{} check constraint differences",
                self.check_differences.len()
            ));
        }

        if parts.is_empty() {
            "No drift detected".to_string()
        } else {
            parts.join(", ")
        }
    }
}

/// A detected difference in a field.
#[derive(Debug)]
pub struct FieldDrift {
    /// Model name.
    pub model: String,
    /// Field name.
    pub field: String,
    /// Description of the difference.
    pub description: String,
}

/// A detected difference in an index.
#[derive(Debug)]
pub struct IndexDrift {
    /// Model name.
    pub model: String,
    /// Index name.
    pub index: String,
    /// Description of the difference.
    pub description: String,
}

/// A detected difference in a CHECK constraint.
#[derive(Debug)]
pub struct CheckDrift {
    /// Model name.
    pub model: String,
    /// Constraint name.
    pub check: String,
    /// Description of the difference.
    pub description: String,
}

/// A normalized signature for a model-level `@@index` or `@@unique` attribute,
/// used to compare indexes across schemas.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct IndexSignature {
    /// Index name (custom via `map`/`name` arg, or generated).
    name: String,
    /// Whether this is a unique index.
    unique: bool,
    /// Indexed column names in order (`@map`-resolved, matching the differ).
    fields: Vec<String>,
    /// How each column sorts.
    orders: Vec<prax_schema::ast::IndexOrder>,
}

/// A key of an index as drift compares it.
fn signature_key(key: &IndexKey, model: &prax_schema::Model, schema: &Schema) -> String {
    match key {
        IndexKey::Field(field) => crate::diff::index_column_name(model, &field.name),
        IndexKey::Expr(expr) => {
            match crate::diff::index_expression(expr, model, schema, &Default::default()) {
                Ok((sql, _)) => format!("({sql})"),
                Err(_) => format!("({expr})"),
            }
        }
    }
}

/// Extract normalized index signatures from a model's `@@index`/`@@unique`
/// attributes, in declaration order.
///
/// Field references are resolved to column names through each field's `@map`
/// attribute via [`crate::diff::index_column_name`] — the same mapping the
/// differ's `extract_index_diffs` uses — so a `@map`-renamed indexed field
/// yields the same fallback index name on both paths.
fn model_index_signatures(model: &prax_schema::Model, schema: &Schema) -> Vec<IndexSignature> {
    model
        .attributes
        .iter()
        .filter(|a| a.is("index") || a.is("unique"))
        // An index a schema cannot declare (introspection's `unmanaged:
        // true`) is not compared.
        .filter(|a| {
            !matches!(
                a.get_arg("unmanaged"),
                Some(prax_schema::ast::AttributeValue::Boolean(true))
            )
        })
        .filter_map(|attr| {
            let keys = attr.index_key_list()?.index_keys()?;

            let columns: Vec<String> = keys
                .iter()
                .map(|key| signature_key(key, model, schema))
                .collect();

            let custom_name = attr
                .get_arg("map")
                .or_else(|| attr.get_arg("name"))
                .and_then(|v| v.as_string());

            let unique = attr.is("unique");
            let name = custom_name.map(|s| s.to_string()).unwrap_or_else(|| {
                let prefix = if unique { "uq" } else { "idx" };
                let keys = crate::diff::index_key_names(model, &keys);
                format!("{}_{}_{}", prefix, model.table_name(), keys)
            });

            Some(IndexSignature {
                name,
                unique,
                fields: columns,
                orders: keys
                    .iter()
                    .map(|key| match key {
                        IndexKey::Field(field) => field.order().normalized(),
                        IndexKey::Expr(_) => prax_schema::ast::IndexOrder::default(),
                    })
                    .collect(),
            })
        })
        // Declaration order, each signature once.
        .fold(Vec::new(), |mut signatures, signature| {
            if !signatures.contains(&signature) {
                signatures.push(signature);
            }
            signatures
        })
}

/// The differences between two models' CHECK constraints, each model given
/// with its schema: conditions compare by meaning, and one the database has
/// that no schema can declare is not compared.
fn check_drift(
    desired: (&prax_schema::Model, &prax_schema::Schema),
    actual: (&prax_schema::Model, &prax_schema::Schema),
) -> Vec<CheckDrift> {
    let drift = |check: &str, description: String| CheckDrift {
        model: desired.0.name().to_string(),
        check: check.to_string(),
        description,
    };
    let compared = declared_checks(actual.0, actual.1, &Unread::default()).and_then(|found| {
        let unread = Unread {
            checks: found.unmanaged.clone(),
            canonical: None,
        };
        let wanted = declared_checks(desired.0, desired.1, &unread)?;
        Ok((wanted, found))
    });
    let (wanted, found) = match compared {
        Ok(both) => both,
        Err(e) => return vec![drift("", e.to_string())],
    };
    let mut differences = Vec::new();
    for check in &wanted.checks {
        if found.unmanaged.contains_key(&check.name) {
            continue;
        }
        match found.checks.iter().find(|c| c.name == check.name) {
            None => {
                let mut description = "Check constraint missing in actual schema".to_string();
                if !found.unmanaged.is_empty() {
                    let mut unread: Vec<&str> =
                        found.unmanaged.keys().map(String::as_str).collect();
                    unread.sort_unstable();
                    description.push_str(&format!(
                        ", unless it is one that cannot be read: {}",
                        unread.join(", ")
                    ));
                }
                differences.push(drift(&check.name, description));
            }
            Some(other) if normalized(&other.condition) != normalized(&check.condition) => {
                differences.push(drift(
                    &check.name,
                    "Condition differs in actual schema".to_string(),
                ));
            }
            Some(_) => {}
        }
    }
    for check in &found.checks {
        if !wanted.checks.iter().any(|c| c.name == check.name) {
            differences.push(drift(
                &check.name,
                "Extra check constraint in actual schema".to_string(),
            ));
        }
    }
    differences
}

/// Compare two schemas and detect drift.
///
/// Compares model presence, field presence/types/modifiers, field defaults
/// and unique constraints, model-level `@@index`/`@@unique` attributes (not
/// their `where:`), and `@@check` constraints.
pub fn detect_drift(desired: &prax_schema::Schema, actual: &prax_schema::Schema) -> SchemaDrift {
    // Missing and extra models, in each schema's order (the report is the
    // same on every run).
    let mut drift = SchemaDrift {
        missing_models: desired
            .models
            .keys()
            .filter(|name| !actual.models.contains_key(name.as_str()))
            .map(|name| name.to_string())
            .collect(),
        extra_models: actual
            .models
            .keys()
            .filter(|name| !desired.models.contains_key(name.as_str()))
            .map(|name| name.to_string())
            .collect(),
        ..SchemaDrift::default()
    };

    // Compare fields in common models
    for (model_name, desired_model) in &desired.models {
        let model_name_str = model_name.as_str();
        if let Some(actual_model) = actual.models.get(model_name_str) {
            // Missing fields in the desired model's order, extra ones in
            // the actual model's.
            for field_name in desired_model
                .fields
                .keys()
                .filter(|f| !actual_model.fields.contains_key(f.as_str()))
            {
                drift.field_differences.push(FieldDrift {
                    model: model_name_str.to_string(),
                    field: field_name.to_string(),
                    description: "Field missing in actual schema".to_string(),
                });
            }

            for field_name in actual_model
                .fields
                .keys()
                .filter(|f| !desired_model.fields.contains_key(f.as_str()))
            {
                drift.field_differences.push(FieldDrift {
                    model: model_name_str.to_string(),
                    field: field_name.to_string(),
                    description: "Extra field in actual schema".to_string(),
                });
            }

            // Check for type/modifier differences in common fields
            for (field_name, desired_field) in &desired_model.fields {
                let Some(actual_field) = actual_model.fields.get(field_name.as_str()) else {
                    continue;
                };

                if desired_field.field_type != actual_field.field_type {
                    drift.field_differences.push(FieldDrift {
                        model: model_name_str.to_string(),
                        field: field_name.to_string(),
                        description: format!(
                            "Type mismatch: expected {:?}, got {:?}",
                            desired_field.field_type, actual_field.field_type
                        ),
                    });
                }
                if desired_field.modifier != actual_field.modifier {
                    drift.field_differences.push(FieldDrift {
                        model: model_name_str.to_string(),
                        field: field_name.to_string(),
                        description: format!(
                            "Modifier mismatch: expected {:?}, got {:?}",
                            desired_field.modifier, actual_field.modifier
                        ),
                    });
                }

                // Compare default values and unique constraints
                let desired_default = desired_field
                    .get_attribute("default")
                    .and_then(|a| a.first_arg());
                let actual_default = actual_field
                    .get_attribute("default")
                    .and_then(|a| a.first_arg());
                if desired_default != actual_default {
                    drift.field_differences.push(FieldDrift {
                        model: model_name_str.to_string(),
                        field: field_name.to_string(),
                        description: format!(
                            "Default mismatch: expected {:?}, got {:?}",
                            desired_default, actual_default
                        ),
                    });
                }

                if desired_field.is_unique() != actual_field.is_unique() {
                    drift.field_differences.push(FieldDrift {
                        model: model_name_str.to_string(),
                        field: field_name.to_string(),
                        description: format!(
                            "Unique constraint mismatch: expected {}, got {}",
                            desired_field.is_unique(),
                            actual_field.is_unique()
                        ),
                    });
                }
            }

            // Compare model-level @@index / @@unique attributes
            let desired_indexes = model_index_signatures(desired_model, desired);
            let actual_indexes = model_index_signatures(actual_model, actual);

            for sig in desired_indexes
                .iter()
                .filter(|s| !actual_indexes.contains(s))
            {
                drift.index_differences.push(IndexDrift {
                    model: model_name_str.to_string(),
                    index: sig.name.clone(),
                    description: "Index missing in actual schema".to_string(),
                });
            }

            for sig in actual_indexes
                .iter()
                .filter(|s| !desired_indexes.contains(s))
            {
                drift.index_differences.push(IndexDrift {
                    model: model_name_str.to_string(),
                    index: sig.name.clone(),
                    description: "Extra index in actual schema".to_string(),
                });
            }

            drift.check_differences.extend(check_drift(
                (desired_model, desired),
                (actual_model, actual),
            ));
        }
    }

    drift
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drift is reported in schema order (models, then each model's fields
    /// and indexes as declared), the same on every run.
    #[test]
    fn detect_drift_reports_in_schema_order() {
        let models = |names: &[&str]| {
            names
                .iter()
                .map(|n| format!("model {n} {{\n  id Int @id\n}}\n"))
                .collect::<String>()
        };
        let fields = |names: &[&str]| {
            names
                .iter()
                .map(|n| format!("  {n} Int\n"))
                .collect::<String>()
        };
        let indexes = |names: &[&str]| {
            names
                .iter()
                .map(|n| format!("  @@index([id], map: \"{n}\")\n"))
                .collect::<String>()
        };
        let desired = prax_schema::parse_schema(&format!(
            "{}model Common {{\n  id Int @id\n{}{}}}\n",
            models(&["M5", "M1", "M4", "M2", "M3", "M8", "M6", "M7"]),
            fields(&["f5", "f1", "f4", "f2", "f3", "f8", "f6", "f7"]),
            indexes(&["i5", "i1", "i4", "i2", "i3", "i8", "i6", "i7"]),
        ))
        .unwrap();
        let actual = prax_schema::parse_schema(&format!(
            "{}model Common {{\n  id Int @id\n{}{}}}\n",
            models(&["X3", "X1", "X2", "X8", "X5", "X7", "X4", "X6"]),
            fields(&["g3", "g1", "g2", "g8", "g5", "g7", "g4", "g6"]),
            indexes(&["j3", "j1", "j2", "j8", "j5", "j7", "j4", "j6"]),
        ))
        .unwrap();
        for _ in 0..5 {
            let drift = detect_drift(&desired, &actual);
            assert_eq!(
                drift.missing_models,
                ["M5", "M1", "M4", "M2", "M3", "M8", "M6", "M7"]
            );
            assert_eq!(
                drift.extra_models,
                ["X3", "X1", "X2", "X8", "X5", "X7", "X4", "X6"]
            );
            let fields: Vec<&str> = drift
                .field_differences
                .iter()
                .map(|f| f.field.as_str())
                .collect();
            assert_eq!(
                fields,
                [
                    "f5", "f1", "f4", "f2", "f3", "f8", "f6", "f7", "g3", "g1", "g2", "g8", "g5",
                    "g7", "g4", "g6"
                ]
            );
            let indexes: Vec<&str> = drift
                .index_differences
                .iter()
                .map(|i| i.index.as_str())
                .collect();
            assert_eq!(
                indexes,
                [
                    "i5", "i1", "i4", "i2", "i3", "i8", "i6", "i7", "j3", "j1", "j2", "j8", "j5",
                    "j7", "j4", "j6"
                ]
            );
        }
    }

    #[test]
    fn test_shadow_config_default() {
        let config = ShadowConfig::default();
        assert_eq!(config.prefix, "_prax_shadow_");
        assert!(config.auto_cleanup);
        assert_eq!(config.timeout_seconds, 300);
        assert_eq!(config.statement_timeout_seconds, None);
    }

    #[test]
    fn test_shadow_config_statement_timeout() {
        let config = ShadowConfig::new("postgresql://localhost").with_statement_timeout(30);
        assert_eq!(config.statement_timeout_seconds, Some(30));
        assert_eq!(config.timeout_seconds, 300);
    }

    /// The statement timeout bounds the migrations a shadow runs, not its
    /// admin statements: `CREATE` and `DROP DATABASE` wait for checkpoints,
    /// which take seconds while other databases are created or dropped,
    /// and must not fail for it. The connect timeout applies to both.
    #[cfg(feature = "postgres")]
    #[test]
    fn statement_timeout_applies_to_migration_connections_only() {
        let config = ShadowConfig::new("postgres://u:p@localhost/postgres")
            .with_timeout(7)
            .with_statement_timeout(1);
        let url = "postgres://u:p@localhost/shadow";
        let migration = pg::connection_config(url, &config, false).unwrap();
        assert_eq!(
            migration.statement_timeout,
            Some(std::time::Duration::from_secs(1))
        );
        assert_eq!(migration.connect_timeout, std::time::Duration::from_secs(7));
        let admin = pg::connection_config(url, &config, true).unwrap();
        assert_eq!(admin.statement_timeout, None);
        assert_eq!(admin.connect_timeout, std::time::Duration::from_secs(7));
    }

    /// Auto-cleanup on drop is bounded by its own short timeout, not
    /// `timeout_seconds`: a server that never answers does not hold `Drop`.
    #[cfg(feature = "postgres")]
    #[test]
    fn auto_cleanup_on_drop_is_bounded() {
        // Accepts TCP connections (the kernel completes the handshake) but
        // never answers the startup message.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let mut shadow = ShadowDatabase::new(ShadowConfig::new(format!(
            "postgres://prax:prax@127.0.0.1:{port}/postgres"
        )));
        assert_eq!(shadow.config.timeout_seconds, 300);
        shadow.state = ShadowState::Ready;

        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(shadow);
            let _ = done.send(());
        });
        let waited =
            finished.recv_timeout(DROP_CLEANUP_TIMEOUT + std::time::Duration::from_secs(5));
        assert!(
            waited.is_ok(),
            "Drop must give up after DROP_CLEANUP_TIMEOUT"
        );
        drop(silent);
    }

    #[test]
    fn test_shadow_config_builder() {
        let config = ShadowConfig::new("postgresql://localhost")
            .with_prefix("_test_shadow_")
            .no_auto_cleanup()
            .with_timeout(60);

        assert_eq!(config.base_url, "postgresql://localhost");
        assert_eq!(config.prefix, "_test_shadow_");
        assert!(!config.auto_cleanup);
        assert_eq!(config.timeout_seconds, 60);
    }

    #[test]
    fn test_generate_name() {
        let config = ShadowConfig::default();
        let name1 = config.generate_name();
        let name2 = config.generate_name();

        assert!(name1.starts_with("_prax_shadow_"));
        assert!(name2.starts_with("_prax_shadow_"));
        // Names should be unique
        assert_ne!(name1, name2);
    }

    #[test]
    fn test_shadow_url() {
        let config = ShadowConfig::new("postgresql://user:pass@localhost:5432/original");
        let url = config.shadow_url("shadow_db");
        assert_eq!(url, "postgresql://user:pass@localhost:5432/shadow_db");
    }

    #[test]
    fn test_shadow_database_new() {
        let config = ShadowConfig::new("postgresql://localhost");
        let shadow = ShadowDatabase::new(config);

        assert!(shadow.name().starts_with("_prax_shadow_"));
        assert_eq!(shadow.state(), ShadowState::NotCreated);
        assert!(shadow.applied_migrations().is_empty());
    }

    #[cfg(not(feature = "postgres"))]
    #[tokio::test]
    async fn test_shadow_database_lifecycle() {
        let config = ShadowConfig::new("postgresql://localhost");
        let mut shadow = ShadowDatabase::new(config);

        // Lifecycle operations are not implemented without a query executor
        // and must return an error instead of reporting success.
        let err = shadow.create().await.unwrap_err();
        assert!(matches!(err, MigrationError::ExecutionUnavailable(_)));
        assert_eq!(shadow.state(), ShadowState::NotCreated);

        let migration = MigrationFile {
            path: std::path::PathBuf::new(),
            id: "20240101000000_test".to_string(),
            name: "test".to_string(),
            up_sql: String::new(),
            down_sql: String::new(),
            checksum: String::new(),
            steps: Vec::new(),
            baseline: false,
            snapshot: None,
            has_manifest: false,
        };
        let err = shadow.apply_migration(&migration).await.unwrap_err();
        assert!(matches!(err, MigrationError::ExecutionUnavailable(_)));
        assert!(shadow.applied_migrations().is_empty());

        let err = shadow.drop().await.unwrap_err();
        assert!(matches!(err, MigrationError::ExecutionUnavailable(_)));
        assert_eq!(shadow.state(), ShadowState::NotCreated);

        let mut manager = ShadowDatabaseManager::new(ShadowConfig::new("postgresql://localhost"));
        let _shadow = manager.create_shadow();
        let err = manager.cleanup_all().await.unwrap_err();
        assert!(matches!(err, MigrationError::ExecutionUnavailable(_)));
        assert_eq!(manager.active_shadows().len(), 1);
    }

    #[tokio::test]
    async fn key_value_base_is_refused() {
        let config = ShadowConfig::new("host=localhost dbname=app user=me");
        let err = config.validate_base_url().unwrap_err();
        assert!(
            matches!(&err, MigrationError::ShadowDatabaseError(m) if m.contains("key=value")),
            "{err:?}"
        );
        assert!(
            ShadowConfig::new("postgres://me@localhost/app")
                .validate_base_url()
                .is_ok()
        );
        #[cfg(feature = "postgres")]
        {
            let mut shadow = ShadowDatabase::new(config.clone());
            let err = shadow.create().await.unwrap_err();
            assert!(
                matches!(&err, MigrationError::ShadowDatabaseError(m) if m.contains("key=value")),
                "{err:?}"
            );
            assert_eq!(shadow.state(), ShadowState::NotCreated);
            let err = ShadowDatabaseManager::new(config)
                .cleanup_all()
                .await
                .unwrap_err();
            assert!(
                matches!(&err, MigrationError::ShadowDatabaseError(m) if m.contains("key=value")),
                "{err:?}"
            );
        }
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn unsafe_prefix_is_refused_before_connecting() {
        // An empty prefix would make `cleanup_all` match every database.
        for prefix in ["", "x\"; DROP DATABASE y; --", "a%"] {
            let config = ShadowConfig::new("postgresql://localhost/admin").with_prefix(prefix);
            let mut shadow = ShadowDatabase::new(config.clone());
            let err = shadow.create().await.unwrap_err();
            assert!(matches!(err, MigrationError::ShadowDatabaseError(m) if m.contains("prefix")));
            assert_eq!(shadow.state(), ShadowState::NotCreated);

            let mut manager = ShadowDatabaseManager::new(config);
            let err = manager.cleanup_all().await.unwrap_err();
            assert!(matches!(err, MigrationError::ShadowDatabaseError(m) if m.contains("prefix")));
        }
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn apply_requires_a_created_shadow() {
        let mut shadow = ShadowDatabase::new(ShadowConfig::new("postgresql://localhost/admin"));
        let migration = MigrationFile::new(
            "20240101000000_test",
            "test",
            crate::sql::MigrationSql {
                up: "SELECT 1".to_string(),
                down: String::new(),
                warnings: Vec::new(),
                irreversible: Vec::new(),
            },
        );
        let err = shadow.apply_migration(&migration).await.unwrap_err();
        assert!(matches!(err, MigrationError::ShadowDatabaseError(_)));
    }

    #[test]
    fn test_shadow_url_keeps_query_and_handles_missing_database() {
        let config = ShadowConfig::new("postgres://u:p@h:5432/admin?sslmode=require");
        assert_eq!(
            config.shadow_url("s"),
            "postgres://u:p@h:5432/s?sslmode=require"
        );
        let config = ShadowConfig::new("postgresql://localhost");
        assert_eq!(config.shadow_url("s"), "postgresql://localhost/s");
    }

    #[test]
    fn test_create_sql() {
        let config = ShadowConfig::new("postgresql://localhost");
        let shadow = ShadowDatabase::new(config);
        let sql = shadow.create_sql();

        assert!(sql.starts_with("CREATE DATABASE"));
        assert!(sql.contains(&shadow.name().to_string()));
    }

    #[test]
    fn test_drop_sql() {
        let config = ShadowConfig::new("postgresql://localhost");
        let shadow = ShadowDatabase::new(config);
        let sql = shadow.drop_sql();

        assert!(sql.starts_with("DROP DATABASE IF EXISTS"));
        assert!(sql.ends_with("WITH (FORCE)"));
        assert!(sql.contains(&shadow.name().to_string()));
    }

    #[test]
    fn test_shadow_manager() {
        let config = ShadowConfig::new("postgresql://localhost");
        let mut manager = ShadowDatabaseManager::new(config);

        let shadow1 = manager.create_shadow();
        let shadow2 = manager.create_shadow();

        assert_eq!(manager.active_shadows().len(), 2);
        assert!(manager.is_shadow_database(shadow1.name()));
        assert!(manager.is_shadow_database(shadow2.name()));
        assert!(!manager.is_shadow_database("regular_db"));
    }

    #[test]
    fn shadow_names_need_the_generated_shape() {
        let config = ShadowConfig::new("postgresql://localhost").with_prefix("app");
        let generated = config.generate_name();
        let manager = ShadowDatabaseManager::new(config);
        assert!(manager.is_shadow_database(&generated), "{generated}");
        assert!(manager.is_shadow_database("app19b2c3d4e5f_a1b2c3d4"));
        // The prefix alone is not enough.
        for lookalike in [
            "app",
            "app_production",
            "appproduction",
            "app19b2c3d4e5f",
            "app19b2c3d4e5f_",
            "app_19b2c3d4e5f_a1",
            "app19b2c3d4e5f_a1_b2",
            "app19B2C3_a1",
            "app19b2c3_a1x",
            "xapp19b2c3_a1",
            "app19b2c3d4e5f_a1b2c3",
            "app19b2c3d4e5_a1b2c3d4",
            "app19b2c3d4e5f0_a1b2c3d4",
        ] {
            assert!(!manager.is_shadow_database(lookalike), "{lookalike}");
        }
    }

    #[test]
    fn shadow_names_reject_hex_lookalikes_under_an_underscore_prefix() {
        let config = ShadowConfig::new("postgresql://localhost").with_prefix("app_");
        let generated = config.generate_name();
        let manager = ShadowDatabaseManager::new(config);
        assert!(manager.is_shadow_database(&generated), "{generated}");
        for lookalike in ["app_dead_beef", "app_cafe_1", "app_beef_cafe", "app_0_0"] {
            assert!(!manager.is_shadow_database(lookalike), "{lookalike}");
        }
    }

    #[test]
    fn test_schema_drift_empty() {
        let drift = SchemaDrift::default();
        assert!(!drift.has_drift());
        assert_eq!(drift.summary(), "No drift detected");
    }

    #[test]
    fn test_schema_drift_with_differences() {
        let drift = SchemaDrift {
            missing_models: vec!["User".to_string()],
            extra_models: vec!["OldTable".to_string()],
            field_differences: vec![FieldDrift {
                model: "Post".to_string(),
                field: "title".to_string(),
                description: "Type mismatch".to_string(),
            }],
            index_differences: Vec::new(),
            check_differences: Vec::new(),
        };

        assert!(drift.has_drift());
        let summary = drift.summary();
        assert!(summary.contains("1 missing models"));
        assert!(summary.contains("1 extra models"));
        assert!(summary.contains("1 field differences"));
    }

    /// CHECK constraints compare by name and meaning; one the database has
    /// that no schema can declare is not compared.
    #[test]
    fn detect_drift_compares_check_constraints() {
        let schema = |checks: &str| {
            prax_schema::parse_schema(&format!("model T {{\n  id Int @id\n  a Int\n{checks}}}\n"))
                .unwrap()
        };
        let desired = schema(
            "  @@check(a in [1], map: \"same\")\n  @@check(a > 0)\n  \
             @@check(a > 1, map: \"changed\")\n  @@check(a > 2, map: \"missing\")\n  \
             @@check(a > 3, map: \"unreadable\")\n",
        );
        let actual = schema(
            "  @@check(a = 1, map: \"same\")\n  @@check(a > 0, map: \"T_a_check\")\n  \
             @@check(a > 9, map: \"changed\")\n  @@check(a > 4, map: \"extra\")\n",
        );
        let mut actual = actual;
        let info = crate::checks::CheckInfo {
            name: "unreadable".to_string(),
            expression: "((a % 2) = 0)".to_string(),
        };
        let attribute = crate::checks::unmanaged_check_attribute(&info);
        actual.models[0].attributes.push(attribute);

        let drift = detect_drift(&desired, &actual);
        let found: Vec<(&str, &str)> = drift
            .check_differences
            .iter()
            .map(|c| (c.check.as_str(), c.description.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("changed", "Condition differs in actual schema"),
                (
                    "missing",
                    "Check constraint missing in actual schema, unless it is one that cannot be \
                     read: unreadable"
                ),
                ("extra", "Extra check constraint in actual schema"),
            ]
        );
        assert!(drift.has_drift());
        assert_eq!(drift.summary(), "3 check constraint differences");
        assert!(!detect_drift(&desired, &desired).has_drift());
    }

    #[test]
    fn test_detect_drift_no_drift() {
        let schema = prax_schema::Schema::new();
        let drift = detect_drift(&schema, &schema);
        assert!(!drift.has_drift());
    }

    #[test]
    fn test_detect_drift_indexes() {
        let desired = prax_schema::parse_schema(
            r#"
            model User {
                id    Int    @id
                email String
                name  String

                @@index([email])
                @@index([email, name], map: "idx_user_email_name")
            }
        "#,
        )
        .expect("desired schema should parse");
        let actual = prax_schema::parse_schema(
            r#"
            model User {
                id    Int    @id
                email String
                name  String

                @@index([email])
            }
        "#,
        )
        .expect("actual schema should parse");

        let drift = detect_drift(&desired, &actual);

        assert!(drift.has_drift());
        assert_eq!(drift.index_differences.len(), 1);
        assert_eq!(drift.index_differences[0].model, "User");
        assert_eq!(drift.index_differences[0].index, "idx_user_email_name");
        assert!(drift.summary().contains("1 index differences"));
    }

    #[test]
    fn test_quote_identifier() {
        assert_eq!(quote_identifier("table"), "\"table\"");
        assert_eq!(quote_identifier("has\"quote"), "\"has\"\"quote\"");
    }

    #[test]
    fn test_index_signature_uses_mapped_column_names() {
        // A @map-renamed indexed field must generate the same fallback index
        // name the differ's extract_index_diffs produces (column names, not
        // raw field names).
        let schema = prax_schema::parse_schema(
            r#"
            model User {
                id    Int    @id
                email String @map("email_address")

                @@index([email])
            }
        "#,
        )
        .expect("schema should parse");

        let model = schema.models.get("User").expect("User model");
        let sigs = model_index_signatures(model, &schema);

        assert_eq!(sigs.len(), 1);
        let sig = sigs.first().unwrap();
        assert_eq!(sig.name, "idx_User_email_address");
        assert_eq!(sig.fields, vec!["email_address".to_string()]);
    }

    #[test]
    fn test_detect_drift_mapped_field_index_matches_plain_column_field() {
        // Desired schema renames the field via @map; the actual schema (e.g.
        // introspected) already names the field by its column. Both resolve
        // to the same index signature, so no index drift is reported.
        let desired = prax_schema::parse_schema(
            r#"
            model User {
                id    Int    @id
                email String @map("email_address")

                @@index([email])
            }
        "#,
        )
        .expect("desired schema should parse");
        let actual = prax_schema::parse_schema(
            r#"
            model User {
                id            Int    @id
                email_address String

                @@index([email_address])
            }
        "#,
        )
        .expect("actual schema should parse");

        let drift = detect_drift(&desired, &actual);

        assert!(
            drift.index_differences.is_empty(),
            "unexpected index drift: {:?}",
            drift
                .index_differences
                .iter()
                .map(|d| (&d.index, &d.description))
                .collect::<Vec<_>>()
        );
    }
}
