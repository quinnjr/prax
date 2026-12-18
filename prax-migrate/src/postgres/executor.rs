//! [`PgExecutor`]: runs migration steps on PostgreSQL.
//!
//! # Transactional steps
//!
//! A transactional step runs inside one transaction together with its
//! `StepApplied` event: `SET LOCAL lock_timeout`, the step, then the event
//! append. Either all of it commits or none of it does, so a failed or
//! interrupted step leaves no partial schema and no event.
//!
//! # Non-transactional steps
//!
//! A step with `transactional = false` (e.g. `CREATE INDEX CONCURRENTLY`)
//! runs on a dedicated session whose `lock_timeout` is set at connect time.
//! Its `StepApplied` event is appended only after the step succeeds, in a
//! separate statement. A crash between the two, or a failure part-way
//! through a multi-statement step, leaves the step's effects without an
//! event, and the next deploy runs the step again. **Non-transactional steps
//! must therefore be idempotent** (`IF NOT EXISTS`, `IF EXISTS`, ...).
//! `DropLegacy` steps are, since every drop uses `IF EXISTS`.
//!
//! A non-transactional SQL step runs as a single simple-protocol query.
//! Postgres runs a multi-statement query string in an implicit transaction,
//! so statements that refuse to run in a transaction block (`CREATE INDEX
//! CONCURRENTLY`, `VACUUM`, ...) must be the only statement in their step.
//!
//! **A failed non-transactional step is never retried**, whatever its
//! SQLSTATE: deploy records one `Failed` event and returns the error (its
//! SQLSTATE kept). Nothing rolled the step back, so it may have left
//! partial effects that a retry would build on. In particular, a failed
//! `CREATE INDEX CONCURRENTLY` leaves an `INVALID` index behind; a retry (or
//! the next deploy) then fails with "already exists", or, with `IF NOT
//! EXISTS`, succeeds while keeping the invalid index. Check
//! `pg_index.indisvalid` and drop such an index by hand before re-deploying;
//! the error says so. `CREATE INDEX CONCURRENTLY` also waits for every
//! transaction in the database older than itself, so a long-running
//! transaction elsewhere can make it hit `lock_timeout`.
//!
//! # Lock-timeout retry
//!
//! When an attempt at a **transactional** step (or a rollback) fails with a
//! retryable SQLSTATE ([`is_retryable_sql_state`]) it is retried after
//! `backoff`, up to `retries` more times; its transaction rolled back, so
//! the retry starts from a clean slate. Every failed attempt appends a
//! `Failed` event on its own connection, outside the rolled-back
//! transaction, so the failure history persists.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use prax_postgres::{PgConfig, PgEngine, PgPoolBuilder};
use prax_query::QueryError;
use prax_query::traits::{BoxFuture, QueryEngine};

use crate::error::{MigrateResult, MigrationError};
use crate::event::{EventData, EventType};
use crate::event_store::MigrationEventStore;
use crate::executor::MigrationExecutor;
use crate::file::MigrationFile;
use crate::retry::{LockRetryPolicy, is_retryable_sql_state};
use crate::step::MigrationStep;

use super::store::PgMigrationStore;

/// A Rust data step: an async function run with the step's engine.
///
/// For a transactional step the engine is bound to the step's transaction,
/// so everything the function does commits or rolls back with the step's
/// `StepApplied` event. Return an error to roll back. `?` on a
/// [`QueryError`] keeps its SQLSTATE, so lock timeouts inside the function
/// are retried like those of SQL steps.
pub type DataStepFn =
    Arc<dyn for<'a> Fn(&'a PgEngine) -> BoxFuture<'a, MigrateResult<()>> + Send + Sync>;

/// Longest SQL text kept in a `Failed` / `RolledBack` event preview.
const PREVIEW_CHARS: usize = 500;

fn preview(sql: &str) -> String {
    sql.chars().take(PREVIEW_CHARS).collect()
}

/// Runs migration steps on PostgreSQL. See the module docs.
pub(crate) struct PgExecutor {
    store: PgMigrationStore,
    config: PgConfig,
    policy: LockRetryPolicy,
    data_steps: Arc<HashMap<String, DataStepFn>>,
}

impl PgExecutor {
    pub(crate) fn new(
        store: PgMigrationStore,
        config: PgConfig,
        policy: LockRetryPolicy,
        data_steps: Arc<HashMap<String, DataStepFn>>,
    ) -> Self {
        Self {
            store,
            config,
            policy,
            data_steps,
        }
    }

