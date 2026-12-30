//! Adoption of a legacy tracking table on PostgreSQL.
//!
//! See [`crate::adopt`] for the idea. Here: detection, verification and the
//! adoption transaction, run by [`PgMigrator`](super::PgMigrator) under its
//! advisory lock before the event log is initialised.
//!
//! Detection reads only `pg_catalog` entries of the migrator's own schema,
//! so a tracking table in another schema never counts, and the answer does
//! not depend on column privileges. Verification runs every verifier in a
//! `READ ONLY` transaction. Adoption itself runs no
//! DDL other than renaming the legacy table and creating the event log.

use std::sync::Arc;

use async_trait::async_trait;
use prax_postgres::PgEngine;
use prax_query::row::{FromRow, RowError, RowRef};
use prax_query::traits::{Model, QueryEngine};
use time::OffsetDateTime;

use crate::adopt::{AdoptionConfig, config_problems, entry_set_problems};
use crate::bootstrap::TrackingTableShape;
use crate::error::{MigrateResult, MigrationError};
use crate::event::{EventData, EventType};
use crate::event_store::MigrationEventStore;
use crate::file::MigrationFile;
use crate::retry::{LockRetryPolicy, is_retryable_sql_state};

use super::catalog::READ_COMMITTED;
use super::executor::in_transaction;
use super::store::{PgMigrationStore, quote_ident};

/// Checks, before adoption, that the database really is what the baseline
/// migration describes.
///
/// Verifiers run in a `READ ONLY` transaction whose `search_path` starts with
/// the migrator's schema, so `config.legacy_table` resolves unqualified to
/// the table being adopted. They must only read.
#[async_trait]
pub trait AdoptionVerifier: Send + Sync {
    /// Problems found; empty means the database may be adopted.
    ///
    /// Adopting calls it twice: before anything is changed, and again with
    /// the legacy table locked. Read through `engine`: another connection
    /// would wait for that lock.
    async fn verify(
        &self,
        engine: &PgEngine,
        config: &AdoptionConfig,
        baseline: &MigrationFile,
    ) -> MigrateResult<Vec<String>>;
}

/// The legacy table's `key_column` values must equal
/// `config.expected_entries` exactly: none missing, none extra, no
/// duplicates and no `NULL`s. Always runs, before any other verifier.
pub struct EntrySetVerifier;

/// Row shape for reading legacy keys.
struct KeyRow(Option<String>);

impl Model for KeyRow {
    const MODEL_NAME: &'static str = "LegacyTrackingEntry";
    const TABLE_NAME: &'static str = "legacy";
    const PRIMARY_KEY: &'static [&'static str] = &["key"];
    const COLUMNS: &'static [&'static str] = &["key"];
}

impl FromRow for KeyRow {
    fn from_row(row: &impl RowRef) -> Result<Self, RowError> {
        Ok(KeyRow(row.get_string_opt("key")?))
    }
}

