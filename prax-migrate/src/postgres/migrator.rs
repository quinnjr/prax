//! [`PgMigrator`]: deploy, inspect and resolve migrations on PostgreSQL.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use prax_postgres::{PgConfig, PgEngine, PgPoolBuilder, PgRecycling};

use crate::engine::{MigrationConfig, MigrationEngine, MigrationResult, MigrationStatus};
use crate::error::{MigrateResult, MigrationError};
use crate::event::{EventData, EventType, MigrationEvent};
use crate::event_store::MigrationEventStore;
use crate::file::{MigrationFile, MigrationFileManager};
use crate::history::{MigrationHistoryRepository, MigrationLock};
use crate::retry::LockRetryPolicy;
use crate::state::MigrationState;
use crate::step::MigrationStep;

use super::executor::{DataStepFn, PgExecutor, unregistered_step_message};
use super::lock::pg_advisory_lock;
use super::store::PgMigrationStore;

/// Default advisory-lock key (matches `POSTGRES_LOCK_SQL`).
const DEFAULT_LOCK_KEY: i64 = 42424242;
const DEFAULT_SCHEMA: &str = "public";
const DEFAULT_MIGRATIONS_DIR: &str = "./migrations";

/// Builder for [`PgMigrator`].
pub struct PgMigratorBuilder {
    url: Option<String>,
    migrations_dir: PathBuf,
    schema: String,
    lock_key: i64,
    lock_retry: LockRetryPolicy,
    data_steps: HashMap<String, DataStepFn>,
    dry_run: bool,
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
    /// It is created if missing. Migration SQL is not affected: it runs with
    /// the connection's own `search_path`.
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

    /// Per-step lock timeout and retry policy.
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

