//! Session-scoped Postgres advisory lock for migrations.

use crate::error::{MigrateResult, MigrationError};
use crate::history::MigrationLock;

/// Acquire `pg_advisory_lock(key)` on a dedicated connection.
///
/// The connection uses the same TLS settings as the `prax_postgres` pool.
/// The lock is session-scoped: dropping the returned [`MigrationLock`] drops
/// the client, which closes the session and lets Postgres free the lock. No
/// async release is needed, so `MigrationLock` keeps its synchronous release.
pub async fn pg_advisory_lock(
    conn: &prax_postgres::PgConfig,
    key: i64,
) -> MigrateResult<MigrationLock> {
    let client = prax_postgres::connect_standalone(conn)
        .await
        .map_err(|e| MigrationError::lock_failed(format!("connect for advisory lock: {e}")))?;
    // The session inherits `statement_timeout` / `lock_timeout` from the
    // config's options and from role/database defaults; either would abort the
    // blocking lock wait. Waiting is the point here, so clear both. The
    // session then sits idle for the whole deploy, so also clear
    // `idle_session_timeout` (PostgreSQL 14+; skipped on older servers, which
    // lack the setting), or the server could end it and release the lock.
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
    Ok(MigrationLock::new(key, move || drop(client)))
}