    /// Run `attempt` until it succeeds, fails with a non-retryable error, or
    /// the policy's retries run out. Every failure appends a `Failed` event
    /// for `migration_id` outside any transaction.
    ///
    /// If that append itself fails (the database is likely unreachable),
    /// retrying stops and the attempt's error is returned.
    async fn with_retry<T, F, Fut>(
        &self,
        migration_id: &str,
        sql_preview: Option<String>,
        attempt: F,
    ) -> MigrateResult<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = MigrateResult<T>>,
    {
        self.with_retries(self.policy.retries, migration_id, sql_preview, attempt)
            .await
    }

    /// [`with_retry`](Self::with_retry) with at most `retries` retries
    /// (0: a single attempt, still recorded as `Failed` when it fails).
    async fn with_retries<T, F, Fut>(
        &self,
        retries: u32,
        migration_id: &str,
        sql_preview: Option<String>,
        mut attempt: F,
    ) -> MigrateResult<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = MigrateResult<T>>,
    {
        let mut retries_left = retries;
        loop {
            let err = match attempt().await {
                Ok(value) => {
                    return Ok(value);
                }
                Err(err) => err,
            };
            let recorded = self
                .store
                .append_event(
                    migration_id,
                    EventType::Failed,
                    EventData::Failed {
                        error: err.to_string(),
                        attempted_by: None,
                        sql_preview: sql_preview.clone(),
                    },
                )
                .await;
            if let Err(_record_err) = recorded {
                #[cfg(feature = "tracing")]
                tracing::warn!(
                    migration = migration_id,
                    error = %_record_err,
                    "could not record failed migration attempt"
                );
                return Err(err);
            }
            if retries_left == 0 || !is_retryable_sql_state(err.sqlstate()) {
                return Err(err);
            }
            retries_left -= 1;
            tokio::time::sleep(self.policy.backoff).await;
        }
    }

    /// Run `body` with a transaction-bound engine; see [`in_transaction`].
    async fn in_transaction<T, F, Fut>(&self, body: F) -> MigrateResult<T>
    where
        T: Send,
        F: FnOnce(PgEngine) -> Fut + Send,
        Fut: Future<Output = MigrateResult<T>> + Send,
    {
        in_transaction(self.store.engine(), body).await
    }

    /// Run the body of `step` on `engine`.
    async fn run_step(
        &self,
        engine: &PgEngine,
        migration: &MigrationFile,
        step: &MigrationStep,
    ) -> MigrateResult<()> {
        if let MigrationStep::Rust { name, .. } = step {
            let f = self.data_steps.get(name).ok_or_else(|| {
                MigrationError::RustStepNeedsApplication {
                    migration_id: migration.id.clone(),
                    step_name: name.clone(),
                }
            })?;
            f(engine).await?;
            return Ok(());
        }
        // `Sql` and `DropLegacy` steps: one batch (shared with the shadow
        // database, which runs steps the same way).
        if let Some(sql) = step.sql_batch()
            && !sql.is_empty()
        {
            engine.batch_execute(&sql).await?;
        }
        Ok(())
    }

    fn step_applied(index: usize, step: &MigrationStep, duration_ms: i64) -> EventData {
        EventData::StepApplied {
            step_index: index,
            step_name: step.name().to_string(),
            checksum: step.checksum(),
            duration_ms,
        }
    }

    /// One attempt at a transactional step: the step and its event commit
    /// together.
    async fn attempt_transactional(
        &self,
        migration: &MigrationFile,
        index: usize,
        step: &MigrationStep,
    ) -> MigrateResult<i64> {
        let lock_timeout = self.policy.lock_timeout_sql();
        self.in_transaction(|tx| async move {
            let start = Instant::now();
            tx.batch_execute(&lock_timeout).await?;
            self.run_step(&tx, migration, step).await?;
            let duration_ms = start.elapsed().as_millis() as i64;
            self.store
                .append_in(
                    &tx,
                    &migration.id,
                    EventType::StepApplied,
                    Self::step_applied(index, step, duration_ms),
                )
                .await?;
            Ok(duration_ms)
        })
        .await
    }