    /// Build the migrator and its connection pool.
    pub async fn build(self) -> MigrateResult<PgMigrator> {
        let url = self.url.ok_or_else(|| {
            MigrationError::other("PgMigrator needs a database url: call .url(...) on the builder")
        })?;
        let config = PgConfig::from_url(url)
            .map_err(|e| MigrationError::Database(format!("invalid database url: {e}")))?;
        // Steps may change session state (`SET search_path`, `set_config(...,
        // false)`) that outlives their transaction. `Clean` resets it before
        // a connection is reused, so no step sees another step's settings.
        // The advisory lock lives on its own session, so the reset cannot
        // release it.
        let pool = PgPoolBuilder::new()
            .config(config.clone())
            .recycling(PgRecycling::Clean)
            .build()
            .await
            .map_err(|e| MigrationError::Database(format!("connect: {e}")))?;
        let store = PgMigrationStore::new(PgEngine::new(pool)).with_schema(self.schema);
        let data_steps = Arc::new(self.data_steps);
        let executor = Arc::new(PgExecutor::new(
            store.clone(),
            config.clone(),
            self.lock_retry,
            data_steps.clone(),
        ));
        let engine_config = MigrationConfig::new()
            .migrations_dir(&self.migrations_dir)
            .dry_run(self.dry_run);
        let engine = MigrationEngine::new(engine_config, store.clone(), store.clone())
            .with_executor(executor.clone());
        Ok(PgMigrator {
            config,
            store,
            engine,
            executor,
            files: MigrationFileManager::new(&self.migrations_dir),
            lock_key: self.lock_key,
            data_steps,
            dry_run: self.dry_run,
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
}

impl PgMigrator {
    /// Start building a migrator.
    pub fn builder() -> PgMigratorBuilder {
        PgMigratorBuilder::default()
    }

    async fn lock(&self) -> MigrateResult<MigrationLock> {
        pg_advisory_lock(&self.config, self.lock_key).await
    }

    /// Prepare the event log. Must run under the advisory lock: it creates
    /// the schema if missing and upgrades the table (`ALTER TABLE`).
    async fn prepare_locked(&self) -> MigrateResult<()> {
        // Adoption of a legacy tracking table, when configured, belongs
        // here: under the lock and before the event log is created.
        // Task 8: adoption must also hook the read-only paths that skip this
        // method, i.e. the dry-run branch of `deploy` (`dry_run_locked`) and
        // `status()`, so they report an adoptable legacy table instead of
        // treating the database as fresh.
        MigrationHistoryRepository::initialize(&self.store).await
    }

    /// Fail if a pending migration has a `Rust` step with no registered
    /// function, before any migration is applied.
    async fn check_data_steps(&self, applied: &HashSet<String>) -> MigrateResult<()> {
        for file in self.files.list_migrations().await? {
            if applied.contains(&file.id) {
                continue;
            }
            for step in &file.steps {
                if let MigrationStep::Rust { name, .. } = step
                    && !self.data_steps.contains_key(name)
                {
                    return Err(MigrationError::InvalidMigration(unregistered_step_message(
                        name, &file.id,
                    )));
                }
            }
        }
        Ok(())
    }

    async fn applied_ids(&self) -> MigrateResult<HashSet<String>> {
        Ok(self
            .store
            .get_applied()
            .await?
            .into_iter()
            .map(|r| r.id)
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
    pub async fn deploy(&self) -> MigrateResult<MigrationResult> {
        let _lock = self.lock().await?;
        if self.dry_run {
            return self.dry_run_locked().await;
        }
        self.prepare_locked().await?;
        self.check_data_steps(&self.applied_ids().await?).await?;
        self.engine.migrate_with_lock_held().await
    }

    async fn dry_run_locked(&self) -> MigrateResult<MigrationResult> {
        if self.store.event_log_exists().await? {
            self.check_data_steps(&self.applied_ids().await?).await?;
            // The engine is in dry-run mode: it only reads.
            return self.engine.migrate_with_lock_held().await;
        }
        // No event log yet: every migration is pending.
        let start = Instant::now();
        self.check_data_steps(&HashSet::new()).await?;
        let ids: Vec<String> = self
            .files
            .list_migrations()
            .await?
            .into_iter()
            .map(|f| f.id)
            .collect();
        Ok(MigrationResult {
            applied_count: 0,
            duration_ms: start.elapsed().as_millis() as i64,
            warnings: ids
                .iter()
                .map(|id| format!("[DRY RUN] Would apply: {id}"))
                .collect(),
            applied_migrations: ids,
            baselined_migrations: Vec::new(),
            skipped_migrations: Vec::new(),
        })
    }

    /// Applied and pending migrations. Read-only: a database without an
    /// event log reports every migration as pending.
    pub async fn status(&self) -> MigrateResult<MigrationStatus> {
        if self.store.event_log_exists().await? {
            return self.engine.status().await;
        }
        let pending: Vec<String> = self
            .files
            .list_migrations()
            .await?
            .into_iter()
            .map(|f| f.id)
            .collect();
        Ok(MigrationStatus {
            applied: Vec::new(),
            total_applied: 0,
            total_pending: pending.len(),
            pending,
        })
    }

    /// Every event in the log, oldest first. Read-only: empty when there is
    /// no event log.
    pub async fn history(&self) -> MigrateResult<Vec<MigrationEvent>> {
        if self.store.event_log_exists().await? {
            return self.store.get_all_events().await;
        }
        Ok(Vec::new())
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
    pub async fn resolve(&self, id: &str, as_applied: bool, reason: &str) -> MigrateResult<()> {
        let _lock = self.lock().await?;
        self.prepare_locked().await?;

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

    async fn find_file(&self, id: &str) -> MigrateResult<MigrationFile> {
        self.files
            .list_migrations()
            .await?
            .into_iter()
            .find(|f| f.id == id)
            .ok_or_else(|| MigrationError::MigrationFileNotFound(id.to_string()))
    }

    /// Roll back the most recently applied migration by running its
    /// `down.sql`, in one transaction with its `RolledBack` event.
    ///
    /// Returns the migration's id, or `None` when nothing is applied. In
    /// dry-run mode the id is returned without running anything.
    pub async fn rollback_last(&self) -> MigrateResult<Option<String>> {
        let _lock = self.lock().await?;
        if self.dry_run && !self.store.event_log_exists().await? {
            return Ok(None);
        }
        if !self.dry_run {
            self.prepare_locked().await?;
        }

        let Some(last) = self.store.get_last_applied().await? else {
            return Ok(None);
        };
        let file = self.find_file(&last.id).await?;
        if file.down_sql.trim().is_empty() {
            return Err(MigrationError::NoDownMigration(last.id));
        }
        if self.dry_run {
            return Ok(Some(last.id));
        }

        // The event the rollback undoes: the last `Applied`, or for a
        // migration applied by resolution, its latest event.
        let events = self.store.get_events(&last.id).await?;
        let parent_event_id = events
            .iter()
            .rev()
            .find(|e| e.event_type == EventType::Applied)
            .or_else(|| events.last())
            .map(|e| e.event_id)
            .unwrap_or_default();

        self.executor
            .rollback(&file, &last.checksum, parent_event_id)
            .await?;
        Ok(Some(last.id))
    }
}
