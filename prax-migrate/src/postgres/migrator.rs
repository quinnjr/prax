//! [`PgMigrator`]: deploy, inspect and resolve migrations on PostgreSQL.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use prax_postgres::{PgConfig, PgEngine, PgPoolBuilder, PgRecycling};

use crate::adopt::AdoptionConfig;
use crate::engine::{
    MigrationConfig, MigrationEngine, MigrationResult, MigrationStatus, ambiguous_id_error,
    check_rename_ambiguity, file_for_input, files_for_id, refuse_rollback_of_unrun,
};
use crate::error::{MigrateResult, MigrationError};
use crate::event::{EventData, EventType, MigrationEvent};
use crate::event_store::MigrationEventStore;
use crate::file::normalize_migration_id;
use crate::file::{MigrationFile, MigrationFileManager};
use crate::history::{MigrationHistoryRepository, MigrationRecord};
use crate::resolution::ResolutionConfig;
use crate::retry::LockRetryPolicy;
use crate::state::MigrationState;
use crate::step::MigrationStep;

use super::adopt::{
    AdoptionPlan, AdoptionVerifier, EntrySetVerifier, adopt, adoption_reason, legacy_applied_at,
    plan_adoption,
};
use super::catalog::CatalogVerifier;
use super::executor::{DataStepFn, PgExecutor};
use super::lock::PgLockSession;
use super::store::PgMigrationStore;

/// Default advisory-lock key (matches `POSTGRES_LOCK_SQL`).
const DEFAULT_LOCK_KEY: i64 = 42424242;
const DEFAULT_SCHEMA: &str = "public";
const DEFAULT_MIGRATIONS_DIR: &str = "./migrations";
/// Resolutions file read from the migrations directory, as by
/// [`MigrationEngine`].
const RESOLUTIONS_FILE: &str = "resolutions.toml";