/// Every `key_column` value of `table` (any expression naming a table).
async fn read_keys(
    engine: &PgEngine,
    table: &str,
    key_column: &str,
) -> MigrateResult<Vec<Option<String>>> {
    let sql = format!(
        "SELECT ({})::text AS key FROM {table}",
        quote_ident(key_column)
    );
    let rows: Vec<KeyRow> = engine
        .query_many(&sql, Vec::new())
        .await
        .map_err(MigrationError::from)?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

#[async_trait]
impl AdoptionVerifier for EntrySetVerifier {
    async fn verify(
        &self,
        engine: &PgEngine,
        config: &AdoptionConfig,
        _baseline: &MigrationFile,
    ) -> MigrateResult<Vec<String>> {
        let keys = read_keys(
            engine,
            &quote_ident(&config.legacy_table),
            &config.key_column,
        )
        .await?;
        Ok(entry_set_problems(config, &keys))
    }
}

/// What the migrator must do about legacy adoption before it may use the
/// event log.
pub(super) enum AdoptionPlan {
    /// Nothing to adopt: initialise the event log as usual.
    Nothing,
    /// A verified legacy table to adopt.
    Adopt {
        /// The migration to record as adopted.
        baseline: Box<MigrationFile>,
        /// Entries in the legacy table at verification time.
        entries: usize,
    },
}

/// The remedy for an unconfigured legacy tracking table, as the library
/// states it. A front end with its own way to configure adoption (the CLI's
/// `[migrate.adopt]`) replaces this text in the error's message.
pub const CONFIGURE_ADOPTION_HINT: &str =
    "Configure adoption (`PgMigratorBuilder::adoption`) to take it over";

fn refuse(msg: String) -> MigrationError {
    MigrationError::InvalidMigration(msg)
}

/// The refusal of V1 table `table`, with the upgrade to run
/// ([`Bootstrap::migration_instructions_for`]). A V1 table configured as
/// the legacy table must also leave the adoption configuration.
///
/// [`Bootstrap::migration_instructions_for`]: crate::Bootstrap::migration_instructions_for
fn v1_refusal(store: &PgMigrationStore, table: &str) -> MigrationError {
    let adoption = if table == store.table() {
        ""
    } else {
        " Remove it from the adoption configuration as well."
    };
    refuse(format!(
        "table {} is a prax V1 migration table (it has a boolean `rolled_back` column).{adoption} \
         {}",
        store.qualify(table),
        crate::Bootstrap::migration_instructions_for(store.schema(), table, store.table())
    ))
}

/// Decide, read-only, whether the migrator's schema holds a legacy table to
/// adopt, and verify it. Errors when the database must not be touched: an
/// unconfigured or unrecognised tracking table, a V1 table, a legacy table
/// next to an event log that does not record its adoption, or any verifier
/// problem (all problems are listed).
pub(super) async fn plan_adoption(
    store: &PgMigrationStore,
    files: &[MigrationFile],
    config: Option<&AdoptionConfig>,
    verifiers: &[Arc<dyn AdoptionVerifier>],
) -> MigrateResult<AdoptionPlan> {
    let log_table = store.table();
    let legacy_in_log_slot = config.is_some_and(|c| c.legacy_table == log_table);
    let log_shape = TrackingTableShape::classify(
        &store.table_columns(log_table).await?,
        config
            .filter(|_| legacy_in_log_slot)
            .map(|c| c.key_column.as_str()),
    );

    let (event_log, mut legacy) = match log_shape {
        TrackingTableShape::Absent => (false, false),
        TrackingTableShape::EventLog => (true, false),
        TrackingTableShape::V1 => {
            return Err(v1_refusal(store, log_table));
        }
        TrackingTableShape::Keyed => (false, true),
        TrackingTableShape::Unknown => {
            let table = store.qualify(log_table);
            return Err(refuse(match config {
                None => format!(
                    "table {table} exists but is not a prax migration event log; \
                     it looks like a legacy migration tracking table. \
                     {CONFIGURE_ADOPTION_HINT}"
                ),
                Some(c) if legacy_in_log_slot => format!(
                    "table {table} exists but is not a prax migration event log, and \
                     it has no column `{}` to adopt it by",
                    c.key_column
                ),
                Some(c) => format!(
                    "table {table} exists but is not a prax migration event log, and \
                     it is not the configured legacy table `{}`",
                    c.legacy_table
                ),
            }));
        }
    };

    let Some(config) = config else {
        return Ok(AdoptionPlan::Nothing);
    };

    if !legacy_in_log_slot {
        match TrackingTableShape::classify(
            &store.table_columns(&config.legacy_table).await?,
            Some(&config.key_column),
        ) {
            TrackingTableShape::Absent => {}
            TrackingTableShape::Keyed => {
                legacy = true;
            }
            TrackingTableShape::V1 => {
                return Err(v1_refusal(store, &config.legacy_table));
            }
            TrackingTableShape::EventLog | TrackingTableShape::Unknown => {
                return Err(refuse(format!(
                    "configured legacy table {} has no column `{}` to adopt it by",
                    store.qualify(&config.legacy_table),
                    config.key_column
                )));
            }
        }
    }

    if !legacy {
        return Ok(AdoptionPlan::Nothing);
    }
    if event_log {
        if adoption_recorded(store, &config.baseline_id).await? {
            return Ok(AdoptionPlan::Nothing);
        }
        return Err(refuse(format!(
            "both legacy table {} and the prax event log {} exist, and the event log \
             does not record adopting it; refusing to adopt over an existing event log",
            store.qualify(&config.legacy_table),
            store.qualify(log_table)
        )));
    }

    let baseline = files
        .iter()
        .find(|f| f.id == config.baseline_id)
        .cloned()
        .ok_or_else(|| {
            refuse(format!(
                "adoption baseline migration '{}' not found in the migrations directory",
                config.baseline_id
            ))
        })?;

    let rename_target_exists = store.relation_exists(&config.rename_to).await?;
    let mut problems = config_problems(
        config,
        files,
        &baseline,
        store.table(),
        rename_target_exists,
    );
    problems.extend(run_verifiers(store, config, &baseline, verifiers).await?);
    if !problems.is_empty() {
        return Err(refuse(format!(
            "refusing to adopt legacy table {}; nothing was changed. Problems:\n  - {}",
            store.qualify(&config.legacy_table),
            problems.join("\n  - ")
        )));
    }

    Ok(AdoptionPlan::Adopt {
        entries: config.expected_entries.len(),
        baseline: Box::new(baseline),
    })
}

/// Run every verifier in one `READ ONLY` transaction; collect all problems.
async fn run_verifiers(
    store: &PgMigrationStore,
    config: &AdoptionConfig,
    baseline: &MigrationFile,
    verifiers: &[Arc<dyn AdoptionVerifier>],
) -> MigrateResult<Vec<String>> {
    in_transaction(store.engine(), |tx| async move {
        tx.batch_execute(READ_COMMITTED)
            .await
            .map_err(MigrationError::from)?;
        verify_in(&tx, store, config, baseline, verifiers).await
    })
    .await
}

/// Run every verifier in `tx`, which can only read until they are done and
/// keeps its settings; collect all problems.
async fn verify_in(
    tx: &PgEngine,
    store: &PgMigrationStore,
    config: &AdoptionConfig,
    baseline: &MigrationFile,
    verifiers: &[Arc<dyn AdoptionVerifier>],
) -> MigrateResult<Vec<String>> {
    // The schema name as a string literal holding a quoted identifier. The
    // path is only the migrator's schema plus the system schemas: nothing
    // from the session's own path can shadow the legacy table, and
    // `pg_temp` is listed last so a temp table cannot either (unlisted, it
    // would be searched first).
    let path_head = quote_ident(store.schema()).replace('\'', "''");
    let setup = format!(
        "SAVEPOINT prax_verify; SET TRANSACTION READ ONLY; \
         SELECT set_config('search_path', '{path_head}, pg_catalog, pg_temp', true);"
    );
    tx.batch_execute(&setup)
        .await
        .map_err(MigrationError::from)?;
    let mut problems = Vec::new();
    for verifier in verifiers {
        problems.extend(verifier.verify(tx, config, baseline).await?);
    }
    tx.batch_execute("ROLLBACK TO SAVEPOINT prax_verify; RELEASE SAVEPOINT prax_verify")
        .await
        .map_err(MigrationError::from)?;
    Ok(problems)
}

/// Whether the event log already records adopting `baseline_id`.
async fn adoption_recorded(store: &PgMigrationStore, baseline_id: &str) -> MigrateResult<bool> {
    Ok(store.get_events(baseline_id).await?.iter().any(|e| {
        matches!(
            &e.event_data,
            EventData::Resolved { resolution_type, .. } if resolution_type == "adopted"
        )
    }))
}

/// The adoption reason recorded on the `Resolved` event.
pub(super) fn adoption_reason(config: &AdoptionConfig, entries: usize) -> String {
    format!(
        "adopted legacy table {} ({entries} entries)",
        config.legacy_table
    )
}

/// Adopt the verified legacy table, in one transaction: rename it, create
/// the event log, record the baseline as adopted. Under the advisory lock.
///
/// The transaction runs under the policy's `lock_timeout`. When the rename
/// cannot get its `ACCESS EXCLUSIVE` lock in time (or deadlocks), the whole
/// transaction is rolled back and retried per `policy`, like a migration
/// step; after the last retry the error is returned and nothing has changed.
///
/// Every verifier runs again under the legacy table's lock: a legacy runner
/// that committed between verification and the lock, or any other change the
/// verifiers see, aborts the adoption instead of being lost.
pub(super) async fn adopt(
    store: &PgMigrationStore,
    config: &AdoptionConfig,
    baseline: &MigrationFile,
    verifiers: &[Arc<dyn AdoptionVerifier>],
    policy: &LockRetryPolicy,
) -> MigrateResult<()> {
    let mut retries_left = policy.retries;
    loop {
        let err = match adopt_once(store, config, baseline, verifiers, policy).await {
            Ok(()) => {
                return Ok(());
            }
            Err(err) => err,
        };
        if retries_left == 0 || !is_retryable_sql_state(err.sqlstate()) {
            return Err(err);
        }
        retries_left -= 1;
        tokio::time::sleep(policy.backoff).await;
    }
}

async fn adopt_once(
    store: &PgMigrationStore,
    config: &AdoptionConfig,
    baseline: &MigrationFile,
    verifiers: &[Arc<dyn AdoptionVerifier>],
    policy: &LockRetryPolicy,
) -> MigrateResult<()> {
    let renamed = store.qualify(&config.rename_to);
    let lock = format!(
        "{READ_COMMITTED};\n{};\nLOCK TABLE {} IN ACCESS EXCLUSIVE MODE",
        policy.lock_timeout_sql(),
        store.qualify(&config.legacy_table),
    );
    let rename = format!(
        "ALTER TABLE {} RENAME TO {}",
        store.qualify(&config.legacy_table),
        quote_ident(&config.rename_to)
    );
    in_transaction(store.engine(), |tx| async move {
        tx.batch_execute(&lock)
            .await
            .map_err(MigrationError::from)?;
        let mut problems = verify_in(&tx, store, config, baseline, verifiers).await?;
        tx.batch_execute(&rename)
            .await
            .map_err(MigrationError::from)?;
        let keys = read_keys(&tx, &renamed, &config.key_column).await?;
        if problems.is_empty() {
            problems = entry_set_problems(config, &keys);
        }
        if !problems.is_empty() {
            return Err(refuse(format!(
                "legacy table {} or the database changed during adoption; rolled back. \
                 Problems:\n  - {}",
                store.qualify(&config.legacy_table),
                problems.join("\n  - ")
            )));
        }
        store.init_sql_on(&tx).await?;
        store
            .append_in(
                &tx,
                &baseline.id,
                EventType::Resolved,
                EventData::Resolved {
                    resolution_type: "adopted".to_string(),
                    old_checksum: None,
                    new_checksum: Some(baseline.checksum.clone()),
                    reason: adoption_reason(config, keys.len()),
                    resolved_by: None,
                },
            )
            .await?;
        Ok(())
    })
    .await
}

/// Row shape for an optional epoch-microseconds value.
struct MicrosRow(Option<i64>);

impl Model for MicrosRow {
    const MODEL_NAME: &'static str = "LegacyAppliedAt";
    const TABLE_NAME: &'static str = "legacy";
    const PRIMARY_KEY: &'static [&'static str] = &["us"];
    const COLUMNS: &'static [&'static str] = &["us"];
}

