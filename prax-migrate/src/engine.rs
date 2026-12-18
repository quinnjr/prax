//! Migration engine implementation.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use crate::diff::{SchemaDiff, SchemaDiffer};
use crate::error::{MigrateResult, MigrationError};
use crate::event::MigrationEvent;
use crate::event_store::MigrationEventStore;
use crate::executor::MigrationExecutor;
use crate::file::{MigrationFile, MigrationFileManager};
use crate::history::{MigrationHistoryRepository, MigrationRecord};
use crate::resolution::{Resolution, ResolutionConfig};
use crate::sql::{MigrationSql, PostgresSqlGenerator};
use crate::state::MigrationState;

/// Configuration for the migration engine.
#[derive(Debug, Clone)]
pub struct MigrationConfig {
    /// Path to the migrations directory.
    pub migrations_dir: PathBuf,
    /// Path to the resolutions file.
    pub resolutions_file: PathBuf,
    /// Whether to run in dry-run mode.
    pub dry_run: bool,
    /// Whether to allow data loss (dropping tables/columns).
    pub allow_data_loss: bool,
    /// Whether to fail on unresolved checksum mismatches.
    pub fail_on_checksum_mismatch: bool,
    /// Whether to apply baseline migrations automatically.
    pub auto_baseline: bool,
}

impl Default for MigrationConfig {
    fn default() -> Self {
        Self {
            migrations_dir: PathBuf::from("./migrations"),
            resolutions_file: PathBuf::from("./migrations/resolutions.toml"),
            dry_run: false,
            allow_data_loss: false,
            fail_on_checksum_mismatch: true,
            auto_baseline: false,
        }
    }
}

impl MigrationConfig {
    /// Create a new configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the migrations directory.
    pub fn migrations_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.migrations_dir = dir.into();
        self
    }

    /// Set the resolutions file path.
    pub fn resolutions_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.resolutions_file = path.into();
        self
    }

    /// Enable dry-run mode.
    pub fn dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Allow data loss operations.
    pub fn allow_data_loss(mut self, allow: bool) -> Self {
        self.allow_data_loss = allow;
        self
    }

    /// Set whether to fail on checksum mismatches.
    pub fn fail_on_checksum_mismatch(mut self, fail: bool) -> Self {
        self.fail_on_checksum_mismatch = fail;
        self
    }

    /// Enable automatic baseline application.
    pub fn auto_baseline(mut self, auto: bool) -> Self {
        self.auto_baseline = auto;
        self
    }
}

/// Result of a migration operation.
#[derive(Debug)]
pub struct MigrationResult {
    /// Number of migrations applied.
    pub applied_count: usize,
    /// Total duration in milliseconds.
    pub duration_ms: i64,
    /// IDs of applied migrations.
    pub applied_migrations: Vec<String>,
    /// IDs of baselined migrations (marked as applied without running).
    pub baselined_migrations: Vec<String>,
    /// IDs of skipped migrations.
    pub skipped_migrations: Vec<String>,
    /// Warnings generated during migration.
    pub warnings: Vec<String>,
}

impl MigrationResult {
    /// Get total migrations processed (applied + baselined).
    pub fn total_processed(&self) -> usize {
        self.applied_count + self.baselined_migrations.len()
    }

    /// Check if any migrations were applied or baselined.
    pub fn has_changes(&self) -> bool {
        self.applied_count > 0 || !self.baselined_migrations.is_empty()
    }

    /// Get a summary of the result.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();

        if self.applied_count > 0 {
            parts.push(format!("{} applied", self.applied_count));
        }

        if !self.baselined_migrations.is_empty() {
            parts.push(format!("{} baselined", self.baselined_migrations.len()));
        }

        if !self.skipped_migrations.is_empty() {
            parts.push(format!("{} skipped", self.skipped_migrations.len()));
        }

        if parts.is_empty() {
            "No migrations applied".to_string()
        } else {
            format!("{} in {}ms", parts.join(", "), self.duration_ms)
        }
    }
}

/// Result of a migration plan.
#[derive(Debug)]
pub struct MigrationPlan {
    /// Pending migrations to apply.
    pub pending: Vec<MigrationFile>,
    /// Migrations that will be skipped (via resolutions).
    pub skipped: Vec<String>,
    /// Migrations that will be baselined (marked as applied without running).
    pub baselines: Vec<String>,
    /// Checksum mismatches that are resolved.
    pub resolved_checksums: Vec<ChecksumResolution>,
    /// Checksum mismatches that are NOT resolved.
    pub unresolved_checksums: Vec<ChecksumMismatch>,
    /// Schema diff for new migrations.
    pub diff: Option<SchemaDiff>,
    /// Generated SQL.
    pub sql: Option<MigrationSql>,
    /// Warnings.
    pub warnings: Vec<String>,
}

/// Information about a resolved checksum mismatch.
#[derive(Debug, Clone)]
pub struct ChecksumResolution {
    /// Migration ID.
    pub migration_id: String,
    /// Expected checksum (from history).
    pub expected: String,
    /// Actual checksum (from file).
    pub actual: String,
    /// Reason for accepting the change.
    pub reason: String,
}

/// Information about an unresolved checksum mismatch.
#[derive(Debug, Clone)]
pub struct ChecksumMismatch {
    /// Migration ID.
    pub migration_id: String,
    /// Expected checksum (from history).
    pub expected: String,
    /// Actual checksum (from file).
    pub actual: String,
}

/// `n` and the noun, singular for 1 and plural otherwise.
fn count(n: usize, singular: &str, plural: &str) -> String {
    format!("{n} {}", if n == 1 { singular } else { plural })
}

impl MigrationPlan {
    /// Create an empty migration plan.
    pub fn empty() -> Self {
        Self {
            pending: Vec::new(),
            skipped: Vec::new(),
            baselines: Vec::new(),
            resolved_checksums: Vec::new(),
            unresolved_checksums: Vec::new(),
            diff: None,
            sql: None,
            warnings: Vec::new(),
        }
    }

    /// Check if there's anything to migrate.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
            && self.baselines.is_empty()
            && self.diff.as_ref().is_none_or(|d| d.is_empty())
    }

    /// Check if there are blocking issues.
    pub fn has_blocking_issues(&self) -> bool {
        !self.unresolved_checksums.is_empty()
    }

    /// Get a summary of the plan.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();

        if !self.pending.is_empty() {
            parts.push(count(
                self.pending.len(),
                "pending migration",
                "pending migrations",
            ));
        }

        if !self.skipped.is_empty() {
            parts.push(format!("{} skipped", self.skipped.len()));
        }

        if !self.baselines.is_empty() {
            parts.push(count(self.baselines.len(), "baseline", "baselines"));
        }

        if !self.resolved_checksums.is_empty() {
            parts.push(count(
                self.resolved_checksums.len(),
                "resolved checksum",
                "resolved checksums",
            ));
        }

        if !self.unresolved_checksums.is_empty() {
            parts.push(count(
                self.unresolved_checksums.len(),
                "UNRESOLVED checksum",
                "UNRESOLVED checksums",
            ));
        }

        if let Some(diff) = &self.diff {
            parts.push(diff.summary());
        }

        if parts.is_empty() {
            "No changes to apply".to_string()
        } else {
            parts.join("; ")
        }
    }
}

/// The main migration engine.
pub struct MigrationEngine<H: MigrationHistoryRepository, S: MigrationEventStore> {
    config: MigrationConfig,
    history: H,
    event_store: S,
    file_manager: MigrationFileManager,
    sql_generator: PostgresSqlGenerator,
    resolutions: ResolutionConfig,
    executor: Option<Arc<dyn MigrationExecutor>>,
}

impl<H: MigrationHistoryRepository, S: MigrationEventStore> MigrationEngine<H, S> {
    /// Create a new migration engine.
    pub fn new(config: MigrationConfig, history: H, event_store: S) -> Self {
        let file_manager = MigrationFileManager::new(&config.migrations_dir);
        Self {
            config,
            history,
            event_store,
            file_manager,
            sql_generator: PostgresSqlGenerator,
            resolutions: ResolutionConfig::new(),
            executor: None,
        }
    }

    /// Create a new migration engine with resolutions.
    ///
    /// `resolutions` is not checked here: [`plan`](Self::plan),
    /// [`migrate`](Self::migrate) and [`status`](Self::status) run
    /// [`ResolutionConfig::check_consistency`] first and fail with
    /// [`MigrationError::ResolutionConflict`] on an inconsistent config.
    pub fn with_resolutions(
        config: MigrationConfig,
        history: H,
        event_store: S,
        resolutions: ResolutionConfig,
    ) -> Self {
        let file_manager = MigrationFileManager::new(&config.migrations_dir);
        Self {
            config,
            history,
            event_store,
            file_manager,
            sql_generator: PostgresSqlGenerator,
            resolutions,
            executor: None,
        }
    }

    /// Run migration steps through `executor`.
    ///
    /// Without an executor, applying a migration fails with
    /// [`MigrationError::ExecutionUnavailable`].
    pub fn with_executor(mut self, executor: Arc<dyn MigrationExecutor>) -> Self {
        self.executor = Some(executor);
        self
    }

    /// Load resolutions from the configured file.
    pub async fn load_resolutions(&mut self) -> MigrateResult<()> {
        self.resolutions = ResolutionConfig::load(&self.config.resolutions_file).await?;
        Ok(())
    }

    /// Save resolutions to the configured file.
    pub async fn save_resolutions(&self) -> MigrateResult<()> {
        self.resolutions.save(&self.config.resolutions_file).await
    }

    /// Add a resolution and save.
    pub async fn add_resolution(&mut self, resolution: Resolution) -> MigrateResult<()> {
        self.resolutions.add(resolution)?;
        self.save_resolutions().await
    }

    /// Get the current resolutions.
    pub fn resolutions(&self) -> &ResolutionConfig {
        &self.resolutions
    }

    /// Get mutable resolutions. Edits that bypass
    /// [`ResolutionConfig::add`] are checked when the engine next uses them
    /// (see [`with_resolutions`](Self::with_resolutions)).
    pub fn resolutions_mut(&mut self) -> &mut ResolutionConfig {
        &mut self.resolutions
    }

    /// Initialize the migration system.
    pub async fn initialize(&mut self) -> MigrateResult<()> {
        // Create migrations directory
        self.file_manager.ensure_dir().await?;

        // Initialize history table
        self.history.initialize().await?;

        // Load resolutions
        self.load_resolutions().await?;

        Ok(())
    }

    /// Whether an `AcceptChecksum` resolution covers the change from
    /// `recorded` to the current content of `file`.
    ///
    /// `to_checksum` may be either the SHA-256 form or the legacy form of the
    /// current content, so resolutions created before SHA-256 checksums keep
    /// working. `from_checksum` is matched against the recorded value as-is.
    fn accepts_file_checksum(&self, file: &MigrationFile, recorded: &str) -> bool {
        file.current_checksums()
            .iter()
            .any(|to| self.resolutions.accepts_checksum(&file.id, recorded, to))
    }