/// Fail unless `dir` exists and is a directory. A missing migrations
/// directory (a wrong path, a deploy from the wrong working directory) would
/// otherwise look like "no migrations" and make deploy and status succeed
/// without doing anything.
fn check_migrations_dir(dir: &Path) -> MigrateResult<()> {
    match std::fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(MigrationError::other(format!(
            "migrations directory '{}' is not a directory",
            dir.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(MigrationError::other(format!(
            "migrations directory '{}' does not exist; create it, or point \
                 migrations_dir at the directory holding your migrations",
            dir.display()
        ))),
        Err(e) => Err(MigrationError::other(format!(
            "cannot read migrations directory '{}': {e}",
            dir.display()
        ))),
    }
}

/// For an error after the operation connected (it holds the advisory
/// lock): a database that can no longer be reached was lost part-way, which
/// is [`MigrationError::ConnectionLost`], not
/// [`MigrationError::ConnectionFailed`] (which says nothing was changed).
/// So is a session the server ended (`57P01` admin shutdown, `57P02` crash
/// shutdown), wherever it surfaced, e.g. inside a failed step, whose text
/// is kept.
fn lost_after_connect(e: MigrationError) -> MigrationError {
    match e {
        MigrationError::ConnectionFailed(msg) => MigrationError::ConnectionLost(msg),
        MigrationError::ConnectionLost(msg) => MigrationError::ConnectionLost(msg),
        other
            if other
                .sqlstate()
                .is_some_and(crate::error::is_session_ended_sqlstate) =>
        {
            MigrationError::ConnectionLost(other.to_string())
        }
        other => other,
    }
}

/// The warning for applied migration `id` with no directory in `dir`.
fn missing_dir_warning(id: &str, dir: &Path) -> String {
    format!(
        "applied migration '{id}' has no migration directory in '{}'",
        dir.display()
    )
}

/// Who rolled a migration back and why, recorded in its `RolledBack` event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RollbackOptions {
    /// Why the migration is rolled back.
    pub reason: Option<String>,
    /// Who rolls it back.
    pub user: Option<String>,
}

/// A failed [`PgMigrator::rollback_to`]. Each rollback commits on its own, so
/// `completed` lists the migrations (newest first) already rolled back before
/// `source` occurred; it is empty when the check ahead of any rollback failed.
#[derive(Debug)]
pub struct RollbackToError {
    /// Migrations rolled back before the failure, newest first.
    pub completed: Vec<String>,
    /// What went wrong.
    pub source: MigrationError,
}

impl std::fmt::Display for RollbackToError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.source)?;
        if !self.completed.is_empty() {
            write!(
                f,
                " (already rolled back before the failure: {})",
                self.completed.join(", ")
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for RollbackToError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Builder for [`PgMigrator`].
pub struct PgMigratorBuilder {
    url: Option<String>,
    migrations_dir: PathBuf,
    schema: String,
    lock_key: i64,
    lock_retry: LockRetryPolicy,
    data_steps: HashMap<String, DataStepFn>,
    dry_run: bool,
    adoption: Option<AdoptionConfig>,
    adoption_verifiers: Vec<Arc<dyn AdoptionVerifier>>,
}

impl Default for PgMigratorBuilder {
    fn default() -> Self {
        Self {
            url: None,
            migrations_dir: PathBuf::from(DEFAULT_MIGRATIONS_DIR),
            schema: DEFAULT_SCHEMA.to_string(),
            lock_key: DEFAULT_LOCK_KEY,
            lock_retry: LockRetryPolicy::default(),
            data_steps: HashMap::new(),
            dry_run: false,
            adoption: None,
            adoption_verifiers: Vec::new(),
        }
    }
}

impl PgMigratorBuilder {
    /// Database URL (required).
    pub fn url(mut self, url: impl Into<String>) -> Self {
        self.url = Some(url.into());
        self
    }

    /// Migrations directory (default `./migrations`).
    pub fn migrations_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.migrations_dir = dir.into();
        self
    }

    /// Schema holding the `_prax_migrations` event log (default `public`).
    /// It is created if missing.
    ///
    /// This is **only** where the event log lives. Migration SQL is not
    /// affected: it runs with the connection's own `search_path` (from the
    /// URL's `options`, the role or the database), so unqualified objects it
    /// creates land wherever that points. [`PgMigrator::reset`] drops this
    /// schema, and so only the objects migrations created in it.
    pub fn schema(mut self, schema: impl Into<String>) -> Self {
        self.schema = schema.into();
        self
    }

    /// `pg_advisory_lock` key serialising migrators (default `42424242`).
    /// Every process migrating the same database must use the same key.
    pub fn lock_key(mut self, key: i64) -> Self {
        self.lock_key = key;
        self
    }

    /// Per-step lock timeout and retry policy. [`build`](Self::build)
    /// refuses a policy whose timeout is outside 1ms..=`i32::MAX` ms (see
    /// [`LockRetryPolicy::validate`]).
    pub fn lock_retry(mut self, policy: LockRetryPolicy) -> Self {
        self.lock_retry = policy;
        self
    }

    /// Register the function for `rust = "<name>"` steps.
    pub fn data_step(mut self, name: impl Into<String>, f: DataStepFn) -> Self {
        self.data_steps.insert(name.into(), f);
        self
    }

    /// Report what [`PgMigrator::deploy`] would apply without changing the
    /// database (not even creating the event log).
    ///
    /// A dry run still waits on the advisory lock, so it blocks behind a
    /// running deploy and sees its finished result. It reads the event log
    /// as it is, without `initialize` (no schema creation or table upgrade);
    /// when there is no event log, every migration is reported as pending.
    /// The checksum and resume checks run as in a real deploy.
    pub fn dry_run(mut self, dry: bool) -> Self {
        self.dry_run = dry;
        self
    }

    /// Adopt a legacy tracking table: when the migrator's schema has
    /// `config.legacy_table` and no event log, verify it, then rename it,
    /// create the event log and record `config.baseline_id` as adopted, in
    /// one transaction. See [`crate::adopt`].
    ///
    /// Without this, a non-event-log `_prax_migrations` table in the schema
    /// makes every operation fail instead of being taken over.
    pub fn adoption(mut self, mut config: AdoptionConfig) -> Self {
        // Accept the baseline as an id or as a directory name.
        config.baseline_id = normalize_migration_id(&config.baseline_id);
        self.adoption = Some(config);
        self
    }

    /// Add a verifier that must report no problems before adoption.
    /// [`EntrySetVerifier`] always runs first, then [`CatalogVerifier`]
    /// unless the configuration turns it off; this adds to them. Requires
    /// [`adoption`](Self::adoption).
    pub fn adoption_verifier(mut self, verifier: Arc<dyn AdoptionVerifier>) -> Self {
        self.adoption_verifiers.push(verifier);
        self
    }

    /// Build the migrator and its connection pool.
    ///
    /// Fails when the migrations directory does not exist or is not a
    /// directory (checked before connecting).
    ///
    /// Reads `<migrations_dir>/resolutions.toml` when present, as
    /// [`MigrationEngine`] does; its resolutions apply to every operation
    /// (deploy, dry run, status, and the check for unregistered `Rust`
    /// steps): skipped migrations never run, baselined ones are recorded
    /// as applied without running, `AcceptChecksum` entries accept a
    /// changed migration, and so on.
    pub async fn build(self) -> MigrateResult<PgMigrator> {
        let url = self.url.ok_or_else(|| {
            MigrationError::other("PgMigrator needs a database url: call .url(...) on the builder")
        })?;
        if self.adoption.is_none() && !self.adoption_verifiers.is_empty() {
            return Err(MigrationError::other(
                "adoption_verifier(...) needs adoption(...) on the builder",
            ));
        }
        self.lock_retry.validate()?;
        check_migrations_dir(&self.migrations_dir)?;
        let mut adoption_verifiers: Vec<Arc<dyn AdoptionVerifier>> =
            vec![Arc::new(EntrySetVerifier)];
        if self.adoption.as_ref().is_some_and(|c| c.verify_catalog) {
            adoption_verifiers.push(Arc::new(CatalogVerifier));
        }
        adoption_verifiers.extend(self.adoption_verifiers);
        let config = PgConfig::from_url(url).map_err(|e| match e {
            prax_postgres::PgError::Config(message) => MigrationError::InvalidDatabaseUrl(message),
            other => MigrationError::InvalidDatabaseUrl(other.to_string()),
        })?;
        // Steps may change session state (`SET search_path`, `set_config(...,
        // false)`) that outlives their transaction. `Clean` resets it before
        // a connection is reused, so no step sees another step's settings.
        // The advisory lock lives on its own session, so the reset cannot
        // release it.
        // The pool's sessions wait for a lock only as long as the policy's
        // `lock_timeout` (steps set it again per transaction), so a lock
        // held on the event log fails the store's statements, which the
        // store retries as the policy says, instead of hanging them.
        let pool = PgPoolBuilder::new()
            .config(super::store::with_lock_timeout_option(
                config.clone(),
                &self.lock_retry,
            ))
            .recycling(PgRecycling::Clean)
            .build()
            .await
            .map_err(|e| MigrationError::Database(format!("connect: {e}")))?;
        let store = PgMigrationStore::new(PgEngine::new(pool))
            .with_schema(self.schema)
            .with_lock_retry(self.lock_retry.clone());
        let data_steps = Arc::new(self.data_steps);
        let executor = Arc::new(PgExecutor::new(
            store.clone(),
            config.clone(),
            self.lock_retry.clone(),
            data_steps.clone(),
        ));
        let engine_config = MigrationConfig::new()
            .migrations_dir(&self.migrations_dir)
            .resolutions_file(self.migrations_dir.join(RESOLUTIONS_FILE))
            .dry_run(self.dry_run);
        let mut engine = MigrationEngine::new(engine_config, store.clone(), store.clone())
            .with_executor(executor.clone());
        engine.load_resolutions().await?;
        Ok(PgMigrator {
            config,
            store,
            engine,
            executor,
            files: MigrationFileManager::new(&self.migrations_dir),
            lock_key: self.lock_key,
            data_steps,
            dry_run: self.dry_run,
            adoption: self.adoption,
            adoption_verifiers,
            lock_retry: self.lock_retry,
        })
    }
}

/// Applies migrations to PostgreSQL.
///
/// Every operation that writes takes `pg_advisory_lock(lock_key)` on a
/// dedicated session first and holds it until it returns, so concurrent
/// migrators (several app replicas starting at once) run one at a time: the
/// later ones wait, then find nothing left to do.
pub struct PgMigrator {
    config: PgConfig,
    store: PgMigrationStore,
    engine: MigrationEngine<PgMigrationStore, PgMigrationStore>,
    executor: Arc<PgExecutor>,
    files: MigrationFileManager,
    lock_key: i64,
    data_steps: Arc<HashMap<String, DataStepFn>>,
    dry_run: bool,
    adoption: Option<AdoptionConfig>,
    adoption_verifiers: Vec<Arc<dyn AdoptionVerifier>>,
    lock_retry: LockRetryPolicy,
}

impl PgMigrator {
    /// Start building a migrator.
    pub fn builder() -> PgMigratorBuilder {
        PgMigratorBuilder::default()
    }

    /// Wait for the advisory lock on a dedicated session; held until the
    /// returned session drops.
    async fn lock(&self) -> MigrateResult<PgLockSession> {
        PgLockSession::acquire(&self.config, self.lock_key).await
    }

    fn resolutions(&self) -> &ResolutionConfig {
        self.engine.resolutions()
    }

    /// The id under which `file` is recorded: a `Rename` resolution maps a
    /// renamed migration to its old id.
    fn effective_id<'a>(&'a self, file: &'a MigrationFile) -> &'a str {
        self.resolutions().get_renamed(&file.id).unwrap_or(&file.id)
    }

    /// Read-only: whether the schema holds a legacy tracking table to adopt,
    /// verified. Errors when it holds one that must not be touched.
    async fn plan_adoption(&self) -> MigrateResult<AdoptionPlan> {
        let files = if self.adoption.is_some() {
            self.files.list_migrations().await?
        } else {
            Vec::new()
        };
        plan_adoption(
            &self.store,
            &files,
            self.adoption.as_ref(),
            &self.adoption_verifiers,
        )
        .await
    }

    /// Prepare the event log. Must run under the advisory lock: it creates
    /// the schema if missing and upgrades the table (`ALTER TABLE`).
    ///
    /// A verified legacy tracking table is adopted first (see
    /// [`PgMigratorBuilder::adoption`]); its baseline's id is returned.
    async fn prepare_locked(&self) -> MigrateResult<Option<String>> {
        match self.plan_adoption().await? {
            AdoptionPlan::Nothing => {
                MigrationHistoryRepository::initialize(&self.store).await?;
                Ok(None)
            }
            AdoptionPlan::Adopt { baseline, .. } => {
                let Some(config) = &self.adoption else {
                    return Err(MigrationError::other(
                        "adoption planned without an adoption config",
                    ));
                };
                adopt(
                    &self.store,
                    config,
                    &baseline,
                    &self.adoption_verifiers,
                    &self.lock_retry,
                )
                .await?;
                Ok(Some(baseline.id))
            }
        }
    }

    /// Like [`prepare_locked`](Self::prepare_locked), for operations other
    /// than `deploy`: a legacy table is adopted only by `deploy`, so when one
    /// is waiting to be adopted this refuses and changes nothing. Also used
    /// read-only (dry run), where it never initialises.
    async fn prepare_locked_without_adoption(&self, initialize: bool) -> MigrateResult<()> {
        match self.plan_adoption().await? {
            AdoptionPlan::Nothing => {
                if initialize {
                    MigrationHistoryRepository::initialize(&self.store).await?;
                }
                Ok(())
            }
            AdoptionPlan::Adopt { .. } => {
                let table = self
                    .adoption
                    .as_ref()
                    .map(|c| self.store.qualify(&c.legacy_table))
                    .unwrap_or_default();
                Err(MigrationError::InvalidMigration(format!(
                    "legacy table {table} not yet adopted; run deploy first"
                )))
            }
        }
    }

    /// `applied_at` reported for a baseline that adoption would take over:
    /// the legacy table's latest `applied_at` if it records one, otherwise
    /// the Unix epoch, so the value is stable across calls.
    async fn pending_adoption_applied_at(&self) -> MigrateResult<time::OffsetDateTime> {
        let recorded = match &self.adoption {
            Some(config) => legacy_applied_at(&self.store, config).await?,
            None => None,
        };
        Ok(recorded.unwrap_or(time::OffsetDateTime::UNIX_EPOCH))
    }

    /// Fail if a migration that will run has a `Rust` step with no
    /// registered function, before any migration is applied.
    ///
    /// `applied` maps applied migration ids to their recorded checksums.
    /// Migrations that will not run need no registration: applied ones
    /// (unless a `ForceApply` resolution re-runs a changed one), and those
    /// a resolution skips or baselines.
    async fn check_data_steps(&self, applied: &HashMap<String, String>) -> MigrateResult<()> {
        let resolutions = self.resolutions();
        for file in self.files.list_migrations().await? {
            if resolutions.should_skip(&file.id) || resolutions.is_baseline(&file.id) {
                continue;
            }
            if let Some(recorded) = applied.get(self.effective_id(&file)) {
                let rerun =
                    !file.checksum_matches(recorded) && resolutions.is_force_applied(&file.id);
                if !rerun {
                    continue;
                }
            }
            for step in &file.steps {
                if let MigrationStep::Rust { name, .. } = step
                    && !self.data_steps.contains_key(name)
                {
                    return Err(MigrationError::RustStepNeedsApplication {
                        migration_id: file.id.clone(),
                        step_name: name.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Applied migration ids and their recorded checksums.
    async fn applied_checksums(&self) -> MigrateResult<HashMap<String, String>> {
        Ok(self
            .store
            .get_applied()
            .await?
            .into_iter()
            .map(|r| (r.id, r.checksum))
            .collect())
    }

    /// Apply every pending migration, in order.
    ///
    /// Under the advisory lock: prepare the event log, check that every
    /// pending `Rust` step is registered, then apply each pending migration
    /// step by step. A migration whose earlier run failed part-way resumes at
    /// its first incomplete step; see [`MigrationEngine::migrate`].
    ///
    /// In dry-run mode nothing is written: the result lists the migrations
    /// that would be applied (`applied_count` is 0).
    ///
    /// Fails when the migrations directory no longer exists. Every applied
    /// migration with no directory on disk adds a warning to the result
    /// (and is logged with the `tracing` feature).
    ///
    /// Before each migration it checks that the advisory-lock session is
    /// still open; if it closed (connection lost, backend terminated), the
    /// lock is gone and deploy stops with [`MigrationError::LockFailed`]
    /// instead of running unprotected.
    pub async fn deploy(&self) -> MigrateResult<MigrationResult> {
        check_migrations_dir(self.files.migrations_dir())?;
        let lock = self.lock().await?;
        let result = if self.dry_run {
            self.dry_run_locked().await
        } else {
            self.deploy_locked(&lock).await
        };
        result.map_err(lost_after_connect)
    }

    async fn deploy_locked(&self, lock: &PgLockSession) -> MigrateResult<MigrationResult> {
        let adopted = self.prepare_locked().await?;
        self.refuse_partly_applied_without_files().await?;
        self.check_data_steps(&self.applied_checksums().await?)
            .await?;
        let mut result = self
            .engine
            .migrate_with_lock_check(&|| lock.check_alive())
            .await?;
        if let Some(id) = adopted {
            result.baselined_migrations.insert(0, id);
        }
        let applied = self.store.get_applied().await?;
        result
            .warnings
            .extend(self.missing_on_disk(&applied).await?);
        Ok(result)
    }

    /// A warning for each applied migration (by recorded id) that has no
    /// migration directory on disk, also logged with `tracing` when that
    /// feature is on. Such a migration cannot be rolled back, and its
    /// absence usually means a deploy from the wrong checkout or directory.
    async fn missing_on_disk(&self, applied: &[MigrationRecord]) -> MigrateResult<Vec<String>> {
        let files = self.files.list_migrations().await?;
        let missing = crate::engine::missing_on_disk(applied, &files, self.resolutions());
        Ok(missing
            .into_iter()
            .map(|id| {
                #[cfg(feature = "tracing")]
                tracing::warn!(
                    migration = %id,
                    dir = %self.files.migrations_dir().display(),
                    "applied migration has no migration directory on disk"
                );
                missing_dir_warning(&id, self.files.migrations_dir())
            })
            .collect())
    }

    async fn dry_run_locked(&self) -> MigrateResult<MigrationResult> {
        let adoption = self.plan_adoption().await?;
        if matches!(adoption, AdoptionPlan::Nothing) && self.store.event_log_exists().await? {
            self.refuse_partly_applied_without_files().await?;
            self.check_data_steps(&self.applied_checksums().await?)
                .await?;
            // The engine is in dry-run mode: it only reads.
            let mut result = self.engine.migrate_with_lock_held().await?;
            let applied = self.store.get_applied().await?;
            result
                .warnings
                .extend(self.missing_on_disk(&applied).await?);
            return Ok(result);
        }
        // No event log yet: every migration is pending, except a baseline
        // that would be adopted and those resolutions skip or baseline.
        let start = Instant::now();
        let mut warnings = Vec::new();
        let mut baselined = Vec::new();
        let mut applied = HashMap::new();
        if let AdoptionPlan::Adopt { baseline, entries } = &adoption {
            if let Some(config) = &self.adoption {
                warnings.push(format!(
                    "[DRY RUN] Would adopt: {} ({})",
                    baseline.id,
                    adoption_reason(config, *entries)
                ));
            }
            baselined.push(baseline.id.clone());
            applied.insert(baseline.id.clone(), baseline.checksum.clone());
        }
        self.check_data_steps(&applied).await?;
        let mut ids = Vec::new();
        let mut skipped = Vec::new();
        let files = self.files.list_migrations().await?;
        check_rename_ambiguity(&files, self.resolutions())?;
        for file in files {
            if self.resolutions().should_skip(&file.id) {
                skipped.push(file.id);
            } else if applied.contains_key(self.effective_id(&file)) {
                continue;
            } else if self.resolutions().is_baseline(&file.id) {
                // Reported under the recorded id, as deploy does.
                let id = self.effective_id(&file);
                warnings.push(format!("[DRY RUN] Would baseline: {id}"));
            } else {
                let id = self.effective_id(&file).to_string();
                warnings.push(format!("[DRY RUN] Would apply: {id}"));
                ids.push(id);
            }
        }
        Ok(MigrationResult {
            applied_count: 0,
            duration_ms: start.elapsed().as_millis() as i64,
            warnings,
            applied_migrations: ids,
            baselined_migrations: baselined,
            skipped_migrations: skipped,
        })
    }

    /// Drop and recreate the event log's schema (see
    /// [`PgMigratorBuilder::schema`]), then [`deploy`](Self::deploy) every
    /// migration, all under the advisory lock.
    ///
    /// `DROP SCHEMA ... CASCADE` removes everything in that schema: the
    /// event log and whatever migrations created there. Objects migrations
    /// created in other schemas (through the connection's `search_path` or
    /// qualified names) are **not** dropped. Refused in dry-run mode. A
    /// table in the schema another session keeps locked fails it after the
    /// [lock retry policy](PgMigratorBuilder::lock_retry), dropping nothing.
    ///
    /// Before the drop it runs every check that does not need the
    /// database's state, so a failing one leaves the schema untouched: the
    /// migration files load (no duplicate ids, valid manifests) and every
    /// `Rust` step that will run is registered (after a reset nothing is
    /// applied, so that is every migration a resolution does not skip or
    /// baseline). `resolutions.toml` was already loaded by
    /// [`PgMigratorBuilder::build`].
    pub async fn reset(&self) -> MigrateResult<MigrationResult> {
        self.refuse_in_dry_run("reset")?;
        check_migrations_dir(self.files.migrations_dir())?;
        self.check_data_steps(&HashMap::new()).await?;
        let lock = self.lock().await?;
        async {
            self.recreate_schema_locked().await?;
            self.deploy_locked(&lock).await
        }
        .await
        .map_err(lost_after_connect)
    }

    /// [`reset`](Self::reset) without the deploy: drop and recreate the
    /// event log's schema under the advisory lock, leaving it empty.
    pub async fn reset_schema(&self) -> MigrateResult<()> {
        self.refuse_in_dry_run("reset")?;
        let _lock = self.lock().await?;
        self.recreate_schema_locked()
            .await
            .map_err(lost_after_connect)
    }

    fn refuse_in_dry_run(&self, what: &str) -> MigrateResult<()> {
        if self.dry_run {
            return Err(MigrationError::other(format!(
                "{what} changes the database; it is not available on a dry-run migrator"
            )));
        }
        Ok(())
    }

    /// `DROP SCHEMA IF EXISTS ... CASCADE; CREATE SCHEMA ...` for the event
    /// log's schema, on a dedicated session (same TLS settings as the pool).
    ///
    /// The drop locks every table in the schema; one another session holds
    /// a lock on (a long transaction that read the event log) would make
    /// it wait forever. It waits only the lock policy's `lock_timeout`, is
    /// retried as the policy says (`55P03`, `40P01`), then fails naming the
    /// schema and the lock. The two statements are one transaction, so a
    /// failed attempt drops nothing.
    async fn recreate_schema_locked(&self) -> MigrateResult<()> {
        let config = super::store::with_lock_timeout_option(self.config.clone(), &self.lock_retry);
        let client = prax_postgres::connect_standalone(&config)
            .await
            .map_err(super::store::connect_err)?;
        let schema = super::store::quote_ident(self.store.schema());
        let sql = format!("DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}");
        let mut attempts = 0u32;
        loop {
            attempts += 1;
            let e = match client.batch_execute(&sql).await {
                Ok(()) => {
                    return Ok(());
                }
                Err(e) => e,
            };
            let sqlstate = e.code().map(|c| c.code().to_string());
            let detail = e
                .as_db_error()
                .map(|d| d.message().to_string())
                .unwrap_or_else(|| e.to_string());
            if !crate::retry::is_retryable_sql_state(sqlstate.as_deref()) {
                return Err(MigrationError::Database(format!(
                    "recreate schema {schema}: {detail}"
                )));
            }
            if attempts > self.lock_retry.retries {
                return Err(MigrationError::Sql {
                    sqlstate,
                    message: format!(
                        "reset could not drop schema {schema}: {attempts} attempts, each \
                         waiting up to lock_timeout ({} ms), failed ({detail}); nothing was \
                         dropped. Another session holds a lock on a table in it (see pg_locks \
                         and pg_stat_activity): end that session or wait for it, then run \
                         reset again; [migrate] lock_timeout_ms and lock_retries set how long \
                         to wait",
                        self.lock_retry.timeout_ms(),
                    ),
                });
            }
            tokio::time::sleep(self.lock_retry.backoff).await;
        }
    }

    /// Applied and pending migrations. Fails when the migrations directory
    /// no longer exists; applied migrations with no directory on disk are
    /// logged (`tracing` feature). Read-only: a database without an
    /// event log reports every migration as pending, except that a legacy
    /// table [`adoption`](PgMigratorBuilder::adoption) would take over
    /// reports its baseline as applied (after verifying it, read-only).
    pub async fn status(&self) -> MigrateResult<MigrationStatus> {
        check_migrations_dir(self.files.migrations_dir())?;
        let adoption = self.plan_adoption().await?;
        if matches!(adoption, AdoptionPlan::Nothing) && self.store.event_log_exists().await? {
            let status = self.engine.status().await?;
            // Logged with the `tracing` feature; listed in `missing`.
            let _warnings = self.missing_on_disk(&status.applied).await?;
            return Ok(status);
        }
        let pending_adoption = match &adoption {
            AdoptionPlan::Adopt { baseline, .. } => Some(baseline.id.clone()),
            AdoptionPlan::Nothing => None,
        };
        let applied: Vec<MigrationRecord> = match adoption {
            // `applied_at`: the legacy table's latest `applied_at`, else the
            // Unix epoch (a fixed value, never "now").
            AdoptionPlan::Adopt { baseline, .. } => vec![MigrationRecord {
                id: baseline.id.clone(),
                checksum: baseline.checksum.clone(),
                applied_at: self.pending_adoption_applied_at().await?,
                duration_ms: 0,
                rolled_back: false,
            }],
            AdoptionPlan::Nothing => Vec::new(),
        };
        let files = self.files.list_migrations().await?;
        check_rename_ambiguity(&files, self.resolutions())?;
        // Pending migrations by the id deploy records them under, as the
        // engine lists them.
        let mut pending: Vec<String> = files
            .iter()
            .filter(|f| !self.resolutions().should_skip(&f.id))
            .map(|f| self.effective_id(f).to_string())
            .filter(|effective| !applied.iter().any(|r| &r.id == effective))
            .collect();
        pending.sort();
        let missing = crate::engine::missing_on_disk(&applied, &files, self.resolutions());
        let directories = crate::engine::directories_by_id(&files, self.resolutions());
        Ok(MigrationStatus {
            total_applied: applied.len(),
            applied,
            total_pending: pending.len(),
            pending,
            missing,
            directories,
            // Nothing applied can have changed here: without an event log
            // nothing is applied, and a pending adoption's only applied
            // migration is the baseline, whose checksum is its file's
            // current checksum (adoption records exactly that).
            modified: Vec::new(),
            pending_adoption,
            // Without an event log no step can have been recorded.
            partly_applied: Vec::new(),
        })
    }

    /// Every event in the log, oldest first. Read-only: empty when there is
    /// no event log (including when a legacy table would be adopted).
    pub async fn history(&self) -> MigrateResult<Vec<MigrationEvent>> {
        if matches!(self.plan_adoption().await?, AdoptionPlan::Nothing)
            && self.store.event_log_exists().await?
        {
            return self.store.get_all_events().await;
        }
        Ok(Vec::new())
    }

    /// The events of migration `id`, oldest first. Read-only.
    ///
    /// `id` is taken as [`resolve`](Self::resolve) takes it: a full
    /// directory name names that directory exactly; a bare id names the
    /// migration recorded under it or, when none is, the directory with
    /// that id. A bare id that is one directory's recorded id (through a
    /// `Rename` resolution) and another directory's own id is refused as
    /// ambiguous: pass the full directory name.
    pub async fn history_of(&self, id: &str) -> MigrateResult<Vec<MigrationEvent>> {
        let recorded = self.recorded_id_for_input(id).await?;
        let mut events = self.history().await?;
        events.retain(|e| e.migration_id == recorded);
        Ok(events)
    }

    /// Record an operator's decision about migration `id` as a `Resolved`
    /// event, without running anything.
    ///
    /// - `as_applied = true`: the migration's changes are already in the
    ///   database; mark it applied. It must exist on disk and not be applied.
    /// - `as_applied = false`: the migration's changes have been reverted by
    ///   hand; mark it not applied and forget any steps applied by a failed
    ///   run, so the next deploy runs it from its first step. It must be
    ///   applied or partially applied.
    ///
    /// `id` is a full directory name, which names that directory exactly,
    /// or a bare migration id. A bare id names the migration recorded under
    /// it (for a migration renamed by a `Rename` resolution, its recorded
    /// id) or, when none is, the directory with that id. A bare id that is
    /// one directory's recorded id and another directory's own id (a rename
    /// chain) is refused as ambiguous: pass the full directory name.
    /// Refused on a dry-run migrator.
    pub async fn resolve(&self, id: &str, as_applied: bool, reason: &str) -> MigrateResult<()> {
        self.refuse_in_dry_run("resolve")?;
        let id = self.recorded_id_for_input(id).await?;
        let _lock = self.lock().await?;
        self.resolve_locked(&id, as_applied, reason)
            .await
            .map_err(lost_after_connect)
    }

    async fn resolve_locked(&self, id: &str, as_applied: bool, reason: &str) -> MigrateResult<()> {
        self.prepare_locked_without_adoption(true).await?;

        let state = MigrationState::from_events(self.store.get_events(id).await?);
        let old_checksum = state
            .get_status(id)
            .map(|s| s.checksum.clone())
            .filter(|c| !c.is_empty());

        let (resolution_type, new_checksum) = if as_applied {
            let file = self.find_file(id).await?;
            if state.is_applied(id) {
                return Err(MigrationError::AlreadyApplied(id.to_string()));
            }
            ("applied", Some(file.checksum))
        } else {
            if !state.is_applied(id) && state.completed_steps(id).is_empty() {
                return Err(MigrationError::InvalidMigration(format!(
                    "migration '{id}' is neither applied nor partially applied; \
                     there is nothing to mark rolled back"
                )));
            }
            ("rolled_back", None)
        };

        self.store
            .append_event(
                id,
                EventType::Resolved,
                EventData::Resolved {
                    resolution_type: resolution_type.to_string(),
                    old_checksum,
                    new_checksum,
                    reason: reason.to_string(),
                    resolved_by: None,
                },
            )
            .await
            .map(|_| ())
    }

    /// Accept the current content of applied migration `id` (a bare id or
    /// its directory name) after its file changed: record a `Resolved {
    /// "checksum" }` event whose `new_checksum` is the file's current
    /// checksum, so deploy no longer fails with
    /// [`MigrationError::ChecksumMismatch`]. Nothing is run.
    ///
    /// Refused when the migration is not applied, or when its checksum
    /// already matches. A baselined or adopted migration stays protected
    /// from rollback. Runs under the advisory lock. Refused on a dry-run
    /// migrator.
    ///
    /// `id` is taken as [`resolve`](Self::resolve) takes it; the event is
    /// recorded under the id the event log uses. When more than one file
    /// maps to a recorded id under the resolutions, the configuration is
    /// ambiguous and this is refused until it is fixed.
    pub async fn accept_checksum(&self, id: &str, reason: &str) -> MigrateResult<()> {
        self.refuse_in_dry_run("accept_checksum")?;
        let id = self.recorded_id_for_input(id).await?;
        let _lock = self.lock().await?;
        self.accept_checksum_locked(&id, reason)
            .await
            .map_err(lost_after_connect)
    }

    async fn accept_checksum_locked(&self, id: &str, reason: &str) -> MigrateResult<()> {
        self.prepare_locked_without_adoption(true).await?;

        let state = MigrationState::from_events(self.store.get_events(id).await?);
        if !state.is_applied(id) {
            return Err(MigrationError::InvalidMigration(format!(
                "migration '{id}' is not applied; only an applied migration's checksum can be \
                 accepted"
            )));
        }
        let file = self.find_file(id).await?;
        let recorded = state
            .get_status(id)
            .map(|s| s.checksum.clone())
            .unwrap_or_default();
        if file.checksum_matches(&recorded) {
            return Err(MigrationError::InvalidMigration(format!(
                "migration '{id}' already matches its recorded checksum; nothing to accept"
            )));
        }
        self.store
            .append_event(
                id,
                EventType::Resolved,
                EventData::Resolved {
                    resolution_type: "checksum".to_string(),
                    old_checksum: Some(recorded).filter(|c| !c.is_empty()),
                    new_checksum: Some(file.checksum),
                    reason: reason.to_string(),
                    resolved_by: None,
                },
            )
            .await
            .map(|_| ())
    }

    /// The migration file the event log records under `id`, with its `id`
    /// set to that recorded id. `id` is a recorded id, never operator input
    /// (see [`recorded_id_for_input`](Self::recorded_id_for_input)).
    ///
    /// Refused when more than one file maps to `id` under the `Rename`
    /// resolutions: the configuration is ambiguous and must be fixed.
    async fn find_file(&self, id: &str) -> MigrateResult<MigrationFile> {
        Ok(self.find_file_with_dir_id(id).await?.0)
    }

    /// [`find_file`](Self::find_file), plus the id of the file's directory
    /// (which resolutions in `resolutions.toml` are keyed by).
    async fn find_file_with_dir_id(&self, id: &str) -> MigrateResult<(MigrationFile, String)> {
        let files = self.files.list_migrations().await?;
        let found = files_for_id(&files, self.resolutions(), id);
        if found.len() > 1 {
            return Err(ambiguous_id_error(id, &found));
        }
        let Some(file) = found.first() else {
            return Err(MigrationError::MigrationFileNotFound(id.to_string()));
        };
        let dir_id = file.id.clone();
        let mut file = (*file).clone();
        file.id = self.effective_id(&file).to_string();
        Ok((file, dir_id))
    }

    /// The id the event log records the migration an operator named by
    /// `input` under (see [`file_for_input`]): the recorded id of its file,
    /// or, for a bare id no file matches (a migration whose directory is
    /// gone), that id. Refused when `input` is ambiguous, and when `input`
    /// is a full directory name no directory has: the directory it named is
    /// gone, and its id may now be another migration's recorded id (a
    /// rename chain), so falling back to the id could name the wrong one.
    async fn recorded_id_for_input(&self, input: &str) -> MigrateResult<String> {
        let files = self.files.list_migrations().await?;
        match file_for_input(&files, self.resolutions(), input)? {
            Some(file) => Ok(self.effective_id(file).to_string()),
            None => {
                let id = normalize_migration_id(input);
                if id != input {
                    return Err(MigrationError::MigrationFileNotFound(input.to_string()));
                }
                Ok(id)
            }
        }
    }

    /// Roll back the most recently applied migration by running its
    /// `down.sql`, in one transaction with its `RolledBack` event.
    ///
    /// Refused (in a dry run too) when the migration's file changed since
    /// it was applied, unless the change was accepted (`accept_checksum` or
    /// an `AcceptChecksum` resolution).
    ///
    /// Returns the migration's id, or `None` when nothing is applied. In
    /// dry-run mode the id is returned without running anything. If the
    /// advisory-lock session died before the rollback, it stops with
    /// [`MigrationError::LockFailed`].
    pub async fn rollback_last(&self) -> MigrateResult<Option<String>> {
        self.rollback_last_with(RollbackOptions::default()).await
    }

    /// [`rollback_last`](Self::rollback_last), recording `options` in the
    /// `RolledBack` event.
    pub async fn rollback_last_with(
        &self,
        options: RollbackOptions,
    ) -> MigrateResult<Option<String>> {
        let lock = self.lock().await?;
        self.rollback_last_locked(&lock, &options)
            .await
            .map_err(lost_after_connect)
    }

    async fn rollback_last_locked(
        &self,
        lock: &PgLockSession,
        options: &RollbackOptions,
    ) -> MigrateResult<Option<String>> {
        self.prepare_locked_without_adoption(!self.dry_run).await?;
        if self.dry_run && !self.store.event_log_exists().await? {
            return Ok(None);
        }
        self.refuse_while_partly_applied().await?;
        let Some(last) = self.store.get_last_applied().await? else {
            return Ok(None);
        };
        let file = self.check_rollback(&last.id, &last.checksum).await?;
        if self.dry_run {
            return Ok(Some(last.id));
        }
        // Stop, rather than run without the lock, if its session died.
        lock.check_alive()?;
        self.run_rollback(&file, &last.checksum, options).await?;
        Ok(Some(last.id))
    }

    /// Roll back applied migrations, newest first, until `target` is the
    /// last applied migration. `target` itself stays applied. For a
    /// migration renamed by a `Rename` resolution, `target` is taken as
    /// [`resolve`](Self::resolve) takes it; returned ids are recorded ids.
    ///
    /// Everything is checked before the first rollback: `target` must be
    /// applied, and each migration in the way must have a `down.sql`, must
    /// not be a baselined or adopted one, and must not have changed since it
    /// was applied (unless the change was accepted). Returns the ids rolled back,
    /// newest first (empty when `target` is already last). In dry-run mode
    /// the ids are returned without running anything.
    ///
    /// If a rollback fails part-way, the error carries the ids already
    /// rolled back (each committed on its own); see [`RollbackToError`].
    /// The advisory-lock session is checked before each rollback: if it
    /// died, it stops with [`MigrationError::LockFailed`].
    pub async fn rollback_to(
        &self,
        target: &str,
        options: RollbackOptions,
    ) -> Result<Vec<String>, RollbackToError> {
        self.rollback_to_inner(target, options).await
    }

    async fn rollback_to_inner(
        &self,
        target: &str,
        options: RollbackOptions,
    ) -> Result<Vec<String>, RollbackToError> {
        let mut connected = false;
        self.rollback_to_steps(target, options, &mut connected)
            .await
            .map_err(|mut e| {
                if connected {
                    e.source = lost_after_connect(e.source);
                }
                e
            })
    }

    async fn rollback_to_steps(
        &self,
        target: &str,
        options: RollbackOptions,
        connected: &mut bool,
    ) -> Result<Vec<String>, RollbackToError> {
        let early = |source: MigrationError| RollbackToError {
            completed: Vec::new(),
            source,
        };
        // A directory name names that directory; a bare id its recorded
        // migration (see `file_for_input`).
        let target = self.recorded_id_for_input(target).await.map_err(early)?;
        let target = target.as_str();
        let lock = self.lock().await.map_err(early)?;
        *connected = true;
        self.prepare_locked_without_adoption(!self.dry_run)
            .await
            .map_err(early)?;
        let applied = if self.store.event_log_exists().await.map_err(early)? {
            self.refuse_while_partly_applied().await.map_err(early)?;
            self.store.get_applied().await.map_err(early)?
        } else {
            Vec::new()
        };
        let Some(position) = applied.iter().position(|r| r.id == target) else {
            return Err(early(MigrationError::InvalidMigration(format!(
                "migration '{target}' is not applied; nothing to roll back to"
            ))));
        };

        let mut plan = Vec::new();
        for record in applied[position + 1..].iter().rev() {
            let file = self
                .check_rollback(&record.id, &record.checksum)
                .await
                .map_err(early)?;
            plan.push((file, record.checksum.clone()));
        }
        let ids: Vec<String> = plan.iter().map(|(f, _)| f.id.clone()).collect();
        if self.dry_run {
            return Ok(ids);
        }
        let mut completed = Vec::new();
        for (file, checksum) in &plan {
            // Stop, rather than run without the lock, if its session died.
            if let Err(source) = lock.check_alive() {
                return Err(RollbackToError { completed, source });
            }
            if let Err(source) = self.run_rollback(file, checksum, &options).await {
                return Err(RollbackToError { completed, source });
            }
            completed.push(file.id.clone());
        }
        Ok(completed)
    }

    /// Refuse to deploy while a migration a failed run applied part of has
    /// no directory on disk: deploy cannot finish it (it is no pending
    /// migration it could see), and must not report that nothing is
    /// pending. The error names it and how to recover. Reads the event
    /// log, which must exist.
    async fn refuse_partly_applied_without_files(&self) -> MigrateResult<()> {
        let state = MigrationState::from_events(self.store.get_all_events().await?);
        if state.partly_applied().is_empty() {
            return Ok(());
        }
        let files = self.files.list_migrations().await?;
        let missing: Vec<crate::engine::PartlyApplied> =
            crate::engine::partly_applied_in(&state, &files, self.resolutions())
                .into_iter()
                .filter(|p| p.total_steps.is_none())
                .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(partly_applied_without_files_error(&missing))
    }

    /// Refuse to roll anything back while a migration is partly applied
    /// (a failed run committed some of its steps): the rollback would undo
    /// an earlier migration underneath it, whose objects its applied steps
    /// may use. The error names it and how to recover. Reads the event
    /// log, which must exist.
    async fn refuse_while_partly_applied(&self) -> MigrateResult<()> {
        let state = MigrationState::from_events(self.store.get_all_events().await?);
        if state.partly_applied().is_empty() {
            return Ok(());
        }
        let files = self.files.list_migrations().await?;
        let partly = crate::engine::partly_applied_in(&state, &files, self.resolutions());
        Err(partly_applied_rollback_error(
            &partly,
            &files,
            self.resolutions(),
        ))
    }

    /// Whether migration `id`, applied with checksum `recorded`, can be
    /// rolled back: it was run by prax, has a `down.sql`, and its file is
    /// the one that was applied. Returns its file. Runs in a dry run too.
    ///
    /// A file whose checksum no longer matches `recorded` is refused unless
    /// an `AcceptChecksum` resolution covers the change (`accept_checksum`
    /// records the new checksum, so it then matches): its `down.sql` may not
    /// undo what was actually applied. The checksum covers the up SQL (and
    /// a manifest's steps), not `down.sql`, so fixing a `down.sql` is
    /// allowed.
    async fn check_rollback(&self, id: &str, recorded: &str) -> MigrateResult<MigrationFile> {
        let events = self.store.get_events(id).await?;
        // A baselined or adopted migration was never run by prax: refuse,
        // in a dry run too.
        refuse_rollback_of_unrun(&events, id)?;
        let (file, dir_id) = self.find_file_with_dir_id(id).await?;
        let accepted = file.checksum_matches(recorded)
            || file.current_checksums().iter().any(|to| {
                self.resolutions().accepts_checksum(&dir_id, recorded, to)
                    || self.resolutions().accepts_checksum(&file.id, recorded, to)
            });
        if !accepted {
            return Err(MigrationError::InvalidMigration(format!(
                "migration '{id}' has changed since it was applied (recorded checksum \
                 {recorded}, file now {}); its down.sql may not undo what was applied, so it \
                 is not rolled back. Restore the applied version of the migration, or, if \
                 the change is intended, accept it first (`prax migrate resolve {id} \
                 --checksum` / `PgMigrator::accept_checksum`, or an `AcceptChecksum` entry \
                 in resolutions.toml)",
                crate::engine::current_checksum_for(&file, recorded)
            )));
        }
        if file.down_sql.trim().is_empty() {
            return Err(MigrationError::NoDownMigration(id.to_string()));
        }
        Ok(file)
    }

    async fn run_rollback(
        &self,
        file: &MigrationFile,
        checksum: &str,
        options: &RollbackOptions,
    ) -> MigrateResult<()> {
        let events = self.store.get_events(&file.id).await?;
        // The event the rollback undoes: the one that most recently made
        // the migration applied (an `Applied` run or an `applied`
        // resolution), as in `get_applied`.
        let parent_event_id = events
            .iter()
            .rev()
            .find(|e| super::store::marks_applied(e))
            .or_else(|| events.last())
            .map(|e| e.event_id)
            .unwrap_or_default();
        self.executor
            .rollback(file, checksum, parent_event_id, options)
            .await
    }
}

/// The library's API for marking a migration rolled back, as the rollback
/// refusal names it after the CLI command. A front end with its own way to
/// resolve a migration (the CLI's `prax migrate resolve`) removes this text
/// from the error's message.
pub const RESOLVE_API_REFERENCE: &str = " (or `PgMigrator::resolve`)";

/// The error refusing a deploy while `missing` (not empty), partly applied
/// migrations, have no directory on disk.
fn partly_applied_without_files_error(missing: &[crate::engine::PartlyApplied]) -> MigrationError {
    let lines: Vec<String> = missing
        .iter()
        .map(|p| {
            format!(
                "Migration {id} is partly applied ({} failed), but its migration directory is \
                 missing, so deploy cannot finish it and applied nothing. Restore its directory and run `prax migrate \
                 deploy` to finish it, or revert the steps it applied by hand and mark it \
                 rolled back with `prax migrate resolve {id} --rolled-back`\
                 {RESOLVE_API_REFERENCE}.",
                p.failed_step_label(),
                id = p.id,
            )
        })
        .collect();
    MigrationError::Other(lines.join(" "))
}

/// The error refusing a rollback while `partly` (not empty) are partly
/// applied, each named by its directory when it has one in `files`.
fn partly_applied_rollback_error(
    partly: &[crate::engine::PartlyApplied],
    files: &[MigrationFile],
    resolutions: &ResolutionConfig,
) -> MigrationError {
    let directories = crate::engine::directories_by_id(files, resolutions);
    let named: Vec<String> = partly
        .iter()
        .map(|p| {
            let name = directories.get(&p.id).map_or(p.id.as_str(), String::as_str);
            format!("'{name}' ({} failed)", p.failed_step_label())
        })
        .collect();
    let first = directories
        .get(&partly[0].id)
        .map_or(partly[0].id.as_str(), String::as_str);
    let (what, it) = if partly.len() == 1 {
        ("migration", "it")
    } else {
        ("migrations", "each")
    };
    MigrationError::Other(format!(
        "nothing was rolled back: {what} {} {} partly applied (a failed deploy committed \
         some of {} steps), and rolling back now would undo an earlier migration \
         underneath {it}. Recover {it} first: fix the failing step and run `prax migrate \
         deploy` to finish {it}, or revert the steps {it} applied by hand and mark {it} \
         rolled back with `prax migrate resolve {first} --rolled-back`\
         {RESOLVE_API_REFERENCE}; then roll back",
        named.join(", "),
        if partly.len() == 1 { "is" } else { "are" },
        if partly.len() == 1 { "its" } else { "their" },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deploy's refusal names each partly applied migration whose
    /// directory is gone, its failed step (one-based) and the recovery.
    #[test]
    fn the_partly_applied_deploy_error_names_the_missing_migration() {
        let missing = vec![crate::engine::PartlyApplied {
            id: "20260102000000".to_string(),
            steps_applied: vec![0],
            total_steps: None,
        }];
        let msg = partly_applied_without_files_error(&missing).to_string();
        assert!(
            msg.contains(
                "Migration 20260102000000 is partly applied (step 2 failed), but its migration \
                 directory is missing, so deploy cannot finish it and applied nothing"
            ),
            "{msg}"
        );
        assert!(
            msg.contains("prax migrate resolve 20260102000000 --rolled-back"),
            "{msg}"
        );
    }

    #[test]
    fn the_partly_applied_rollback_error_names_the_migration_and_recovery() {
        let partly = vec![crate::engine::PartlyApplied {
            id: "20260101000000".to_string(),
            steps_applied: vec![0],
            total_steps: Some(2),
        }];
        let msg =
            partly_applied_rollback_error(&partly, &[], &ResolutionConfig::default()).to_string();
        assert!(
            msg.contains("'20260101000000' (step 2 of 2 failed)"),
            "{msg}"
        );
        assert!(msg.contains("prax migrate deploy"), "{msg}");
        assert!(
            msg.contains("prax migrate resolve 20260101000000 --rolled-back"),
            "{msg}"
        );
        assert!(msg.contains("nothing was rolled back"), "{msg}");
        assert!(msg.contains("committed some of its steps"), "{msg}");
        assert!(!msg.contains("'s steps"), "{msg}");
        // The library names its own API; the CLI drops it.
        assert!(msg.contains(RESOLVE_API_REFERENCE), "{msg}");

        let two = vec![partly[0].clone(), {
            let mut p = partly[0].clone();
            p.id = "20260102000000".to_string();
            p
        }];
        let msg =
            partly_applied_rollback_error(&two, &[], &ResolutionConfig::default()).to_string();
        assert!(msg.contains("committed some of their steps"), "{msg}");
        assert!(msg.contains("are partly applied"), "{msg}");
    }

    /// Once an operation holds the lock, an unreachable database was lost
    /// part-way: `ConnectionLost`, whose message does not claim nothing
    /// changed. Other errors pass through.
    #[test]
    fn connection_failures_after_connecting_are_connection_lost() {
        let lost = lost_after_connect(MigrationError::ConnectionFailed("gone".into()));
        assert!(
            matches!(lost, MigrationError::ConnectionLost(_)),
            "{lost:?}"
        );
        let msg = lost.to_string();
        assert!(msg.contains("gone"), "{msg}");
        assert!(msg.contains("prax migrate status"), "{msg}");
        assert!(msg.contains("transactional = false"), "{msg}");
        assert!(msg.contains("partly run"), "{msg}");
        assert!(!msg.contains("nothing"), "{msg}");
        let other = lost_after_connect(MigrationError::Database("x".into()));
        assert!(matches!(other, MigrationError::Database(_)), "{other:?}");
    }

    /// A session the server ended mid-run (57P01 admin shutdown, 57P02
    /// crash shutdown) is a lost connection, so the warning about
    /// non-transactional steps shows; the failed step's text is kept. A
    /// step that failed for another reason, even a transient one, passes
    /// through.
    #[test]
    fn a_session_ended_mid_run_is_connection_lost() {
        let step = |code: &str| MigrationError::StepFailed {
            migration_id: "20240101000000".into(),
            step_index: 1,
            step_name: "index".into(),
            cause: Box::new(MigrationError::Sql {
                message: format!("FATAL {code}: terminating connection"),
                sqlstate: Some(code.into()),
            }),
        };
        for code in ["57P01", "57P02"] {
            let lost = lost_after_connect(step(code));
            assert!(
                matches!(lost, MigrationError::ConnectionLost(_)),
                "{lost:?}"
            );
            let msg = lost.to_string();
            assert!(msg.contains("transactional = false"), "{msg}");
            // One-based: the second step.
            assert!(msg.contains("step 2 ('index')"), "{msg}");
            assert!(msg.contains(code), "{msg}");
            let refused = lost_after_connect(MigrationError::ConnectionRefused {
                message: format!("FATAL {code}"),
                sqlstate: code.into(),
            });
            assert!(
                matches!(refused, MigrationError::ConnectionLost(_)),
                "{refused:?}"
            );
        }
        for code in ["53300", "55P03"] {
            let other = lost_after_connect(step(code));
            assert!(
                matches!(other, MigrationError::StepFailed { .. }),
                "{other:?}"
            );
        }
    }
}
