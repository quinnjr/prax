//! Error types for PostgreSQL operations.

use prax_query::QueryError;
use thiserror::Error;

/// Result type for PostgreSQL operations.
pub type PgResult<T> = Result<T, PgError>;

/// Errors that can occur during PostgreSQL operations.
#[derive(Error, Debug)]
pub enum PgError {
    /// Connection pool error. A server error behind it (a refused
    /// connection) is rendered with its message, see [`describe_pg_error`].
    #[error("pool error: {}", describe_pool_error(.0))]
    Pool(#[from] deadpool_postgres::PoolError),

    /// PostgreSQL error, rendered with the server's message or the cause
    /// chain (see [`describe_pg_error`]).
    #[error("postgres error: {}", describe_pg_error(.0))]
    Postgres(#[from] tokio_postgres::Error),

    /// Configuration error.
    #[error("configuration error: {0}")]
    Config(String),

    /// Connection error.
    #[error("connection error: {0}")]
    Connection(String),

    /// Query execution error.
    #[error("query error: {0}")]
    Query(String),

    /// Row deserialization error.
    #[error("deserialization error: {0}")]
    Deserialization(String),

    /// Type conversion error.
    #[error("type conversion error: {0}")]
    TypeConversion(String),

    /// Timeout error.
    #[error("operation timed out after {0}ms")]
    Timeout(u64),

    /// Internal error.
    #[error("internal error: {0}")]
    Internal(String),
}

impl PgError {
    /// Create a configuration error.
    pub fn config(message: impl Into<String>) -> Self {
        Self::Config(message.into())
    }

    /// Create a connection error.
    pub fn connection(message: impl Into<String>) -> Self {
        Self::Connection(message.into())
    }

    /// Create a query error.
    pub fn query(message: impl Into<String>) -> Self {
        Self::Query(message.into())
    }

    /// Create a deserialization error.
    pub fn deserialization(message: impl Into<String>) -> Self {
        Self::Deserialization(message.into())
    }

    /// Create a type conversion error.
    pub fn type_conversion(message: impl Into<String>) -> Self {
        Self::TypeConversion(message.into())
    }

    /// Check if this is a connection error.
    pub fn is_connection_error(&self) -> bool {
        matches!(self, Self::Pool(_) | Self::Connection(_))
    }

    /// Check if this is a timeout error.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout(_))
    }
}

/// Render a driver error with its cause, for logs and error messages.
///
/// `tokio_postgres::Error`'s own `Display` is only its kind ("db error",
/// "error connecting to server"), which hides why it failed: a server error
/// becomes `"{severity} {code}: {message}"` (e.g. `FATAL 28P01: password
/// authentication failed for user "app"`), any other error gets its
/// `source()` chain appended.
pub fn describe_pg_error(error: &tokio_postgres::Error) -> String {
    if let Some(db) = error.as_db_error() {
        return format!("{} {}: {}", db.severity(), db.code().code(), db.message());
    }
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// [`describe_pg_error`] for a pool checkout error: the driver error when
/// creating the connection failed, the pool's own message otherwise.
fn describe_pool_error(error: &deadpool_postgres::PoolError) -> String {
    use deadpool_postgres::{HookError, PoolError};
    match error {
        PoolError::Backend(e) | PoolError::PostCreateHook(HookError::Backend(e)) => {
            format!("creating a connection: {}", describe_pg_error(e))
        }
        other => other.to_string(),
    }
}

/// A connection error for a failed pool checkout carrying `sqlstate` (the
/// server's refusal, if any). Class 28 (invalid authorization: wrong
/// password, no such role, `pg_hba.conf` rejection) is an
/// authentication failure, not an unreachable server.
fn checkout_query_error(message: String, sqlstate: Option<&str>) -> QueryError {
    match sqlstate {
        Some(code) if code.starts_with("28") => QueryError::authentication_failed(message),
        _ => QueryError::connection(message),
    }
}

/// Map a PostgreSQL SQLSTATE code (and message) to a [`QueryError`].
///
/// Split out from the `From<PgError>` impl so the classification can be
/// exercised directly in tests — a `tokio_postgres::Error` carrying a chosen
/// SQLSTATE cannot be constructed by hand.
///
/// Recognized classes:
///   * `23505` unique, `23503` foreign key, `23514` check → constraint
///     violations.
///   * `23502` not-null → invalid input.
///   * `0A000` "cached plan must not change result type" → a *retryable*
///     stale-plan error, so a pooled prepared statement invalidated by DDL is
///     classified retryable (see [`QueryError::stale_plan`]) instead of an
///     opaque generic database error. `0A000` is the shared
///     `FEATURE_NOT_SUPPORTED` class, so this is gated on the server's message
///     — other `0A000` conditions (genuinely unsupported features) are
///     terminal and stay generic.
///   * anything else → a generic database error.
///
/// The code is kept on the result as [`QueryError::sqlstate`].
///
/// `display` is the driver error's `Display` text (used as the error message);
/// `detail` is the server's message string (`DbError::message`), used only for
/// the `0A000` gate — a `tokio_postgres::Error` renders a DB error as just
/// "db error" via `Display`, so the cached-plan text is only visible in the
/// DbError. When `detail` is `None` (no DbError, e.g. a synthesized error) the
/// gate falls back to `display`.
#[cfg(test)]
pub(crate) fn classify_sqlstate(
    code: Option<&str>,
    display: &str,
    detail: Option<&str>,
) -> QueryError {
    classify_sqlstate_on(code, display, detail, None, None)
}

/// Classify a server error as described above (`classify_sqlstate` is the
/// test shorthand without a table and column), naming the table and column the server reported
/// (`DbError::table` / `DbError::column`) on constraint and not-null
/// violations, so the message says which column instead of leaving it out.
pub(crate) fn classify_sqlstate_on(
    code: Option<&str>,
    display: &str,
    detail: Option<&str>,
    table: Option<&str>,
    column: Option<&str>,
) -> QueryError {
    let gate_text = detail.unwrap_or(display);
    let error = match code {
        // Unique / foreign key / check violations.
        Some("23505") | Some("23503") | Some("23514") => {
            QueryError::constraint_violation(table.unwrap_or_default(), display)
        }
        // Not null violation.
        Some("23502") => QueryError::invalid_input(column.unwrap_or_default(), display),
        // Stale server-side prepared plan after DDL — transient, retry. The
        // 0A000 class also covers real "feature not supported" errors, which
        // are terminal, so match the specific cached-plan message.
        Some("0A000") if gate_text.contains("cached plan must not change result type") => {
            QueryError::stale_plan(display)
        }
        _ => QueryError::database(display),
    };
    match code {
        Some(code) => error.with_sqlstate(code),
        None => error,
    }
}

/// The SQLSTATE of the server error behind a failed pool checkout: the
/// server refused the new connection (53300 too many connections, 57P03
/// starting up, 28P01 wrong password, 3D000 no such database, ...).
fn pool_error_sqlstate(error: &deadpool_postgres::PoolError) -> Option<String> {
    use deadpool_postgres::{HookError, PoolError};
    let backend = match error {
        PoolError::Backend(e) | PoolError::PostCreateHook(HookError::Backend(e)) => e,
        _ => return None,
    };
    backend.code().map(|code| code.code().to_owned())
}

/// A failed pool checkout as a connection [`QueryError`] carrying the
/// server's SQLSTATE (when the server refused the connection) and the
/// error as its source.
pub(crate) fn checkout_error(error: impl Into<PgError>) -> QueryError {
    let error = error.into();
    let sqlstate = match &error {
        PgError::Pool(e) => pool_error_sqlstate(e),
        _ => None,
    };
    let mapped = checkout_query_error(error.to_string(), sqlstate.as_deref()).with_source(error);
    match sqlstate {
        Some(sqlstate) => mapped.with_sqlstate(sqlstate),
        None => mapped,
    }
}

impl From<PgError> for QueryError {
    fn from(err: PgError) -> Self {
        match err {
            PgError::Pool(e) => {
                let sqlstate = pool_error_sqlstate(&e);
                let message = format!("pool error: {}", describe_pool_error(&e));
                let mapped = checkout_query_error(message, sqlstate.as_deref()).with_source(e);
                match sqlstate {
                    Some(sqlstate) => mapped.with_sqlstate(sqlstate),
                    None => mapped,
                }
            }
            PgError::Postgres(e) => {
                // Categorize by SQLSTATE while preserving the driver error
                // as the source. The cached-plan gate needs the server's
                // message, which lives in the DbError — `Display` renders a DB
                // error as just "db error".
                let code_str = e.code().map(|c| c.code().to_owned());
                let display = describe_pg_error(&e);
                let db = e.as_db_error();
                let detail = db.map(|db| db.message().to_owned());
                let table = db.and_then(|db| db.table()).map(str::to_owned);
                let column = db.and_then(|db| db.column()).map(str::to_owned);
                let mapped = classify_sqlstate_on(
                    code_str.as_deref(),
                    &display,
                    detail.as_deref(),
                    table.as_deref(),
                    column.as_deref(),
                );
                mapped.with_source(e)
            }
            PgError::Config(msg) => QueryError::connection(msg),
            PgError::Connection(msg) => QueryError::connection(msg),
            PgError::Query(msg) => QueryError::database(msg),
            PgError::Deserialization(msg) => QueryError::serialization(msg),
            PgError::TypeConversion(msg) => QueryError::serialization(msg),
            PgError::Timeout(ms) => QueryError::timeout(ms),
            PgError::Internal(msg) => QueryError::internal(msg),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_creation() {
        let err = PgError::config("invalid URL");
        assert!(matches!(err, PgError::Config(_)));

        let err = PgError::connection("connection refused");
        assert!(err.is_connection_error());

        let err = PgError::Timeout(5000);
        assert!(err.is_timeout());
    }

    #[test]
    fn test_into_query_error() {
        let pg_err = PgError::Timeout(1000);
        let query_err: QueryError = pg_err.into();
        assert!(query_err.is_timeout());
    }

    #[test]
    fn test_classify_constraint_sqlstates() {
        use prax_query::ErrorCode;
        // Unique, foreign key, and check all classify as constraint violations.
        for code in ["23505", "23503", "23514"] {
            let e = classify_sqlstate(Some(code), "boom", None);
            assert_eq!(e.code, ErrorCode::UniqueConstraint, "code {code}");
            assert!(e.is_constraint_violation(), "code {code}");
        }
        // Not-null maps to invalid input.
        assert_eq!(
            classify_sqlstate(Some("23502"), "boom", None).code,
            ErrorCode::InvalidParameter
        );
    }

    /// The table and column the server reported name the violation; without
    /// them the message leaves the name out (never "for :").
    #[test]
    fn test_classify_names_the_reported_column_and_table() {
        let e = classify_sqlstate_on(Some("23502"), "boom", None, Some("users"), Some("email"));
        assert_eq!(e.message, "Invalid input for email: boom");
        let e = classify_sqlstate_on(Some("23505"), "dup", None, Some("users"), None);
        assert_eq!(e.message, "Constraint violation on users: dup");
        let e = classify_sqlstate(Some("23502"), "boom", None);
        assert_eq!(e.message, "Invalid input: boom");
    }

    #[test]
    fn test_classify_stale_cached_plan_gates_on_detail() {
        use prax_query::ErrorCode;
        // Real Postgres path: Display is just "db error", the cached-plan text
        // is only in the DbError detail. The gate must read `detail`.
        let e = classify_sqlstate(
            Some("0A000"),
            "db error",
            Some("cached plan must not change result type"),
        );
        assert_eq!(e.code, ErrorCode::SerializationFailure);
        assert!(e.is_retryable());

        // If the cached-plan text were only in Display (no detail), the
        // fallback still catches it — defends the synthesized-error path.
        let e = classify_sqlstate(
            Some("0A000"),
            "cached plan must not change result type",
            None,
        );
        assert_eq!(e.code, ErrorCode::SerializationFailure);
    }

    #[test]
    fn test_classify_other_0a000_stays_generic() {
        use prax_query::ErrorCode;
        // A genuine "feature not supported" 0A000 is terminal, not retryable —
        // even though Display is "db error", the detail is not the cached-plan
        // text.
        let e = classify_sqlstate(Some("0A000"), "db error", Some("cannot insert into a view"));
        assert_eq!(e.code, ErrorCode::DatabaseError);
        assert!(!e.is_retryable());
    }

    #[test]
    fn classified_errors_keep_their_sqlstate() {
        for code in ["23505", "23502", "0A000", "55P03", "40P01"] {
            let e = classify_sqlstate(Some(code), "db error", Some("boom"));
            assert_eq!(e.sqlstate(), Some(code), "code {code}");
        }
        assert_eq!(classify_sqlstate(None, "no code", None).sqlstate(), None);
        // Errors without a server error carry none.
        assert_eq!(QueryError::from(PgError::Timeout(5)).sqlstate(), None);
    }

    #[test]
    fn pool_errors_without_a_server_error_carry_no_sqlstate() {
        use deadpool_postgres::{PoolError, TimeoutType};
        for error in [PoolError::Timeout(TimeoutType::Wait), PoolError::Closed] {
            let mapped = checkout_error(error);
            assert!(mapped.is_connection_error(), "{mapped:?}");
            assert_eq!(mapped.sqlstate(), None);
        }
        let mapped = QueryError::from(PgError::Pool(PoolError::Closed));
        assert!(mapped.is_connection_error());
        assert_eq!(mapped.sqlstate(), None);
    }

    #[test]
    fn test_classify_unknown_sqlstate_is_generic() {
        use prax_query::ErrorCode;
        assert_eq!(
            classify_sqlstate(Some("40P01"), "deadlock-ish", None).code,
            ErrorCode::DatabaseError
        );
        assert_eq!(
            classify_sqlstate(None, "no code", None).code,
            ErrorCode::DatabaseError
        );
    }
}