    /// Plan migrations based on current schema vs database.
    ///
    /// V1 → V2 (event sourcing) transition: applied state is derived by
    /// replaying the event log (`MigrationState::from_events`) whenever the
    /// event store contains events. The legacy V1 history repository is
    /// only consulted while the event store is still empty, i.e. before the
    /// first event-sourced migration run.
    pub async fn plan(&self, current_schema: &prax_schema::Schema) -> MigrateResult<MigrationPlan> {
        // Resolutions installed without `add` (`with_resolutions`,
        // `resolutions_mut`) are checked before they are used.
        self.resolutions.check_consistency()?;
        let mut plan = MigrationPlan::empty();

        // Get applied migrations (event replay preferred; V1 history is the
        // fallback while the event store is empty — see method docs).
        let events = self.event_store.get_all_events().await?;
        let applied_checksums: std::collections::HashMap<String, String> = if events.is_empty() {
            self.history
                .get_applied()
                .await?
                .into_iter()
                .map(|r| (r.id, r.checksum))
                .collect()
        } else {
            let state = MigrationState::from_events(events);
            state
                .get_applied()
                .into_iter()
                .map(|s| (s.migration_id.clone(), s.checksum.clone()))
                .collect()
        };

        // Get file migrations
        let files = self.file_manager.list_migrations().await?;
        check_rename_ambiguity(&files, &self.resolutions)?;

        // Find pending migrations
        for file in files {
            // Check if this migration should be skipped
            if self.resolutions.should_skip(&file.id) {
                plan.skipped.push(file.id.clone());
                continue;
            }

            // Check if this is a baseline migration
            if self.resolutions.is_baseline(&file.id)
                && !applied_checksums.contains_key(file.id.as_str())
            {
                plan.baselines.push(file.id.clone());
                continue;
            }

            // Check for renamed migrations
            let effective_id = self
                .resolutions
                .get_renamed(&file.id)
                .map(String::from)
                .unwrap_or_else(|| file.id.clone());

            if !applied_checksums.contains_key(effective_id.as_str()) {
                plan.pending.push(file);
            } else if let Some(record_checksum) = applied_checksums.get(effective_id.as_str()) {
                // Check for checksum mismatch
                if !file.checksum_matches(record_checksum) {
                    // An unexpired ForceApply resolution treats the modified
                    // migration as PENDING again: it lands in `plan.pending`
                    // so `migrate()` attempts to apply it (which currently
                    // fails honestly with `ExecutionUnavailable`).
                    if self.resolutions.is_force_applied(&file.id) {
                        plan.pending.push(file);
                    } else if self.accepts_file_checksum(&file, record_checksum) {
                        // Checksum change is resolved
                        if let Some(resolution) = self.resolutions.get(&file.id) {
                            plan.resolved_checksums.push(ChecksumResolution {
                                migration_id: file.id.clone(),
                                expected: record_checksum.clone(),
                                actual: file.checksum.clone(),
                                reason: resolution.reason.clone(),
                            });
                        }
                    } else {
                        // Unresolved checksum mismatch
                        plan.unresolved_checksums.push(ChecksumMismatch {
                            migration_id: file.id.clone(),
                            expected: record_checksum.clone(),
                            actual: file.checksum.clone(),
                        });

                        if self.config.fail_on_checksum_mismatch {
                            plan.warnings.push(format!(
                                "Migration '{}' has been modified since it was applied \
                                 (recorded checksum {}, file now {}). If the change is \
                                 intended, accept it by adding an `AcceptChecksum` entry for it to \
                                 resolutions.toml or, on PostgreSQL, with `prax migrate resolve \
                                 --checksum {}` (`PgMigrator::accept_checksum`)",
                                file.id, record_checksum, file.checksum, file.id
                            ));
                        }
                    }
                }
            }
        }

        // Generate diff for schema changes
        let differ = SchemaDiffer::new(current_schema.clone());
        let diff = differ.diff()?;

        if !diff.is_empty() {
            // Check for data loss
            if !self.config.allow_data_loss {
                plan.warnings.extend(data_loss_warnings(&diff));
            }

            let sql = self.sql_generator.generate(&diff);
            plan.diff = Some(diff);
            plan.sql = Some(sql);
        }

        Ok(plan)
    }

    /// Apply pending migrations, holding the history repository's lock.
    ///
    /// Each pending migration runs through the executor set with
    /// [`with_executor`](Self::with_executor). **Without an executor**,
    /// applying a pending migration fails with
    /// [`MigrationError::ExecutionUnavailable`] before anything is recorded:
    /// the engine never records success for work that did not happen.
    /// Baseline resolutions are still recorded as applied without running
    /// (that is their documented semantic), and dry-run mode only reports
    /// what would happen.
    ///
    /// The event-sourced path (`dev`) is intended to become the primary
    /// create-and-apply API once it is implemented; see [`Self::dev`].
    pub async fn migrate(&self) -> MigrateResult<MigrationResult> {
        let _lock = self.history.acquire_lock().await?;
        self.migrate_with_lock_held().await
    }

    /// [`migrate`](Self::migrate) for a caller that already holds the
    /// migration lock by other means (e.g. a Postgres session advisory lock,
    /// which a second acquisition from another session would deadlock on).
    ///
    /// The caller must hold that lock for the whole call.
    ///
    /// Every check runs before anything is applied: checksum mismatches of
    /// applied migrations, and (in dry-run mode too) the resume check of each
    /// partially applied migration's completed steps. A run that fails a
    /// check applies nothing.
    pub async fn migrate_with_lock_held(&self) -> MigrateResult<MigrationResult> {
        self.migrate_with_lock_check(&|| Ok(())).await
    }

    /// [`migrate_with_lock_held`](Self::migrate_with_lock_held), calling
    /// `lock_alive` before each migration is applied or baselined: when it
    /// fails (the caller's lock is gone, e.g. its session died), the run
    /// stops with that error before touching the next migration.
    pub async fn migrate_with_lock_check(
        &self,
        lock_alive: &(dyn Fn() -> MigrateResult<()> + Send + Sync),
    ) -> MigrateResult<MigrationResult> {
        // Resolutions installed without `add` (`with_resolutions`,
        // `resolutions_mut`) are checked before they are used.
        self.resolutions.check_consistency()?;
        let mut result = MigrationResult {
            applied_count: 0,
            duration_ms: 0,
            applied_migrations: Vec::new(),
            baselined_migrations: Vec::new(),
            skipped_migrations: Vec::new(),
            warnings: Vec::new(),
        };

        let start = Instant::now();

        // Get pending migrations
        let applied = self.history.get_applied().await?;
        let mut applied = applied;
        applied.sort_by(|a, b| a.id.cmp(&b.id));
        let applied_ids: std::collections::HashSet<_> =
            applied.iter().map(|r| r.id.as_str()).collect();

        let files = self.file_manager.list_migrations().await?;
        check_rename_ambiguity(&files, &self.resolutions)?;

        /// What the run does with a migration, decided before anything runs.
        ///
        /// A migration renamed by a `Rename` resolution carries the id the
        /// history records it under (`effective_id`), so its events land
        /// where the next run looks for them.
        enum Planned {
            Baseline(MigrationFile, String),
            Apply(MigrationFile),
        }
        let mut planned = Vec::new();

        for file in files {
            // Check if this migration should be skipped
            if self.resolutions.should_skip(&file.id) {
                result.skipped_migrations.push(file.id.clone());
                continue;
            }

            // Check for renamed migrations
            let effective_id = self
                .resolutions
                .get_renamed(&file.id)
                .map(String::from)
                .unwrap_or_else(|| file.id.clone());

            if applied_ids.contains(effective_id.as_str()) {
                let record = applied.iter().find(|r| r.id == effective_id);
                let checksum_changed = record.is_some_and(|r| !file.checksum_matches(&r.checksum));

                // An unexpired ForceApply resolution on a modified migration
                // treats it as PENDING again: skip the checksum gate and fall
                // through to the apply path below.
                if !(checksum_changed && self.resolutions.is_force_applied(&file.id)) {
                    // Check for unresolved checksum mismatch
                    if let Some(record) = record
                        && !file.checksum_matches(&record.checksum)
                        && !self.accepts_file_checksum(&file, &record.checksum)
                        && self.config.fail_on_checksum_mismatch
                    {
                        return Err(MigrationError::ChecksumMismatch {
                            id: file.id.clone(),
                            expected: record.checksum.clone(),
                            actual: current_checksum_for(&file, &record.checksum),
                        });
                    }
                    continue;
                }
            }

            // Check if this is a baseline migration
            let is_baseline = self.resolutions.is_baseline(&file.id);
            let reason = self
                .resolutions
                .get(&file.id)
                .map(|r| r.reason.clone())
                .unwrap_or_else(|| "baseline resolution".to_string());
            let mut file = file;
            file.id = effective_id;
            if is_baseline {
                planned.push(Planned::Baseline(file, reason));
            } else {
                planned.push(Planned::Apply(file));
            }
        }

        /// What happens to a planned migration: a baseline is recorded
        /// (with its reason) without running; the others are applied,
        /// skipping their already-completed steps.
        enum Run {
            Baseline(String),
            Apply(Vec<(usize, String)>),
        }

        // Resume check for every migration to apply, before applying any.
        let mut work = Vec::with_capacity(planned.len());
        for item in planned {
            match item {
                Planned::Baseline(file, reason) => {
                    work.push((file, Run::Baseline(reason)));
                }
                Planned::Apply(file) => {
                    let completed = self.checked_completed_steps(&file).await?;
                    work.push((file, Run::Apply(completed)));
                }
            }
        }

        for (file, apply) in work {
            if !self.config.dry_run {
                lock_alive()?;
            }
            let completed = match apply {
                Run::Apply(completed) => completed,
                Run::Baseline(reason) => {
                    if self.config.dry_run {
                        result
                            .warnings
                            .push(format!("[DRY RUN] Would baseline: {}", file.id));
                    } else {
                        // Record as applied without running
                        self.history
                            .record_baseline(&file.id, &file.checksum, &reason)
                            .await?;
                        result.baselined_migrations.push(file.id.clone());
                    }
                    continue;
                }
            };

            if self.config.dry_run {
                result.applied_migrations.push(file.id.clone());
                result
                    .warnings
                    .push(format!("[DRY RUN] Would apply: {}", file.id));
                continue;
            }

            // Apply migration
            let migration_start = Instant::now();
            self.apply_migration(&file, &completed).await?;
            let duration_ms = migration_start.elapsed().as_millis() as i64;

            // Record in history
            self.history
                .record_applied(&file.id, &file.checksum, duration_ms)
                .await?;

            result.applied_migrations.push(file.id);
            result.applied_count += 1;
        }

        result.duration_ms = start.elapsed().as_millis() as i64;
        Ok(result)
    }

    /// Steps of `migration` already recorded as applied (a previous run
    /// failed part-way), after checking that each one's recorded checksum
    /// matches the step's current content: only steps that have not been
    /// applied may change, so an edited applied step is refused with
    /// [`MigrationError::InvalidMigration`].
    ///
    /// For a migration that is applied (so it only runs again under a
    /// `ForceApply` resolution) these are the steps recorded since its last
    /// `Applied` event: those a failed earlier re-run completed.
    async fn checked_completed_steps(
        &self,
        migration: &MigrationFile,
    ) -> MigrateResult<Vec<(usize, String)>> {
        let events = self.event_store.get_events(&migration.id).await?;
        let completed = MigrationState::from_events(events).steps_since_last_applied(&migration.id);
        check_completed_steps(migration, &completed)?;
        Ok(completed)
    }

    /// Apply a single migration through the executor, skipping the
    /// `completed` steps (from [`Self::checked_completed_steps`]).
    ///
    /// Without an executor this fails with
    /// [`MigrationError::ExecutionUnavailable`] instead of returning `Ok`
    /// for work that did not happen.
    async fn apply_migration(
        &self,
        migration: &MigrationFile,
        completed: &[(usize, String)],
    ) -> MigrateResult<()> {
        let Some(executor) = &self.executor else {
            return Err(MigrationError::execution_unavailable(format!(
                "cannot apply migration '{}': no SQL executor is configured on this engine",
                migration.id
            )));
        };

        for (index, step) in migration.steps.iter().enumerate() {
            if completed.iter().any(|(done, _)| *done == index) {
                continue;
            }
            executor.apply_step(migration, index, step).await?;
        }
        Ok(())
    }

