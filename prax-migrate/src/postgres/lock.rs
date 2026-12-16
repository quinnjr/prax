//! Session-scoped Postgres advisory lock for migrations.

use std::time::Duration;

use crate::error::{MigrateResult, MigrationError};
use crate::history::MigrationLock;

/// TCP keepalive settings for the lock session when the URL sets none: the
/// session sits idle for a whole deploy, so a dead peer (failover, network
/// black hole) should be noticed in about a minute, not the driver's
/// default of two hours.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const KEEPALIVE_RETRIES: u32 = 3;

/// A dedicated session holding `pg_advisory_lock(key)`. Dropping it closes
/// the session, which releases the lock.
pub(crate) struct PgLockSession {
    client: tokio_postgres::Client,
    key: i64,
}

impl PgLockSession {
    /// Connect and wait for `pg_advisory_lock(key)`; see [`pg_advisory_lock`].
    pub(crate) async fn acquire(conn: &prax_postgres::PgConfig, key: i64) -> MigrateResult<Self> {
        let mut config = conn.clone();
        config.keepalives = true;
        config.keepalives_idle.get_or_insert(KEEPALIVE_IDLE);
        config.keepalives_interval.get_or_insert(KEEPALIVE_INTERVAL);
        config.keepalives_retries.get_or_insert(KEEPALIVE_RETRIES);
        let client = prax_postgres::connect_standalone(&config)
            .await
            .map_err(|e| MigrationError::lock_failed(format!("connect for advisory lock: {e}")))?;
        // The session inherits `statement_timeout` / `lock_timeout` from the
        // config's options and from role/database defaults; either would
        // abort the blocking lock wait. Waiting is the point here, so clear
        // both. The session then sits idle for the whole deploy, so also
        // clear `idle_session_timeout` (PostgreSQL 14+; skipped on older
        // servers, which lack the setting), or the server could end it and
        // release the lock.
        client
            .batch_execute(
                "SET statement_timeout = 0; SET lock_timeout = 0; \
                 SELECT set_config('idle_session_timeout', '0', false) \
                 WHERE current_setting('server_version_num')::int >= 140000",
            )
            .await
            .map_err(|e| MigrationError::lock_failed(format!("reset timeouts: {e}")))?;
        client
            .execute("SELECT pg_advisory_lock($1)", &[&key])
            .await
            .map_err(|e| MigrationError::lock_failed(format!("pg_advisory_lock({key}): {e}")))?;
        Ok(Self { client, key })
    }

    /// Fail if the session has closed (the server ended it, or the
    /// connection broke): the lock is then released, and another migrator
    /// may be running.
    pub(crate) fn check_alive(&self) -> MigrateResult<()> {
        if self.client.is_closed() {
            return Err(MigrationError::lock_failed(format!(
                "the advisory-lock session (key {}) closed during the operation, so the lock \
                 is no longer held and another migrator may be running; stopped before the \
                 next migration. Check the database connection and run it again",
                self.key
            )));
        }
        Ok(())
    }
}

/// Acquire `pg_advisory_lock(key)` on a dedicated connection.
///
/// The connection uses the same TLS settings as the `prax_postgres` pool,
/// with TCP keepalives on (30s idle, 10s interval, 3 probes unless the URL
/// sets them). The lock is session-scoped: dropping the returned
/// [`MigrationLock`] drops the client, which closes the session and lets
/// Postgres free the lock. No async release is needed, so `MigrationLock`
/// keeps its synchronous release.
pub async fn pg_advisory_lock(
    conn: &prax_postgres::PgConfig,
    key: i64,
) -> MigrateResult<MigrationLock> {
    let session = PgLockSession::acquire(conn, key).await?;
    Ok(MigrationLock::new(key, move || drop(session)))
}