    /// A single-connection engine whose session has `lock_timeout` set at
    /// connect time, for non-transactional steps.
    async fn session_engine(&self) -> MigrateResult<PgEngine> {
        let mut config = self.config.clone();
        config.options.retain(|(key, _)| key != "lock_timeout");
        config.options.push((
            "lock_timeout".to_string(),
            format!("{}ms", self.policy.timeout_ms()),
        ));
        let pool = PgPoolBuilder::new()
            .config(config)
            .max_connections(1)
            .build()
            .await
            .map_err(|e| MigrationError::Database(format!("connect for migration step: {e}")))?;
        Ok(PgEngine::new(pool))
    }

    /// One attempt at a non-transactional step: the step runs on its own
    /// session, then its event is appended separately.
    async fn attempt_non_transactional(
        &self,
        migration: &MigrationFile,
        index: usize,
        step: &MigrationStep,
    ) -> MigrateResult<i64> {
        let engine = self.session_engine().await?;
        let start = Instant::now();
        let outcome = self.run_step(&engine, migration, step).await;
        engine.pool().close();
        outcome?;
        let duration_ms = start.elapsed().as_millis() as i64;
        self.store
            .append_event(
                &migration.id,
                EventType::StepApplied,
                Self::step_applied(index, step, duration_ms),
            )
            .await?;
        Ok(duration_ms)
    }

    /// Roll back `migration` by running its down SQL and appending its
    /// `RolledBack` event in one transaction, with the same lock-timeout
    /// retry as steps.
    pub(crate) async fn rollback(
        &self,
        migration: &MigrationFile,
        checksum: &str,
        parent_event_id: i64,
        options: &super::RollbackOptions,
    ) -> MigrateResult<()> {
        let down_preview = preview(&migration.down_sql);
        let lock_timeout = self.policy.lock_timeout_sql();
        self.with_retry(&migration.id, Some(down_preview.clone()), || {
            let lock_timeout = lock_timeout.clone();
            let down_preview = down_preview.clone();
            self.in_transaction(move |tx| async move {
                let start = Instant::now();
                tx.batch_execute(&lock_timeout).await?;
                tx.batch_execute(&migration.down_sql).await?;
                self.store
                    .append_in(
                        &tx,
                        &migration.id,
                        EventType::RolledBack,
                        EventData::RolledBack {
                            checksum: checksum.to_string(),
                            duration_ms: start.elapsed().as_millis() as i64,
                            rolled_back_by: options.user.clone(),
                            reason: options.reason.clone(),
                            parent_event_id,
                            down_sql_preview: Some(down_preview),
                        },
                    )
                    .await?;
                Ok(())
            })
        })
        .await
    }
}

#[async_trait]
impl MigrationExecutor for PgExecutor {
    async fn apply_step(
        &self,
        migration: &MigrationFile,
        index: usize,
        step: &MigrationStep,
    ) -> MigrateResult<i64> {
        let sql_preview = match step {
            MigrationStep::Sql { sql, .. } => Some(preview(sql)),
            MigrationStep::Rust { .. } | MigrationStep::DropLegacy { .. } => None,
        };
        let wrap = |cause: MigrationError| MigrationError::StepFailed {
            migration_id: migration.id.clone(),
            step_index: index,
            step_name: step.name().to_string(),
            cause: Box::new(crate::error::with_step_hint(cause)),
        };
        if step.transactional() {
            return self
                .with_retry(&migration.id, sql_preview, || async {
                    self.attempt_transactional(migration, index, step)
                        .await
                        .map_err(wrap)
                })
                .await;
        }
        // Never retried: nothing rolled the failed attempt back (see the
        // module docs).
        self.with_retries(0, &migration.id, sql_preview, || async {
            self.attempt_non_transactional(migration, index, step)
                .await
                .map_err(|e| non_transactional_failure(e, &migration.id, index, step.name()))
        })
        .await
    }
}

/// Guidance appended to the error of a failed non-transactional step.
const NON_TRANSACTIONAL_HINT: &str = "(non-transactional step: not retried, and \
    not rolled back, so it may have left partial effects. A failed CREATE INDEX \
    CONCURRENTLY leaves an INVALID index: find it with `SELECT indexrelid::regclass \
    FROM pg_index WHERE NOT indisvalid` (pg_index.indisvalid) and drop it before \
    deploying again)";