    /// Rollback the last migration.
    ///
    /// **Execution is not wired into this engine.** Rolling back fails with
    /// [`MigrationError::ExecutionUnavailable`] before anything is
    /// recorded: the down SQL is never executed and no rollback history is
    /// written for work that did not happen. Dry-run mode only reports what
    /// would happen.
    ///
    /// The event-sourced path (`rollback_with_event`) is intended to become
    /// the primary rollback API once it is implemented; see
    /// [`Self::rollback_with_event`].
    pub async fn rollback(&self) -> MigrateResult<Option<String>> {
        if self.config.dry_run {
            if let Some(last) = self.history.get_last_applied().await? {
                self.refuse_rollback_of_unrun(&last.id).await?;
                return Ok(Some(format!("[DRY RUN] Would rollback: {}", last.id)));
            }
            return Ok(None);
        }

        let _lock = self.history.acquire_lock().await?;

        let last = self.history.get_last_applied().await?;
        if let Some(record) = last {
            self.refuse_rollback_of_unrun(&record.id).await?;
            // Find the migration file
            let files = self.file_manager.list_migrations().await?;
            let migration = files.into_iter().find(|f| f.id == record.id);

            if let Some(m) = migration {
                if m.down_sql.is_empty() {
                    return Err(MigrationError::InvalidMigration(format!(
                        "Migration '{}' has no down migration",
                        m.id
                    )));
                }

                // Execute down migration
                self.rollback_migration(&m).await?;

                // Update history
                self.history.record_rollback(&m.id).await?;

                return Ok(Some(m.id));
            }
        }

        Ok(None)
    }

    /// Fail if `id` is applied only by a baseline or adoption resolution:
    /// prax never ran it, so its `down.sql` must not run either.
    async fn refuse_rollback_of_unrun(&self, id: &str) -> MigrateResult<()> {
        let events = self.event_store.get_events(id).await?;
        refuse_rollback_of_unrun(&events, id)
    }

    /// Rollback a single migration.
    ///
    /// No SQL executor is wired into this engine, so this always fails with
    /// [`MigrationError::ExecutionUnavailable`] instead of returning `Ok`
    /// for work that did not happen. This keeps the record-rollback path in
    /// `rollback` unreachable until a real executor lands.
    async fn rollback_migration(&self, migration: &MigrationFile) -> MigrateResult<()> {
        Err(MigrationError::execution_unavailable(format!(
            "cannot roll back migration '{}': no SQL executor is configured on this engine",
            migration.id
        )))
    }

    /// Create a new migration file from schema changes.
    pub async fn create_migration(
        &self,
        name: &str,
        schema: &prax_schema::Schema,
    ) -> MigrateResult<PathBuf> {
        // Generate diff
        let differ = SchemaDiffer::new(schema.clone());
        let diff = differ.diff()?;

        if diff.is_empty() {
            return Err(MigrationError::NoChanges);
        }

        // Generate SQL
        let sql = self.sql_generator.generate(&diff);

        // Create migration file
        let id = self.file_manager.generate_id();
        let migration = MigrationFile::new(id, name, sql);

        // Write to disk
        let path = self.file_manager.write_migration(&migration).await?;

        Ok(path)
    }

    /// Get migration status.
    ///
    /// V1 → V2 (event sourcing) transition: applied state is derived by
    /// replaying the event log (`MigrationState::from_events`) whenever the
    /// event store contains events. The legacy V1 history repository is
    /// only consulted while the event store is still empty, i.e. before the
    /// first event-sourced migration run.
    ///
    /// Resolutions apply as in [`migrate`](Self::migrate): a skipped migration
    /// is not pending, and a renamed one counts as applied under its recorded id.
    pub async fn status(&self) -> MigrateResult<MigrationStatus> {
        // Resolutions installed without `add` (`with_resolutions`,
        // `resolutions_mut`) are checked before they are used.
        self.resolutions.check_consistency()?;
        let events = self.event_store.get_all_events().await?;
        let files = self.file_manager.list_migrations().await?;
        check_rename_ambiguity(&files, &self.resolutions)?;

        let mut partly_applied = Vec::new();
        let applied: Vec<MigrationRecord> = if events.is_empty() {
            self.history.get_applied().await?
        } else {
            let state = MigrationState::from_events(events);
            partly_applied = partly_applied_in(&state, &files, &self.resolutions);
            state
                .get_applied()
                .into_iter()
                .map(|s| MigrationRecord {
                    id: s.migration_id.clone(),
                    checksum: s.checksum.clone(),
                    applied_at: s
                        .last_applied_at
                        .unwrap_or_else(time::OffsetDateTime::now_utc),
                    duration_ms: 0,
                    rolled_back: false,
                })
                .collect()
        };

        let mut applied = applied;
        applied.sort_by(|a, b| a.id.cmp(&b.id));
        let applied_ids: std::collections::HashSet<_> =
            applied.iter().map(|r| r.id.as_str()).collect();

        // As in `migrate`: skipped migrations are never pending, and a
        // renamed migration is applied, and so listed, under its recorded
        // id.
        let mut pending: Vec<_> = files
            .iter()
            .filter(|f| !self.resolutions.should_skip(&f.id))
            .map(|f| recorded_id(&self.resolutions, f).to_string())
            .filter(|effective| !applied_ids.contains(effective.as_str()))
            .collect();
        pending.sort();

        // As in `migrate`: a changed file is refused unless the change was
        // accepted or a ForceApply makes it pending again.
        let modified = files
            .iter()
            .filter(|f| !self.resolutions.should_skip(&f.id))
            .filter_map(|f| {
                let id = recorded_id(&self.resolutions, f);
                let record = applied.iter().find(|r| r.id == id)?;
                if f.checksum_matches(&record.checksum)
                    || self.accepts_file_checksum(f, &record.checksum)
                    || self.resolutions.is_force_applied(&f.id)
                {
                    return None;
                }
                Some(ModifiedMigration {
                    id: id.to_string(),
                    directory: directory_name(f),
                    expected: record.checksum.clone(),
                    actual: current_checksum_for(f, &record.checksum),
                })
            })
            .collect();

        let total_applied = applied.len();
        let total_pending = pending.len();
        let missing = missing_on_disk(&applied, &files, &self.resolutions);
        let directories = directories_by_id(&files, &self.resolutions);

        Ok(MigrationStatus {
            applied,
            pending,
            total_applied,
            total_pending,
            modified,
            missing,
            directories,
            pending_adoption: None,
            partly_applied,
        })
    }

    /// Create and apply a new migration in development mode.
    ///
    /// **Not yet implemented.** When implemented, this is the event-sourced
    /// create-and-apply path: it will generate a migration from the schema
    /// diff, execute it through a SQL executor, and append an
    /// [`EventType::Applied`](crate::event::EventType::Applied) event to
    /// the event store. Until an executor lands it returns
    /// [`MigrationError::NotImplemented`]; no event is appended and no
    /// history is recorded.
    pub async fn dev(
        &self,
        _name: &str,
        _schema: &prax_schema::Schema,
        _applied_by: Option<String>,
    ) -> MigrateResult<DevResult> {
        Err(MigrationError::not_implemented(
            "dev: event-sourced create-and-apply requires a SQL executor and event append",
        ))
    }

    /// Rollback a migration with event sourcing support.
    ///
    /// **Not yet implemented.** When implemented, this is the event-sourced
    /// rollback path: it will execute the down migration through a SQL
    /// executor and append a
    /// [`EventType::RolledBack`](crate::event::EventType::RolledBack) event
    /// to the event store (a new immutable event — prior events are never
    /// mutated). Until an executor lands it returns
    /// [`MigrationError::NotImplemented`]; no event is appended and no
    /// history is recorded.
    ///
    /// # Arguments
    /// * `migration_id` - Optional specific migration to rollback (defaults to last applied)
    /// * `reason` - Optional reason for the rollback
    /// * `rolled_back_by` - Optional identifier of who performed the rollback
    pub async fn rollback_with_event(
        &self,
        _migration_id: Option<String>,
        _reason: Option<String>,
        _rolled_back_by: Option<String>,
    ) -> MigrateResult<RollbackResult> {
        Err(MigrationError::not_implemented(
            "rollback_with_event: event-sourced rollback requires a SQL executor and event append",
        ))
    }

    /// Get complete migration history from the event store.
    ///
    /// Returns all migration events in chronological order. This includes:
    /// - Applied events: migrations that were successfully applied
    /// - RolledBack events: migrations that were rolled back
    /// - Failed events: migration attempts that failed
    /// - Resolved events: conflict resolutions and checksum updates
    ///
    /// # Returns
    /// Vector of all migration events, ordered by event_id (chronological)
    pub async fn get_migration_history(&self) -> MigrateResult<Vec<MigrationEvent>> {
        self.event_store.get_all_events().await
    }
}

/// `file`'s current checksum for an error that compares it with `recorded`:
/// the SHA-256 form, plus the legacy form when `recorded` is in the legacy
/// form (16 hex digits) and the migration accepts it (no manifest).
pub(crate) fn current_checksum_for(file: &MigrationFile, recorded: &str) -> String {
    let legacy_recorded = recorded.len() == 16 && recorded.bytes().all(|b| b.is_ascii_hexdigit());
    if legacy_recorded && !file.has_manifest {
        format!(
            "{} (legacy form: {})",
            file.checksum,
            crate::file::legacy_checksum(&file.up_sql)
        )
    } else {
        file.checksum.clone()
    }
}

/// The id the history records `file` under: a `Rename` resolution maps its
/// directory's id to the recorded id.
pub(crate) fn recorded_id<'a>(
    resolutions: &'a ResolutionConfig,
    file: &'a MigrationFile,
) -> &'a str {
    resolutions.get_renamed(&file.id).unwrap_or(&file.id)
}

/// The migration files the event log records under `id`: those whose
/// recorded id (see [`recorded_id`]) is `id`. A directory with its own
/// `Rename` is known by its recorded id only, so a rename chain (`b`
/// recorded as `a`, `a` recorded as `z`) is not ambiguous. More than one
/// match means the `Rename` resolutions make `id` ambiguous
/// ([`ambiguous_id_error`]).
///
/// This takes a recorded id. For an id or directory name an operator typed,
/// use [`file_for_input`].
pub(crate) fn files_for_id<'a>(
    files: &'a [MigrationFile],
    resolutions: &ResolutionConfig,
    id: &str,
) -> Vec<&'a MigrationFile> {
    files
        .iter()
        .filter(|f| recorded_id(resolutions, f) == id)
        .collect()
}

/// A migration file's directory name (`{id}_{name}`).
pub(crate) fn directory_name(file: &MigrationFile) -> String {
    format!("{}_{}", file.id, file.name)
}