impl FromRow for MicrosRow {
    fn from_row(row: &impl RowRef) -> Result<Self, RowError> {
        Ok(MicrosRow(row.get_i64_opt("us")?))
    }
}

/// When the legacy runner last applied a migration: the latest
/// `applied_at` in the legacy table, if it has a timestamp or date column of
/// that name and any non-NULL value. Read-only.
pub(super) async fn legacy_applied_at(
    store: &PgMigrationStore,
    config: &AdoptionConfig,
) -> MigrateResult<Option<OffsetDateTime>> {
    let columns = store.table_columns(&config.legacy_table).await?;
    let dated = columns
        .iter()
        .any(|(c, t)| c == "applied_at" && (t.starts_with("timestamp") || t == "date"));
    if !dated {
        return Ok(None);
    }
    let sql = format!(
        "SELECT (EXTRACT(EPOCH FROM max(\"applied_at\")) * 1000000)::bigint AS us FROM {}",
        store.qualify(&config.legacy_table)
    );
    let row: MicrosRow = store
        .engine()
        .query_one(&sql, Vec::new())
        .await
        .map_err(MigrationError::from)?;
    let Some(micros) = row.0 else {
        return Ok(None);
    };
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(micros) * 1_000)
        .map(Some)
        .map_err(|e| MigrationError::Database(format!("legacy applied_at out of range: {e}")))
}