/// The error of non-transactional step `step_index` (`step_name`) of
/// `migration_id`: a lost connection (unreachable, or a session the server
/// ended) is [`MigrationError::ConnectionLostInStep`], which is not
/// recoverable since the step may have partly run; anything else is
/// [`MigrationError::StepFailed`], a SQL error's message carrying
/// [`NON_TRANSACTIONAL_HINT`] (its SQLSTATE kept).
fn non_transactional_failure(
    err: MigrationError,
    migration_id: &str,
    step_index: usize,
    step_name: &str,
) -> MigrationError {
    let lost = matches!(
        err,
        MigrationError::ConnectionLost(_) | MigrationError::ConnectionFailed(_)
    ) || err
        .sqlstate()
        .is_some_and(crate::error::is_session_ended_sqlstate);
    if lost {
        let message = match err {
            MigrationError::ConnectionLost(m) | MigrationError::ConnectionFailed(m) => m,
            other => other.to_string(),
        };
        return MigrationError::ConnectionLostInStep {
            message,
            migration_id: migration_id.to_string(),
            step_index,
            step_name: step_name.to_string(),
        };
    }
    let cause = match crate::error::with_step_hint(err) {
        MigrationError::Sql { message, sqlstate } => MigrationError::Sql {
            message: format!("{message} {NON_TRANSACTIONAL_HINT}"),
            sqlstate,
        },
        other => other,
    };
    MigrationError::StepFailed {
        migration_id: migration_id.to_string(),
        step_index,
        step_name: step_name.to_string(),
        cause: Box::new(cause),
    }
}

/// Run `body` with an engine bound to a new transaction on `engine`. The
/// transaction commits only when `body` returns `Ok`; its error is returned
/// intact. `body` must not keep the engine beyond its own future.
pub(super) async fn in_transaction<T, F, Fut>(engine: &PgEngine, body: F) -> MigrateResult<T>
where
    T: Send,
    F: FnOnce(PgEngine) -> Fut + Send,
    Fut: Future<Output = MigrateResult<T>> + Send,
{
    // `PgEngine::transaction` speaks `QueryError`; park the real error
    // here and hand it a sentinel to trigger the rollback.
    let failure: Mutex<Option<MigrationError>> = Mutex::new(None);
    let failure_ref = &failure;
    let outcome = engine
        .transaction(move |tx| async move {
            match body(tx).await {
                Ok(value) => Ok(value),
                Err(err) => {
                    *failure_ref.lock().unwrap_or_else(|p| p.into_inner()) = Some(err);
                    Err(QueryError::internal("migration step failed; rolled back"))
                }
            }
        })
        .await;
    let parked = failure.into_inner().unwrap_or_else(|p| p.into_inner());
    match (outcome, parked) {
        (Ok(value), _) => Ok(value),
        (Err(_), Some(err)) => Err(err),
        // BEGIN, COMMIT or connection checkout failed.
        (Err(err), None) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Losing the connection while a non-transactional step runs is not
    /// recoverable by retrying: the step may have partly run. The error
    /// names the step; a transactional step's lost connection stays
    /// recoverable.
    #[test]
    fn a_connection_lost_in_a_non_transactional_step_is_not_recoverable() {
        let lost = [
            MigrationError::ConnectionLost("reset".into()),
            MigrationError::ConnectionFailed("reset".into()),
            MigrationError::Sql {
                message: "terminating connection".into(),
                sqlstate: Some("57P01".into()),
            },
        ];
        for err in lost {
            let err = non_transactional_failure(err, "20260101000000", 2, "index");
            assert!(
                matches!(
                    &err,
                    MigrationError::ConnectionLostInStep { step_index: 2, .. }
                ),
                "{err:?}"
            );
            assert!(!err.is_recoverable(), "{err:?}");
            let msg = err.to_string();
            assert!(msg.contains("20260101000000"), "{msg}");
            assert!(msg.contains("'index'"), "{msg}");
            // One-based: index 2 is the third step.
            assert!(msg.contains("step 3 ('index')"), "{msg}");
            assert!(msg.contains("partly run"), "{msg}");
        }
        let other = non_transactional_failure(
            MigrationError::Sql {
                message: "boom".into(),
                sqlstate: Some("42P01".into()),
            },
            "20260101000000",
            2,
            "index",
        );
        assert!(
            matches!(other, MigrationError::StepFailed { .. }),
            "{other:?}"
        );
        assert!(MigrationError::ConnectionLost("x".into()).is_recoverable());
    }
}