/// The migration file an operator means by `input`: a directory name or a
/// bare migration id. `Ok(None)` when no file matches.
///
/// - A full directory name (`{id}_{name}`) names that directory exactly,
///   whatever the `Rename` resolutions say about its id.
/// - A bare id names the file recorded under it (see [`files_for_id`]) or,
///   when none is, the file whose directory has that id. When one file is
///   recorded under the id and another directory has it as its own id (a
///   rename chain), the input is ambiguous and refused: the operator must
///   pass the full directory name.
// Operator input is taken by the PostgreSQL runtime only.
#[cfg_attr(not(feature = "postgres"), allow(dead_code))]
pub(crate) fn file_for_input<'a>(
    files: &'a [MigrationFile],
    resolutions: &ResolutionConfig,
    input: &str,
) -> MigrateResult<Option<&'a MigrationFile>> {
    let id = crate::file::normalize_migration_id(input);
    if id != input {
        // A directory name: exact match only.
        return Ok(files.iter().find(|f| directory_name(f) == input));
    }
    let by_recorded = files_for_id(files, resolutions, &id);
    if by_recorded.len() > 1 {
        return Err(ambiguous_id_error(&id, &by_recorded));
    }
    let by_directory = files.iter().find(|f| f.id == id);
    match (by_recorded.first(), by_directory) {
        (Some(recorded), Some(directory)) if !std::ptr::eq(*recorded, directory) => {
            Err(MigrationError::InvalidMigration(format!(
                "migration id '{id}' is ambiguous: directory '{}' is recorded under it (a \
                 Rename resolution in resolutions.toml), and directory '{}' has it as its own \
                 id. Pass the full directory name to choose one",
                directory_name(recorded),
                directory_name(directory)
            )))
        }
        (Some(recorded), _) => Ok(Some(*recorded)),
        (None, directory) => Ok(directory),
    }
}

/// The error for an `id` that several migration files map to.
pub(crate) fn ambiguous_id_error(id: &str, files: &[&MigrationFile]) -> MigrationError {
    let ids: Vec<&str> = files.iter().map(|f| f.id.as_str()).collect();
    MigrationError::InvalidMigration(format!(
        "migration id '{id}' is ambiguous: with the Rename resolutions in \
         resolutions.toml, more than one migration file ({}) maps to it, so their \
         history would be recorded under one id. The configuration is ambiguous; fix \
         the duplicate (correct the Rename entry or rename one of the directories) \
         and try again",
        ids.join(", ")
    ))
}

/// Refuse when any migration's recorded id is ambiguous (see
/// [`files_for_id`]), e.g. a `Rename` whose recorded id is another
/// directory's own id: deploying would conflate the two directories' history.
pub(crate) fn check_rename_ambiguity(
    files: &[MigrationFile],
    resolutions: &ResolutionConfig,
) -> MigrateResult<()> {
    for file in files {
        let id = recorded_id(resolutions, file);
        let matching = files_for_id(files, resolutions, id);
        if matching.len() > 1 {
            return Err(ambiguous_id_error(id, &matching));
        }
    }
    Ok(())
}

/// Refuse to resume `migration` when a step recorded as applied no longer
/// exists or its content changed since it ran.
fn check_completed_steps(
    migration: &MigrationFile,
    completed: &[(usize, String)],
) -> MigrateResult<()> {
    for (index, recorded) in completed {
        let Some(step) = migration.steps.get(*index) else {
            return Err(MigrationError::InvalidMigration(format!(
                "migration '{}' is partially applied, but its applied step {} no longer exists; \
                 only steps that have not been applied may change",
                migration.id,
                index + 1
            )));
        };
        let current = step.checksum();
        if current != *recorded {
            return Err(MigrationError::InvalidMigration(format!(
                "migration '{}' is partially applied, but its applied step {} ('{}') has changed \
                 (recorded checksum {}, current {}); only steps that have not been applied may \
                 change. Restore the step, or revert it by hand and resolve the migration as \
                 rolled back",
                migration.id,
                index + 1,
                step.name(),
                recorded,
                current
            )));
        }
    }
    Ok(())
}

/// Migration status information.
#[derive(Debug)]
pub struct MigrationStatus {
    /// Applied migrations, sorted by id.
    pub applied: Vec<MigrationRecord>,
    /// Pending migrations, sorted, by the id deploy records each under: its
    /// recorded id when a `Rename` resolution renames it, as in
    /// [`applied`](Self::applied), else its directory's id.
    pub pending: Vec<String>,
    /// Total number of applied migrations.
    pub total_applied: usize,
    /// Total number of pending migrations.
    pub total_pending: usize,
    /// Applied migrations whose file changed since they were applied, and
    /// whose change was not accepted: deploy refuses to run while any is
    /// listed ([`MigrationError::ChecksumMismatch`]).
    pub modified: Vec<ModifiedMigration>,
    /// Applied migrations (by recorded id) with no migration directory on
    /// disk, sorted: they cannot be rolled back, and usually mean the wrong
    /// checkout or migrations directory.
    pub missing: Vec<String>,
    /// The directory name (`{id}_{name}`) of each migration on disk, by the
    /// id [`applied`](Self::applied) and [`pending`](Self::pending) list it
    /// under.
    pub directories: std::collections::BTreeMap<String, String>,
    /// The baseline a pending adoption of a legacy tracking table will
    /// record as applied, without running it, on the next deploy (`None`
    /// when there is no adoption to do). It is listed in
    /// [`applied`](Self::applied), as deploy treats it, but nothing is
    /// recorded yet.
    pub pending_adoption: Option<String>,
    /// Pending migrations a failed run applied part of (see
    /// [`MigrationState::partly_applied`]), sorted by id. Each is listed in
    /// [`pending`](Self::pending) too: deploy resumes it after its
    /// completed steps. Rolling back is refused while any is listed.
    pub partly_applied: Vec<PartlyApplied>,
}

/// A migration a failed run applied part of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartlyApplied {
    /// The id the event log records it under.
    pub id: String,
    /// The indices of its steps applied, ascending.
    pub steps_applied: Vec<usize>,
    /// How many steps its file has, when its file is on disk.
    pub total_steps: Option<usize>,
}

impl PartlyApplied {
    /// The zero-based index of the step the next deploy runs first: the
    /// first step not applied.
    pub fn next_step(&self) -> usize {
        (0..)
            .find(|i| !self.steps_applied.contains(i))
            .unwrap_or_default()
    }

    /// `step N of M` (or `step N` when its file is gone), N one-based: the
    /// step that failed, which the next deploy runs first.
    pub fn failed_step_label(&self) -> String {
        let n = self.next_step() + 1;
        match self.total_steps {
            Some(total) => format!("step {n} of {total}"),
            None => format!("step {n}"),
        }
    }
}

/// The migrations in `state` a failed run applied part of, with each one's
/// step count from its file in `files` (matched by recorded id).
pub(crate) fn partly_applied_in(
    state: &MigrationState,
    files: &[MigrationFile],
    resolutions: &ResolutionConfig,
) -> Vec<PartlyApplied> {
    state
        .partly_applied()
        .into_iter()
        .map(|(id, steps_applied)| {
            let total_steps = files
                .iter()
                .find(|f| recorded_id(resolutions, f) == id)
                .map(|f| f.steps.len());
            PartlyApplied {
                id,
                steps_applied,
                total_steps,
            }
        })
        .collect()
}

impl MigrationStatus {
    /// What to show for migration `id`: its directory name when it has one
    /// on disk, else the id.
    pub fn display_name<'a>(&'a self, id: &'a str) -> &'a str {
        self.directories.get(id).map_or(id, String::as_str)
    }
}

/// The applied ids (sorted) with no migration file on disk, a file
/// counting under its own id and under its recorded id. An id a `Removed`
/// resolution acknowledges is not missing.
pub(crate) fn missing_on_disk(
    applied: &[MigrationRecord],
    files: &[MigrationFile],
    resolutions: &ResolutionConfig,
) -> Vec<String> {
    let mut on_disk = std::collections::HashSet::new();
    for file in files {
        on_disk.insert(file.id.as_str());
        on_disk.insert(recorded_id(resolutions, file));
    }
    let mut missing: Vec<String> = applied
        .iter()
        .filter(|r| !on_disk.contains(r.id.as_str()) && !resolutions.is_removed(&r.id))
        .map(|r| r.id.clone())
        .collect();
    missing.sort();
    missing
}

/// The directory name of each migration file not skipped by a resolution,
/// by its recorded id.
pub(crate) fn directories_by_id(
    files: &[MigrationFile],
    resolutions: &ResolutionConfig,
) -> std::collections::BTreeMap<String, String> {
    files
        .iter()
        .filter(|f| !resolutions.should_skip(&f.id))
        .map(|f| (recorded_id(resolutions, f).to_string(), directory_name(f)))
        .collect()
}

/// An applied migration whose file changed since it was applied, without
/// an accepted checksum change (see [`MigrationStatus::modified`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModifiedMigration {
    /// The id the event log records it under (as in
    /// [`MigrationStatus::applied`]).
    pub id: String,
    /// Its directory name, which names it unambiguously for
    /// `prax migrate resolve --checksum` / `PgMigrator::accept_checksum`.
    pub directory: String,
    /// Checksum recorded when it was applied.
    pub expected: String,
    /// The file's current checksum (see [`MigrationError::ChecksumMismatch`]).
    pub actual: String,
}

/// Result of a dev migration operation.
#[derive(Debug)]
pub struct DevResult {
    /// ID of the created/applied migration.
    pub migration_id: String,
    /// Path to the migration file.
    pub migration_path: PathBuf,
    /// Event ID from the event store.
    pub event_id: i64,
    /// Duration in milliseconds.
    pub duration_ms: i64,
    /// Warnings generated during the operation.
    pub warnings: Vec<String>,
}

/// Result of a rollback operation.
#[derive(Debug)]
pub struct RollbackResult {
    /// ID of the rolled back migration.
    pub migration_id: String,
    /// Event ID from the event store.
    pub event_id: i64,
    /// Duration in milliseconds.
    pub duration_ms: i64,
}

/// Warnings for changes that lose data and need `allow_data_loss`.
fn data_loss_warnings(diff: &crate::diff::SchemaDiff) -> Vec<String> {
    let mut warnings = Vec::new();
    if !diff.drop_models.is_empty() {
        warnings.push(format!(
            "Would drop {} tables: {}. Set allow_data_loss=true to proceed.",
            diff.drop_models.len(),
            diff.drop_models.join(", ")
        ));
    }

    for alter in &diff.alter_models {
        if !alter.drop_fields.is_empty() {
            warnings.push(format!(
                "Would drop columns in '{}': {}. Set allow_data_loss=true to proceed.",
                alter.name,
                alter.drop_fields.join(", ")
            ));
        }
    }

    let proceed = "Set allow_data_loss=true to proceed.";
    warnings.extend(
        diff.timescale
            .gated_notes()
            .iter()
            .map(|note| crate::diff::append_sentence(note, proceed)),
    );
    warnings
}

/// Fail if `id` is applied only by a `Resolved` "baseline" or "adopted"
/// event in `events`: prax never ran it, so rolling it back would run its
/// `down.sql` against a schema prax did not build.
pub(crate) fn refuse_rollback_of_unrun(events: &[MigrationEvent], id: &str) -> MigrateResult<()> {
    match crate::state::applied_without_running(events, id) {
        Some(resolution) => Err(MigrationError::InvalidMigration(format!(
            "migration '{id}' was marked applied (resolution: {resolution}), not run; \
             prax never ran it, so it refuses to roll it back"
        ))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    /// A partly applied migration whose applied step changed or is gone is
    /// refused, naming the step one-based (as status and deploy do).
    #[test]
    fn a_changed_applied_step_is_named_one_based() {
        use crate::step::MigrationStep;
        let mut file =
            crate::file::MigrationFile::new("m1", "two", crate::sql::MigrationSql::default());
        file.steps = ["first.sql", "second.sql"]
            .into_iter()
            .map(|name| MigrationStep::Sql {
                name: name.to_string(),
                sql: format!("SELECT '{name}'"),
                transactional: true,
            })
            .collect();
        let changed = super::check_completed_steps(&file, &[(1, "old".to_string())])
            .unwrap_err()
            .to_string();
        assert!(
            changed.contains("its applied step 2 ('second.sql') has changed"),
            "{changed}"
        );
        let gone = super::check_completed_steps(&file, &[(2, "old".to_string())])
            .unwrap_err()
            .to_string();
        assert!(
            gone.contains("its applied step 3 no longer exists"),
            "{gone}"
        );
    }

    /// The refusal names the resolution without an article that would not
    /// fit both "baseline" and "adopted".
    #[test]
    fn rollback_refusal_names_the_resolution() {
        use crate::event::{EventData, EventType, MigrationEvent};
        for resolution in ["adopted", "baseline"] {
            let events = vec![MigrationEvent {
                event_id: 1,
                migration_id: "m1".to_string(),
                event_type: EventType::Resolved,
                event_data: EventData::Resolved {
                    resolution_type: resolution.to_string(),
                    old_checksum: None,
                    new_checksum: None,
                    reason: "r".to_string(),
                    resolved_by: None,
                },
                created_at: time::OffsetDateTime::UNIX_EPOCH,
            }];
            let msg = super::refuse_rollback_of_unrun(&events, "m1")
                .unwrap_err()
                .to_string();
            assert!(
                msg.contains(&format!(
                    "migration 'm1' was marked applied (resolution: {resolution}), not run"
                )),
                "{msg}"
            );
            assert!(!msg.contains("by a '"), "{msg}");
        }
    }

    /// `missing_on_disk` lists applied ids no file has (under its own or its
    /// recorded id); `directories_by_id` names each file's directory by its
    /// recorded id, leaving out skipped ones.
    #[test]
    fn missing_and_directories_follow_recorded_ids() {
        use super::*;
        use crate::resolution::{Resolution, ResolutionConfig};
        let file = |id: &str, name: &str| {
            MigrationFile::new(id, name, crate::sql::MigrationSql::default())
        };
        let record = |id: &str| MigrationRecord {
            id: id.to_string(),
            checksum: String::new(),
            applied_at: time::OffsetDateTime::UNIX_EPOCH,
            duration_ms: 0,
            rolled_back: false,
        };
        let mut resolutions = ResolutionConfig::new();
        resolutions
            .add(Resolution::rename(
                "20240101000000",
                "20240102000000",
                "renumbered",
            ))
            .unwrap();
        resolutions
            .add(Resolution::skip("20240104000000", "not here"))
            .unwrap();
        let files = vec![
            file("20240102000000", "renamed"),
            file("20240103000000", "plain"),
            file("20240104000000", "skipped"),
        ];
        let applied = vec![
            record("20240103000000"),
            record("20240101000000"),
            record("20231231000000"),
            record("20230101000000"),
        ];
        assert_eq!(
            missing_on_disk(&applied, &files, &resolutions),
            ["20230101000000", "20231231000000"]
        );
        let dirs = directories_by_id(&files, &resolutions);
        assert_eq!(
            dirs.get("20240101000000").map(String::as_str),
            Some("20240102000000_renamed")
        );
        assert_eq!(
            dirs.get("20240103000000").map(String::as_str),
            Some("20240103000000_plain")
        );
        assert!(!dirs.contains_key("20240104000000"), "{dirs:?}");

        // A migration whose directory was removed on purpose (squashed) is
        // not missing.
        resolutions
            .add(Resolution::removed("20230101000000", "squashed"))
            .unwrap();
        assert_eq!(
            missing_on_disk(&applied, &files, &resolutions),
            ["20231231000000"]
        );
    }

    #[test]
    fn summaries_are_pluralised() {
        let mut plan = MigrationPlan::empty();
        plan.pending.push(MigrationFile::new(
            "1",
            "a",
            crate::sql::MigrationSql::default(),
        ));
        plan.baselines.push("0".to_string());
        assert_eq!(plan.summary(), "1 pending migration; 1 baseline");
        plan.pending.push(plan.pending[0].clone());
        plan.baselines.push("00".to_string());
        assert_eq!(plan.summary(), "2 pending migrations; 2 baselines");
    }

    use super::*;
    use crate::event::{EventData, EventType};
    use crate::event_store::InMemoryEventStore;
    use crate::file::{compute_checksum, legacy_checksum};
    use crate::history::MigrationLock;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Stub history repository that counts `record_*` calls so tests can
    /// assert nothing was recorded.
    #[derive(Default)]
    struct StubHistory {
        applied: Vec<MigrationRecord>,
        record_applied_calls: Arc<AtomicUsize>,
        record_rollback_calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl MigrationHistoryRepository for StubHistory {
        async fn initialize(&self) -> MigrateResult<()> {
            Ok(())
        }

        async fn get_applied(&self) -> MigrateResult<Vec<MigrationRecord>> {
            Ok(self.applied.clone())
        }

        async fn is_applied(&self, id: &str) -> MigrateResult<bool> {
            Ok(self.applied.iter().any(|r| r.id == id))
        }

        async fn record_applied(
            &self,
            _id: &str,
            _checksum: &str,
            _duration_ms: i64,
        ) -> MigrateResult<()> {
            self.record_applied_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn record_rollback(&self, _id: &str) -> MigrateResult<()> {
            self.record_rollback_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn get_last_applied(&self) -> MigrateResult<Option<MigrationRecord>> {
            Ok(self.applied.iter().rev().find(|r| !r.rolled_back).cloned())
        }

        async fn acquire_lock(&self) -> MigrateResult<MigrationLock> {
            Ok(MigrationLock::new(1, || {}))
        }
    }

    /// Write a well-formed migration directory (`<dir_name>/up.sql` [+ `down.sql`]).
    async fn write_migration(dir: &std::path::Path, dir_name: &str, up: &str, down: &str) {
        let migration_dir = dir.join(dir_name);
        tokio::fs::create_dir_all(&migration_dir).await.unwrap();
        tokio::fs::write(migration_dir.join("up.sql"), up)
            .await
            .unwrap();
        if !down.is_empty() {
            tokio::fs::write(migration_dir.join("down.sql"), down)
                .await
                .unwrap();
        }
    }

    fn applied_record(id: &str) -> MigrationRecord {
        MigrationRecord {
            id: id.to_string(),
            checksum: "abc123".to_string(),
            applied_at: time::OffsetDateTime::now_utc(),
            duration_ms: 1,
            rolled_back: false,
        }
    }

    #[test]
    fn test_config_default() {
        let config = MigrationConfig::default();
        assert_eq!(config.migrations_dir, PathBuf::from("./migrations"));
        assert!(!config.dry_run);
        assert!(!config.allow_data_loss);
        assert!(config.fail_on_checksum_mismatch);
    }

    #[test]
    fn test_config_builder() {
        let config = MigrationConfig::new()
            .migrations_dir("./custom_migrations")
            .resolutions_file("./custom/resolutions.toml")
            .dry_run(true)
            .allow_data_loss(true)
            .fail_on_checksum_mismatch(false);

        assert_eq!(config.migrations_dir, PathBuf::from("./custom_migrations"));
        assert_eq!(
            config.resolutions_file,
            PathBuf::from("./custom/resolutions.toml")
        );
        assert!(config.dry_run);
        assert!(config.allow_data_loss);
        assert!(!config.fail_on_checksum_mismatch);
    }

    #[test]
    fn test_migration_plan_empty() {
        let plan = MigrationPlan::empty();

        assert!(plan.is_empty());
        assert!(!plan.has_blocking_issues());
        assert_eq!(plan.summary(), "No changes to apply");
    }

    #[test]
    fn test_migration_plan_with_pending() {
        let mut plan = MigrationPlan::empty();
        plan.pending.push(MigrationFile {
            path: PathBuf::from("migrations/test"),
            id: "test".to_string(),
            name: "test".to_string(),
            up_sql: "SELECT 1".to_string(),
            down_sql: String::new(),
            checksum: "abc".to_string(),
            steps: Vec::new(),
            baseline: false,
            snapshot: None,
            has_manifest: false,
        });

        assert!(!plan.is_empty());
        assert!(plan.summary().contains("1 pending"));
    }

    #[test]
    fn test_migration_plan_with_unresolved_checksum() {
        let mut plan = MigrationPlan::empty();
        plan.unresolved_checksums.push(ChecksumMismatch {
            migration_id: "test".to_string(),
            expected: "abc".to_string(),
            actual: "xyz".to_string(),
        });

        assert!(plan.has_blocking_issues());
        assert!(plan.summary().contains("UNRESOLVED"));
    }

    #[test]
    fn test_migration_result_summary() {
        let result = MigrationResult {
            applied_count: 3,
            duration_ms: 150,
            applied_migrations: vec!["m1".into(), "m2".into(), "m3".into()],
            baselined_migrations: vec!["b1".into()],
            skipped_migrations: vec!["s1".into(), "s2".into()],
            warnings: Vec::new(),
        };

        assert_eq!(result.total_processed(), 4);
        assert!(result.has_changes());
        assert!(result.summary().contains("3 applied"));
        assert!(result.summary().contains("1 baselined"));
        assert!(result.summary().contains("2 skipped"));
    }

    #[tokio::test]
    async fn test_migrate_fails_with_execution_unavailable_and_records_nothing() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(
            temp.path(),
            "20240101000000_create_users",
            "CREATE TABLE users (id INT);",
            "DROP TABLE users;",
        )
        .await;

        let history = StubHistory::default();
        let applied_calls = history.record_applied_calls.clone();
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::new(config, history, InMemoryEventStore::new());

        let err = engine.migrate().await.unwrap_err();
        assert!(
            matches!(err, MigrationError::ExecutionUnavailable(_)),
            "expected ExecutionUnavailable, got: {err:?}"
        );
        assert_eq!(
            applied_calls.load(Ordering::SeqCst),
            0,
            "record_applied must not be called when execution never happened"
        );
    }

    #[tokio::test]
    async fn test_plan_force_apply_sends_modified_migration_to_pending() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(
            temp.path(),
            "20240101000000_create_users",
            "CREATE TABLE users (id INT);",
            "",
        )
        .await;

        // Applied with a different checksum (file modified since apply), and
        // an unexpired ForceApply resolution: treated as pending again.
        let history = StubHistory {
            applied: vec![applied_record("20240101000000")],
            ..Default::default()
        };
        let mut resolutions = ResolutionConfig::new();
        resolutions
            .add(Resolution::force_apply(
                "20240101000000",
                "Re-apply intentionally modified migration",
            ))
            .unwrap();
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::with_resolutions(
            config,
            history,
            InMemoryEventStore::new(),
            resolutions,
        );
        let plan = engine.plan(&prax_schema::Schema::default()).await.unwrap();

        assert_eq!(plan.pending.len(), 1);
        assert_eq!(plan.pending[0].id, "20240101000000");
        assert!(plan.unresolved_checksums.is_empty());
        assert!(plan.resolved_checksums.is_empty());
    }

    #[tokio::test]
    async fn test_plan_expired_force_apply_lands_in_unresolved_checksums() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(
            temp.path(),
            "20240101000000_create_users",
            "CREATE TABLE users (id INT);",
            "",
        )
        .await;

        let history = StubHistory {
            applied: vec![applied_record("20240101000000")],
            ..Default::default()
        };
        let mut resolutions = ResolutionConfig::new();
        resolutions
            .add(
                Resolution::force_apply("20240101000000", "Expired force apply")
                    .with_expiration(time::OffsetDateTime::now_utc() - time::Duration::hours(1)),
            )
            .unwrap();
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::with_resolutions(
            config,
            history,
            InMemoryEventStore::new(),
            resolutions,
        );
        let plan = engine.plan(&prax_schema::Schema::default()).await.unwrap();

        assert!(plan.pending.is_empty());
        assert!(plan.resolved_checksums.is_empty());
        assert_eq!(plan.unresolved_checksums.len(), 1);
        assert_eq!(plan.unresolved_checksums[0].migration_id, "20240101000000");
        assert!(plan.has_blocking_issues());
        // Both remedies, the PostgreSQL-only one marked as such.
        let warning = plan
            .warnings
            .iter()
            .find(|w| w.contains("modified since it was applied"))
            .expect("a checksum warning");
        assert!(
            warning.contains("by adding an `AcceptChecksum` entry for it to resolutions.toml"),
            "{warning}"
        );
        assert!(
            warning.contains(
                "on PostgreSQL, with `prax migrate resolve --checksum 20240101000000` \
                 (`PgMigrator::accept_checksum`)"
            ),
            "{warning}"
        );
    }

    #[tokio::test]
    async fn test_migrate_force_apply_attempts_application() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(
            temp.path(),
            "20240101000000_create_users",
            "CREATE TABLE users (id INT);",
            "",
        )
        .await;

        // ForceApply falls through to the apply path, which errors honestly
        // with ExecutionUnavailable (no executor is wired into this engine).
        let history = StubHistory {
            applied: vec![applied_record("20240101000000")],
            ..Default::default()
        };
        let mut resolutions = ResolutionConfig::new();
        resolutions
            .add(Resolution::force_apply("20240101000000", "Re-apply"))
            .unwrap();
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::with_resolutions(
            config,
            history,
            InMemoryEventStore::new(),
            resolutions,
        );
        let err = engine.migrate().await.unwrap_err();
        assert!(
            matches!(err, MigrationError::ExecutionUnavailable(_)),
            "expected ExecutionUnavailable, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_migrate_expired_force_apply_errors_checksum_mismatch() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(
            temp.path(),
            "20240101000000_create_users",
            "CREATE TABLE users (id INT);",
            "",
        )
        .await;

        let history = StubHistory {
            applied: vec![applied_record("20240101000000")],
            ..Default::default()
        };
        let mut resolutions = ResolutionConfig::new();
        resolutions
            .add(
                Resolution::force_apply("20240101000000", "Expired force apply")
                    .with_expiration(time::OffsetDateTime::now_utc() - time::Duration::hours(1)),
            )
            .unwrap();
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::with_resolutions(
            config,
            history,
            InMemoryEventStore::new(),
            resolutions,
        );
        let err = engine.migrate().await.unwrap_err();
        assert!(
            matches!(err, MigrationError::ChecksumMismatch { .. }),
            "expected ChecksumMismatch, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn status_honours_skip_and_rename_resolutions() {
        let temp = tempfile::tempdir().unwrap();
        for dir in [
            "20240101000000_a",
            "20240101000001_skipped",
            "20230101000000_renamed",
        ] {
            write_migration(temp.path(), dir, "SELECT 1;", "").await;
        }
        // The directory still carries the old id; history records the new
        // one (`Rename { from_id }` maps the file's id to the recorded id).
        let history = StubHistory {
            applied: vec![
                applied_record("20240101000000"),
                applied_record("20240101000002"),
            ],
            ..Default::default()
        };
        let mut resolutions = ResolutionConfig::new();
        resolutions
            .add(Resolution::skip("20240101000001", "not for this database"))
            .unwrap();
        resolutions
            .add(Resolution::rename(
                "20240101000002",
                "20230101000000",
                "renumbered",
            ))
            .unwrap();
        let engine = MigrationEngine::with_resolutions(
            MigrationConfig::new().migrations_dir(temp.path()),
            history,
            InMemoryEventStore::new(),
            resolutions,
        );
        let status = engine.status().await.unwrap();
        assert!(status.pending.is_empty(), "{:?}", status.pending);
        assert_eq!(status.total_pending, 0);
    }

    /// Resolutions installed by `with_resolutions` / `resolutions_mut`
    /// bypass `add`; the engine checks them before using them, so a
    /// conflicting config makes migrate, plan and status fail loudly.
    #[tokio::test]
    async fn conflicting_resolutions_fail_migrate_plan_and_status() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(temp.path(), "20230101000000_a", "SELECT 1;", "").await;
        let mut engine = MigrationEngine::new(
            MigrationConfig::new().migrations_dir(temp.path()),
            StubHistory::default(),
            InMemoryEventStore::new(),
        );
        let resolutions = engine.resolutions_mut();
        resolutions
            .add(Resolution::rename(
                "20240101000000",
                "20230101000000",
                "renumbered",
            ))
            .unwrap();
        resolutions.resolutions.insert(
            "20230101000000".to_string(),
            Resolution::skip("20230101000000", "bypassing add"),
        );

        let err = engine.migrate_with_lock_held().await.unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );
        let err = engine
            .plan(&prax_schema::Schema::default())
            .await
            .unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );
        let err = engine.status().await.unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );
    }

    /// A `Rename` whose recorded id is another directory's id would record
    /// two directories under one id: migrate, plan and status refuse it,
    /// as `PgMigrator`'s id lookups do.
    #[tokio::test]
    async fn rename_onto_an_existing_directory_id_fails_migrate_plan_and_status() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(temp.path(), "20240101000000_kept", "SELECT 1;", "").await;
        write_migration(temp.path(), "20230101000000_old", "SELECT 2;", "").await;
        let mut resolutions = ResolutionConfig::new();
        resolutions
            .add(Resolution::rename("20240101000000", "20230101000000", "x"))
            .unwrap();
        let engine = MigrationEngine::with_resolutions(
            MigrationConfig::new().migrations_dir(temp.path()),
            StubHistory::default(),
            InMemoryEventStore::new(),
            resolutions,
        );
        let check = |err: MigrationError| {
            let msg = err.to_string();
            assert!(matches!(err, MigrationError::InvalidMigration(_)), "{msg}");
            assert!(msg.contains("ambiguous"), "{msg}");
            assert!(msg.contains("20230101000000, 20240101000000"), "{msg}");
        };
        check(engine.migrate_with_lock_held().await.unwrap_err());
        check(
            engine
                .plan(&prax_schema::Schema::default())
                .await
                .unwrap_err(),
        );
        check(engine.status().await.unwrap_err());
    }

    /// A rename chain (`b` recorded as `a`, `a` recorded as `z`) is not
    /// ambiguous for the event log: a directory with its own `Rename` is
    /// known by its recorded id, so recorded id `a` names only directory
    /// `b`. Operator input is matched by directory name exactly, and a bare
    /// id that is one directory's recorded id and another's own id is
    /// refused rather than silently re-targeted.
    #[tokio::test]
    async fn rename_chain_is_not_ambiguous() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(temp.path(), "20240101000000_b", "SELECT 1;", "").await;
        write_migration(temp.path(), "20230101000000_a", "SELECT 2;", "").await;
        let mut resolutions = ResolutionConfig::new();
        resolutions
            .add(Resolution::rename(
                "20230101000000",
                "20240101000000",
                "b as a",
            ))
            .unwrap();
        resolutions
            .add(Resolution::rename(
                "20220101000000",
                "20230101000000",
                "a as z",
            ))
            .unwrap();
        let files = crate::file::MigrationFileManager::new(temp.path())
            .list_migrations()
            .await
            .unwrap();
        check_rename_ambiguity(&files, &resolutions).unwrap();
        let ids = |id: &str| -> Vec<String> {
            files_for_id(&files, &resolutions, id)
                .iter()
                .map(|f| f.id.clone())
                .collect()
        };
        // By recorded id only.
        assert_eq!(ids("20230101000000"), ["20240101000000"]);
        assert_eq!(ids("20220101000000"), ["20230101000000"]);
        assert!(ids("20240101000000").is_empty());
        assert!(ids("20210101000000").is_empty());

        let input = |input: &str| -> MigrateResult<Option<String>> {
            file_for_input(&files, &resolutions, input).map(|f| f.map(directory_name))
        };
        // A full directory name names that directory, never the one
        // recorded under its id.
        assert_eq!(
            input("20230101000000_a").unwrap().as_deref(),
            Some("20230101000000_a")
        );
        assert_eq!(
            input("20240101000000_b").unwrap().as_deref(),
            Some("20240101000000_b")
        );
        assert_eq!(input("20230101000000_zz").unwrap(), None);
        // A bare id recorded for one directory and the own id of another:
        // refused, naming both.
        let err = input("20230101000000").unwrap_err().to_string();
        assert!(err.contains("ambiguous"), "{err}");
        assert!(err.contains("20240101000000_b"), "{err}");
        assert!(err.contains("20230101000000_a"), "{err}");
        assert!(err.contains("full directory name"), "{err}");
        // Unambiguous bare ids: a recorded id nobody else owns, or a
        // directory id nothing is recorded under.
        assert_eq!(
            input("20220101000000").unwrap().as_deref(),
            Some("20230101000000_a")
        );
        assert_eq!(
            input("20240101000000").unwrap().as_deref(),
            Some("20240101000000_b")
        );
        assert_eq!(input("20210101000000").unwrap(), None);

        let engine = MigrationEngine::with_resolutions(
            MigrationConfig::new().migrations_dir(temp.path()),
            StubHistory::default(),
            InMemoryEventStore::new(),
            resolutions,
        );
        let status = engine.status().await.unwrap();
        assert_eq!(status.total_pending, 2, "{status:?}");
    }

    #[tokio::test]
    async fn migrate_stops_when_the_lock_check_fails() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(temp.path(), "20240101000000_a", "SELECT 1;", "").await;
        let calls = Arc::new(AtomicUsize::new(0));
        let engine = MigrationEngine::new(
            MigrationConfig::new().migrations_dir(temp.path()),
            StubHistory::default(),
            InMemoryEventStore::new(),
        );
        let seen = calls.clone();
        let err = engine
            .migrate_with_lock_check(&move || {
                seen.fetch_add(1, Ordering::SeqCst);
                Err(MigrationError::lock_failed("lock session closed"))
            })
            .await
            .unwrap_err();
        assert!(matches!(err, MigrationError::LockFailed(_)), "{err:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn checksum_mismatch_shows_legacy_form_when_legacy_was_recorded() {
        let temp = tempfile::tempdir().unwrap();
        let up = "CREATE TABLE users (id INT);";
        write_migration(temp.path(), "20240101000000_create_users", up, "").await;
        let run = |checksum: &str| {
            let mut record = applied_record("20240101000000");
            record.checksum = checksum.to_string();
            let history = StubHistory {
                applied: vec![record],
                ..Default::default()
            };
            let config = MigrationConfig::new().migrations_dir(temp.path());
            MigrationEngine::new(config, history, InMemoryEventStore::new())
        };
        let sha = compute_checksum(up);

        // Recorded in the legacy form: both current forms are shown.
        let err = run("0123456789abcdef").migrate().await.unwrap_err();
        let MigrationError::ChecksumMismatch { actual, .. } = &err else {
            panic!("expected ChecksumMismatch, got: {err:?}");
        };
        assert_eq!(
            actual,
            &format!("{sha} (legacy form: {})", legacy_checksum(up))
        );

        // Recorded as SHA-256: only the SHA-256 form.
        let err = run(&"0".repeat(64)).migrate().await.unwrap_err();
        let MigrationError::ChecksumMismatch { actual, .. } = &err else {
            panic!("expected ChecksumMismatch, got: {err:?}");
        };
        assert_eq!(actual, &sha);
    }

    #[tokio::test]
    async fn test_manifest_migration_accepts_own_checksum_but_not_legacy() {
        let temp = tempfile::tempdir().unwrap();
        let up = "CREATE TABLE users (id INT);";
        write_migration(temp.path(), "20240101000000_create_users", up, "").await;
        tokio::fs::write(
            temp.path()
                .join("20240101000000_create_users")
                .join("migration.toml"),
            "[[steps]]\nsql = \"up.sql\"\n",
        )
        .await
        .unwrap();
        let file = MigrationFileManager::new(temp.path())
            .list_migrations()
            .await
            .unwrap()
            .remove(0);
        assert!(file.has_manifest);

        let run = |checksum: String| {
            let mut record = applied_record("20240101000000");
            record.checksum = checksum;
            let history = StubHistory {
                applied: vec![record],
                ..Default::default()
            };
            let config = MigrationConfig::new().migrations_dir(temp.path());
            MigrationEngine::new(config, history, InMemoryEventStore::new())
        };

        run(file.checksum.clone()).migrate().await.unwrap();
        let err = run(legacy_checksum(up)).migrate().await.unwrap_err();
        assert!(
            matches!(err, MigrationError::ChecksumMismatch { .. }),
            "expected ChecksumMismatch, got: {err:?}"
        );
        let plan = run(legacy_checksum(up))
            .plan(&prax_schema::Schema::default())
            .await
            .expect("plan succeeds and reports the mismatch");
        assert_eq!(plan.unresolved_checksums.len(), 1);
        let mismatch = &plan.unresolved_checksums[0];
        assert_eq!(mismatch.migration_id, "20240101000000");
        assert_eq!(mismatch.expected, legacy_checksum(up));
        assert_eq!(mismatch.actual, file.checksum);
        assert!(plan.pending.is_empty());
    }

    #[tokio::test]
    async fn test_migrate_legacy_checksum_record_is_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let up = "CREATE TABLE users (id INT);";
        write_migration(temp.path(), "20240101000000_create_users", up, "").await;
        let mut record = applied_record("20240101000000");
        record.checksum = legacy_checksum(up);
        let history = StubHistory {
            applied: vec![record],
            ..Default::default()
        };
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::new(config, history, InMemoryEventStore::new());
        engine.migrate().await.unwrap();
    }

    #[tokio::test]
    async fn test_plan_legacy_checksum_record_is_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let up = "CREATE TABLE users (id INT);";
        write_migration(temp.path(), "20240101000000_create_users", up, "").await;
        let mut record = applied_record("20240101000000");
        record.checksum = legacy_checksum(up);
        let history = StubHistory {
            applied: vec![record],
            ..Default::default()
        };
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::new(config, history, InMemoryEventStore::new());
        let plan = engine.plan(&prax_schema::Schema::default()).await.unwrap();
        assert!(plan.pending.is_empty());
        assert!(plan.unresolved_checksums.is_empty());
        assert!(plan.resolved_checksums.is_empty());
    }

    #[tokio::test]
    async fn test_changed_content_still_mismatches_in_migrate_and_plan() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(
            temp.path(),
            "20240101000000_create_users",
            "CREATE TABLE users (id INT, name TEXT);",
            "",
        )
        .await;
        let mut record = applied_record("20240101000000");
        record.checksum = legacy_checksum("CREATE TABLE users (id INT);");
        let history = StubHistory {
            applied: vec![record],
            ..Default::default()
        };
        let config = MigrationConfig::new()
            .migrations_dir(temp.path())
            .fail_on_checksum_mismatch(false);
        let engine = MigrationEngine::new(config, history, InMemoryEventStore::new());
        let plan = engine.plan(&prax_schema::Schema::default()).await.unwrap();
        assert_eq!(plan.unresolved_checksums.len(), 1);

        let history = StubHistory {
            applied: engine.history.get_applied().await.unwrap(),
            ..Default::default()
        };
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::new(config, history, InMemoryEventStore::new());
        let err = engine.migrate().await.unwrap_err();
        assert!(
            matches!(err, MigrationError::ChecksumMismatch { .. }),
            "expected ChecksumMismatch, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_legacy_accept_checksum_resolution_is_honoured() {
        let temp = tempfile::tempdir().unwrap();
        let up = "CREATE TABLE users (id INT, name TEXT);";
        write_migration(temp.path(), "20240101000000_create_users", up, "").await;
        let mut record = applied_record("20240101000000");
        record.checksum = "0123456789abcdef".to_string();
        let mk = || StubHistory {
            applied: vec![record.clone()],
            ..Default::default()
        };
        let mut resolutions = ResolutionConfig::new();
        resolutions
            .add(Resolution::accept_checksum(
                "20240101000000",
                "0123456789abcdef",
                legacy_checksum(up),
                "Accepted before SHA-256 checksums",
            ))
            .unwrap();
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::with_resolutions(
            config.clone(),
            mk(),
            InMemoryEventStore::new(),
            resolutions.clone(),
        );
        let plan = engine.plan(&prax_schema::Schema::default()).await.unwrap();
        assert_eq!(plan.resolved_checksums.len(), 1);
        assert!(plan.unresolved_checksums.is_empty());

        let engine =
            MigrationEngine::with_resolutions(config, mk(), InMemoryEventStore::new(), resolutions);
        engine.migrate().await.unwrap();
    }

    #[tokio::test]
    async fn test_rollback_fails_with_execution_unavailable_and_records_nothing() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(
            temp.path(),
            "20240101000000_create_users",
            "CREATE TABLE users (id INT);",
            "DROP TABLE users;",
        )
        .await;

        // V1 history claims the migration is applied; its file has down SQL.
        let history = StubHistory {
            applied: vec![applied_record("20240101000000")],
            ..Default::default()
        };
        let rollback_calls = history.record_rollback_calls.clone();
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::new(config, history, InMemoryEventStore::new());

        let err = engine.rollback().await.unwrap_err();
        assert!(
            matches!(err, MigrationError::ExecutionUnavailable(_)),
            "expected ExecutionUnavailable, got: {err:?}"
        );
        assert_eq!(
            rollback_calls.load(Ordering::SeqCst),
            0,
            "record_rollback must not be called when execution never happened"
        );
    }

    #[tokio::test]
    async fn test_rollback_refuses_adopted_migration_even_in_dry_run() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(
            temp.path(),
            "20240101000000_baseline",
            "CREATE TABLE users (id INT);",
            "DROP TABLE users;",
        )
        .await;
        for dry_run in [true, false] {
            let history = StubHistory {
                applied: vec![applied_record("20240101000000")],
                ..Default::default()
            };
            let events = InMemoryEventStore::new();
            events
                .append_event(
                    "20240101000000",
                    EventType::Resolved,
                    EventData::Resolved {
                        resolution_type: "adopted".to_string(),
                        old_checksum: None,
                        new_checksum: None,
                        reason: "adopted legacy table t (1 entries)".to_string(),
                        resolved_by: None,
                    },
                )
                .await
                .unwrap();
            let config = MigrationConfig::new()
                .migrations_dir(temp.path())
                .dry_run(dry_run);
            let engine = MigrationEngine::new(config, history, events);
            let err = engine.rollback().await.unwrap_err();
            assert!(
                matches!(&err, MigrationError::InvalidMigration(m) if m.contains("adopted")),
                "dry_run={dry_run}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn test_status_prefers_event_store_over_v1_history() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(
            temp.path(),
            "20240101000000_create_users",
            "CREATE TABLE users (id INT);",
            "",
        )
        .await;

        // V1 history is empty, but the event store says the migration applied.
        let event_store = InMemoryEventStore::new();
        event_store
            .append_event(
                "20240101000000",
                EventType::Applied,
                EventData::Applied {
                    checksum: "abc123".to_string(),
                    duration_ms: 1,
                    applied_by: None,
                    up_sql_preview: None,
                    auto_generated: false,
                },
            )
            .await
            .unwrap();

        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::new(config, StubHistory::default(), event_store);

        let status = engine.status().await.unwrap();
        assert_eq!(status.total_applied, 1);
        assert_eq!(status.total_pending, 0);
        assert_eq!(status.applied[0].id, "20240101000000");
    }

    /// Status lists applied migrations by id (not in hash order) and
    /// reports an applied migration whose file changed since it was applied
    /// (unless the change was accepted), naming its directory.
    #[tokio::test]
    async fn status_sorts_applied_and_reports_modified_migrations() {
        let temp = tempfile::tempdir().unwrap();
        let ids = [
            "20240101000005",
            "20240101000001",
            "20240101000009",
            "20240101000003",
            "20240101000007",
        ];
        let event_store = InMemoryEventStore::new();
        for id in ids {
            write_migration(
                temp.path(),
                &format!("{id}_m"),
                &format!("SELECT {};", &id[12..]),
                "",
            )
            .await;
            let file = crate::file::MigrationFileManager::new(temp.path())
                .list_migrations()
                .await
                .unwrap()
                .into_iter()
                .find(|f| f.id == id)
                .unwrap();
            event_store
                .append_event(
                    id,
                    EventType::Applied,
                    EventData::Applied {
                        checksum: file.checksum,
                        duration_ms: 1,
                        applied_by: None,
                        up_sql_preview: None,
                        auto_generated: false,
                    },
                )
                .await
                .unwrap();
        }
        // Two files change after they were applied; one change is accepted.
        write_migration(temp.path(), "20240101000003_m", "SELECT 'changed';", "").await;
        write_migration(temp.path(), "20240101000007_m", "SELECT 'accepted';", "").await;
        let files = crate::file::MigrationFileManager::new(temp.path())
            .list_migrations()
            .await
            .unwrap();
        let accepted = files.iter().find(|f| f.id == "20240101000007").unwrap();
        let events = event_store.get_all_events().await.unwrap();
        let old = events
            .iter()
            .find_map(|e| match (&e.migration_id[..], &e.event_data) {
                ("20240101000007", EventData::Applied { checksum, .. }) => Some(checksum.clone()),
                _ => None,
            })
            .unwrap();
        let mut resolutions = ResolutionConfig::new();
        resolutions
            .add(Resolution::accept_checksum(
                "20240101000007",
                old,
                accepted.checksum.clone(),
                "ok",
            ))
            .unwrap();

        let engine = MigrationEngine::with_resolutions(
            MigrationConfig::new().migrations_dir(temp.path()),
            StubHistory::default(),
            event_store,
            resolutions,
        );
        let status = engine.status().await.unwrap();
        let applied: Vec<&str> = status.applied.iter().map(|r| r.id.as_str()).collect();
        let mut sorted = ids.to_vec();
        sorted.sort();
        assert_eq!(applied, sorted);
        assert_eq!(status.modified.len(), 1, "{:?}", status.modified);
        assert_eq!(status.modified[0].id, "20240101000003");
        assert_eq!(status.modified[0].directory, "20240101000003_m");
    }

    #[tokio::test]
    async fn test_status_falls_back_to_v1_history_when_event_store_empty() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(
            temp.path(),
            "20240101000000_create_users",
            "CREATE TABLE users (id INT);",
            "",
        )
        .await;

        let history = StubHistory {
            applied: vec![applied_record("20240101000000")],
            ..Default::default()
        };
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::new(config, history, InMemoryEventStore::new());

        let status = engine.status().await.unwrap();
        assert_eq!(status.total_applied, 1);
        assert_eq!(status.total_pending, 0);
        assert_eq!(status.applied[0].id, "20240101000000");
    }

    #[tokio::test]
    async fn test_dev_and_rollback_with_event_report_not_implemented() {
        let temp = tempfile::tempdir().unwrap();
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine =
            MigrationEngine::new(config, StubHistory::default(), InMemoryEventStore::new());

        let err = engine
            .dev("test", &prax_schema::Schema::default(), None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MigrationError::NotImplemented(_)),
            "expected NotImplemented, got: {err:?}"
        );

        let err = engine
            .rollback_with_event(None, None, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MigrationError::NotImplemented(_)),
            "expected NotImplemented, got: {err:?}"
        );
    }

    /// Executor that records `(migration_id, step_index)` for each applied
    /// step and fails the step whose index equals `fail_at`.
    #[derive(Default)]
    struct RecordingExecutor {
        calls: std::sync::Mutex<Vec<(String, usize)>>,
        fail_at: Option<usize>,
    }

    #[async_trait::async_trait]
    impl crate::executor::MigrationExecutor for RecordingExecutor {
        async fn apply_step(
            &self,
            migration: &MigrationFile,
            index: usize,
            _step: &crate::step::MigrationStep,
        ) -> MigrateResult<i64> {
            if self.fail_at == Some(index) {
                return Err(MigrationError::other("boom"));
            }
            self.calls
                .lock()
                .unwrap()
                .push((migration.id.clone(), index));
            Ok(0)
        }
    }

    async fn write_manifest_migration(dir: &std::path::Path, dir_name: &str, steps: &[&str]) {
        let migration_dir = dir.join(dir_name);
        tokio::fs::create_dir_all(&migration_dir).await.unwrap();
        let mut manifest = String::new();
        for (i, sql) in steps.iter().enumerate() {
            let name = format!("{i:02}.sql");
            tokio::fs::write(migration_dir.join(&name), sql)
                .await
                .unwrap();
            manifest.push_str(&format!("[[steps]]\nsql = \"{name}\"\n\n"));
        }
        tokio::fs::write(migration_dir.join("migration.toml"), manifest)
            .await
            .unwrap();
    }

    fn step_applied(index: usize, checksum: String) -> EventData {
        EventData::StepApplied {
            step_index: index,
            step_name: format!("{index:02}.sql"),
            checksum,
            duration_ms: 0,
        }
    }

    #[tokio::test]
    async fn test_migrate_with_executor_applies_every_step_and_records() {
        let temp = tempfile::tempdir().unwrap();
        write_manifest_migration(temp.path(), "20240101000000_a", &["S0;", "S1;"]).await;
        write_migration(temp.path(), "20240102000000_b", "S;", "").await;

        let history = StubHistory::default();
        let applied_calls = history.record_applied_calls.clone();
        let executor = Arc::new(RecordingExecutor::default());
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::new(config, history, InMemoryEventStore::new())
            .with_executor(executor.clone());

        let result = engine.migrate().await.unwrap();
        assert_eq!(result.applied_count, 2);
        assert_eq!(
            *executor.calls.lock().unwrap(),
            vec![
                ("20240101000000".to_string(), 0),
                ("20240101000000".to_string(), 1),
                ("20240102000000".to_string(), 0),
            ]
        );
        assert_eq!(applied_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_failed_step_records_nothing_applied() {
        let temp = tempfile::tempdir().unwrap();
        write_manifest_migration(temp.path(), "20240101000000_a", &["S0;", "S1;"]).await;

        let history = StubHistory::default();
        let applied_calls = history.record_applied_calls.clone();
        let executor = Arc::new(RecordingExecutor {
            fail_at: Some(1),
            ..Default::default()
        });
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::new(config, history, InMemoryEventStore::new())
            .with_executor(executor.clone());

        engine.migrate().await.unwrap_err();
        assert_eq!(applied_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_resume_skips_completed_steps() {
        let temp = tempfile::tempdir().unwrap();
        write_manifest_migration(temp.path(), "20240101000000_a", &["S0;", "S1;", "S2;"]).await;

        let event_store = InMemoryEventStore::new();
        event_store
            .append_event(
                "20240101000000",
                EventType::StepApplied,
                step_applied(0, crate::file::compute_checksum("S0;")),
            )
            .await
            .unwrap();

        let executor = Arc::new(RecordingExecutor::default());
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::new(config, StubHistory::default(), event_store)
            .with_executor(executor.clone());

        let result = engine.migrate().await.unwrap();
        assert_eq!(result.applied_count, 1);
        assert_eq!(
            *executor.calls.lock().unwrap(),
            vec![
                ("20240101000000".to_string(), 1),
                ("20240101000000".to_string(), 2),
            ]
        );
    }

    /// A ForceApply re-run of an applied migration that failed part-way
    /// resumes after the steps it completed (its `StepApplied` events since
    /// the migration's last `Applied` event), instead of restarting at
    /// step 0.
    #[tokio::test]
    async fn force_apply_rerun_resumes_after_its_completed_steps() {
        let temp = tempfile::tempdir().unwrap();
        // The file changed after it was applied: ForceApply re-runs it.
        write_manifest_migration(temp.path(), "20240101000000_a", &["S0;", "S1 new;", "S2;"]).await;

        let event_store = InMemoryEventStore::new();
        // The original run: two old steps, then `Applied`.
        for (index, sql) in [(0, "S0;"), (1, "S1;")] {
            event_store
                .append_event(
                    "20240101000000",
                    EventType::StepApplied,
                    step_applied(index, crate::file::compute_checksum(sql)),
                )
                .await
                .unwrap();
        }
        event_store
            .append_event(
                "20240101000000",
                EventType::Applied,
                EventData::Applied {
                    checksum: "old".to_string(),
                    duration_ms: 1,
                    applied_by: None,
                    up_sql_preview: None,
                    auto_generated: false,
                },
            )
            .await
            .unwrap();
        // The failed force re-run completed steps 0 and 1 of the new content.
        for (index, sql) in [(0, "S0;"), (1, "S1 new;")] {
            event_store
                .append_event(
                    "20240101000000",
                    EventType::StepApplied,
                    step_applied(index, crate::file::compute_checksum(sql)),
                )
                .await
                .unwrap();
        }

        let history = StubHistory {
            applied: vec![MigrationRecord {
                checksum: "old".to_string(),
                ..applied_record("20240101000000")
            }],
            ..Default::default()
        };
        let mut resolutions = ResolutionConfig::new();
        resolutions
            .add(Resolution::force_apply("20240101000000", "re-run"))
            .unwrap();
        let executor = Arc::new(RecordingExecutor::default());
        let engine = MigrationEngine::with_resolutions(
            MigrationConfig::new().migrations_dir(temp.path()),
            history,
            event_store,
            resolutions,
        )
        .with_executor(executor.clone());

        let result = engine.migrate().await.unwrap();
        assert_eq!(result.applied_count, 1);
        assert_eq!(
            *executor.calls.lock().unwrap(),
            vec![("20240101000000".to_string(), 2)]
        );
    }

    #[tokio::test]
    async fn test_resume_refuses_when_completed_step_changed() {
        let temp = tempfile::tempdir().unwrap();
        write_manifest_migration(temp.path(), "20240101000000_a", &["S0 changed;", "S1;"]).await;

        let event_store = InMemoryEventStore::new();
        event_store
            .append_event(
                "20240101000000",
                EventType::StepApplied,
                step_applied(0, crate::file::compute_checksum("S0;")),
            )
            .await
            .unwrap();

        let history = StubHistory::default();
        let applied_calls = history.record_applied_calls.clone();
        let executor = Arc::new(RecordingExecutor::default());
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine =
            MigrationEngine::new(config, history, event_store).with_executor(executor.clone());

        let err = engine.migrate().await.unwrap_err();
        match &err {
            MigrationError::InvalidMigration(msg) => {
                assert!(msg.contains("20240101000000"), "{msg}");
                assert!(msg.contains("00.sql"), "{msg}");
            }
            other => panic!("expected InvalidMigration, got {other:?}"),
        }
        assert!(executor.calls.lock().unwrap().is_empty());
        assert_eq!(applied_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_resume_gate_runs_before_any_migration_is_applied() {
        let temp = tempfile::tempdir().unwrap();
        // The first migration is clean; the second has an edited applied step.
        write_migration(temp.path(), "20240101000000_a", "S;", "").await;
        write_manifest_migration(temp.path(), "20240102000000_b", &["S0 changed;", "S1;"]).await;

        let event_store = InMemoryEventStore::new();
        event_store
            .append_event(
                "20240102000000",
                EventType::StepApplied,
                step_applied(0, crate::file::compute_checksum("S0;")),
            )
            .await
            .unwrap();

        let history = StubHistory::default();
        let applied_calls = history.record_applied_calls.clone();
        let executor = Arc::new(RecordingExecutor::default());
        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine =
            MigrationEngine::new(config, history, event_store).with_executor(executor.clone());

        let err = engine.migrate().await.unwrap_err();
        assert!(
            matches!(err, MigrationError::InvalidMigration(_)),
            "{err:?}"
        );
        assert!(executor.calls.lock().unwrap().is_empty());
        assert_eq!(applied_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_dry_run_applies_the_resume_gate() {
        let temp = tempfile::tempdir().unwrap();
        write_manifest_migration(temp.path(), "20240101000000_a", &["S0 changed;", "S1;"]).await;

        let event_store = InMemoryEventStore::new();
        event_store
            .append_event(
                "20240101000000",
                EventType::StepApplied,
                step_applied(0, crate::file::compute_checksum("S0;")),
            )
            .await
            .unwrap();

        let config = MigrationConfig::new()
            .migrations_dir(temp.path())
            .dry_run(true);
        let engine = MigrationEngine::new(config, StubHistory::default(), event_store);

        let err = engine.migrate().await.unwrap_err();
        assert!(
            matches!(err, MigrationError::InvalidMigration(_)),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn test_migrate_with_lock_held_does_not_acquire_lock() {
        let temp = tempfile::tempdir().unwrap();
        write_migration(temp.path(), "20240101000000_a", "S;", "").await;

        /// History whose lock always fails.
        struct NoLockHistory(StubHistory);

        #[async_trait::async_trait]
        impl MigrationHistoryRepository for NoLockHistory {
            async fn initialize(&self) -> MigrateResult<()> {
                self.0.initialize().await
            }
            async fn get_applied(&self) -> MigrateResult<Vec<MigrationRecord>> {
                self.0.get_applied().await
            }
            async fn is_applied(&self, id: &str) -> MigrateResult<bool> {
                self.0.is_applied(id).await
            }
            async fn record_applied(&self, id: &str, c: &str, d: i64) -> MigrateResult<()> {
                self.0.record_applied(id, c, d).await
            }
            async fn record_rollback(&self, id: &str) -> MigrateResult<()> {
                self.0.record_rollback(id).await
            }
            async fn get_last_applied(&self) -> MigrateResult<Option<MigrationRecord>> {
                self.0.get_last_applied().await
            }
            async fn acquire_lock(&self) -> MigrateResult<MigrationLock> {
                Err(MigrationError::lock_failed("no lock here"))
            }
        }

        let config = MigrationConfig::new().migrations_dir(temp.path());
        let engine = MigrationEngine::new(
            config,
            NoLockHistory(StubHistory::default()),
            InMemoryEventStore::new(),
        )
        .with_executor(Arc::new(RecordingExecutor::default()));

        assert!(matches!(
            engine.migrate().await.unwrap_err(),
            MigrationError::LockFailed(_)
        ));
        let result = engine.migrate_with_lock_held().await.unwrap();
        assert_eq!(result.applied_count, 1);
    }

    #[test]
    fn test_data_loss_warnings_report_gated_timescale_changes() {
        use crate::diff::SchemaDiff;
        use crate::timescale::{TimescaleChange, TimescaleChangeKind};

        let mut diff = SchemaDiff::default();
        diff.timescale.changes.push(TimescaleChange::gated(
            TimescaleChangeKind::ReplaceRetentionPolicy {
                table: "Metric".into(),
                old: None,
                new: None,
            },
            "Adding retention to \"Metric\" drops old chunks".into(),
        ));
        let warnings = data_loss_warnings(&diff);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("allow_data_loss=true"), "{warnings:?}");
        assert!(warnings[0].contains("drops old chunks"), "{warnings:?}");
    }
}
