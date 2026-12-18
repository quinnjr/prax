//! Error types for the migration engine.

use thiserror::Error;

/// Result type alias for migration operations.
pub type MigrateResult<T> = Result<T, MigrationError>;

/// Errors that can occur during migration operations.
#[derive(Debug, Error)]
pub enum MigrationError {
    /// File system error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Database operation error.
    #[error("Database error: {0}")]
    Database(String),

    /// The database could not be reached when the operation started: no
    /// connection could be established (refused, unreachable host, timed
    /// out, TLS failure), so nothing was changed. A server that answered
    /// and refused (a wrong password, a missing database) is
    /// [`Database`](Self::Database), with the server's message; losing the
    /// connection part-way through an operation is
    /// [`ConnectionLost`](Self::ConnectionLost).
    #[error("Could not connect to the database: {0}")]
    ConnectionFailed(String),

    /// The server answered a new connection and refused it with a SQLSTATE:
    /// a wrong password or missing role (class `28`), a missing database
    /// (`3D000`), too many connections (`53300`), a server starting up or
    /// shutting down (`57P03`, class `08`, ...). Nothing was changed.
    /// [`is_recoverable`](Self::is_recoverable) tells the transient refusals
    /// apart.
    #[error("The database refused the connection: {message}")]
    ConnectionRefused {
        /// The server's message.
        message: String,
        /// The server's SQLSTATE, e.g. `28P01`.
        sqlstate: String,
    },

    /// The database became unreachable part-way through an operation that
    /// had already connected (it holds the migration advisory lock). Each
    /// transactional step commits together with its event, so the event log
    /// shows the last one that completed; a non-transactional step
    /// (`transactional = false`) that was running may have partly run
    /// without being recorded.
    #[error(
        "Lost the connection to the database during the operation: {0}. Transactional steps \
         commit together with their event, so `prax migrate status` and `prax migrate \
         history` show the last one that completed once the database is reachable; a \
         non-transactional step (`transactional = false`) that was running may have partly \
         run without being recorded (for example leaving an INVALID index from CREATE INDEX \
         CONCURRENTLY), so check its effects before deploying again"
    )]
    ConnectionLost(String),

    /// The connection was lost while non-transactional step `step_index`
    /// (`step_name`) of `migration_id` was running. Nothing rolled the step
    /// back and its event was not recorded, so it may have partly run:
    /// not [recoverable](Self::is_recoverable) by retrying until its
    /// effects are checked.
    #[error(
        "Lost the connection to the database while non-transactional step {} \
         ('{step_name}') of migration '{migration_id}' was running: {message}. The step was \
         not recorded and may have partly run (for example leaving an INVALID index from \
         CREATE INDEX CONCURRENTLY): check its effects, and undo them if needed, before \
         deploying again",
        .step_index + 1
    )]
    ConnectionLostInStep {
        /// The connection error.
        message: String,
        /// The migration whose step was running.
        migration_id: String,
        /// The step's zero-based index in the migration (the message
        /// numbers steps from 1).
        step_index: usize,
        /// The step's name.
        step_name: String,
    },

    /// The database URL does not parse, or is not a PostgreSQL URL: a
    /// configuration error, raised before anything connects.
    #[error("Invalid database URL: {0}")]
    InvalidDatabaseUrl(String),

    /// Schema parsing error.
    #[error("Schema error: {0}")]
    Schema(String),

    /// Invalid migration file or format.
    #[error("Invalid migration: {0}")]
    InvalidMigration(String),

    /// A pending migration has a Rust data step with no registered function.
    /// Applications register steps with `PgMigratorBuilder::data_step`; the
    /// CLI cannot, so it reports this as is.
    #[error(
        "migration '{migration_id}' has Rust data step '{step_name}'; apply it from the \
         application with PgMigrator (the CLI cannot run Rust steps)"
    )]
    RustStepNeedsApplication {
        /// Migration holding the step.
        migration_id: String,
        /// The unregistered step.
        step_name: String,
    },

    /// An applied migration's file changed since it was applied.
    #[error(
        "Checksum mismatch for migration '{id}': recorded {expected}, file now {actual}. \
         If the change is intended, accept it by adding an `AcceptChecksum` entry for it to \
         resolutions.toml or, on PostgreSQL, with `prax migrate resolve --checksum {id}` \
         (`PgMigrator::accept_checksum`)"
    )]
    ChecksumMismatch {
        /// Migration ID.
        id: String,
        /// Checksum recorded when the migration was applied: SHA-256, or the
        /// 16-hex-digit legacy form for migrations recorded before SHA-256
        /// checksums.
        expected: String,
        /// The file's current SHA-256 checksum. When `expected` is in the
        /// legacy form, the file's current legacy form follows in
        /// parentheses, so the two can be compared directly.
        actual: String,
    },

    /// Migration already applied.
    #[error("Migration '{0}' has already been applied")]
    AlreadyApplied(String),

    /// Migration not found.
    #[error("Migration '{0}' not found")]
    NotFound(String),

    /// Data loss would occur.
    #[error("Data loss would occur: {0}")]
    DataLoss(String),

    /// Lock acquisition failed.
    #[error("Failed to acquire migration lock: {0}")]
    LockFailed(String),

    /// No changes to migrate.
    #[error("No schema changes detected")]
    NoChanges,

    /// Rollback not possible.
    #[error("Cannot rollback: {0}")]
    RollbackFailed(String),

    /// Shadow database error.
    #[error("Shadow database error: {0}")]
    ShadowDatabaseError(String),

    /// Operation requires a query executor that is not available.
    #[error("Execution unavailable: {0}")]
    ExecutionUnavailable(String),

    /// Operation is not yet implemented.
    #[error("Not yet implemented: {0}")]
    NotImplemented(String),

    /// Resolution file error.
    #[error("Resolution file error: {0}")]
    ResolutionFile(String),

    /// Resolution conflict.
    #[error("Resolution conflict: {0}")]
    ResolutionConflict(String),

    /// Migration conflict detected.
    #[error("Migration conflict: migrations '{0}' and '{1}' conflict")]
    MigrationConflict(String, String),

    /// Bootstrap migration failed.
    #[error("Bootstrap migration failed: {0}")]
    BootstrapFailed(String),

    /// No migrations to rollback.
    #[error("No migrations to rollback")]
    NoMigrationsToRollback,

    /// Parent event not found for rollback.
    #[error("Parent event not found for rollback")]
    ParentEventNotFound,

    /// Migration file not found.
    #[error("Migration file not found: {0}")]
    MigrationFileNotFound(String),

    /// No down migration available.
    #[error("No down migration available for: {0}")]
    NoDownMigration(String),

    /// A SQL statement failed. `sqlstate` is the server's SQLSTATE code,
    /// when it sent one.
    #[error("SQL error: {message}")]
    Sql {
        /// Error message.
        message: String,
        /// SQLSTATE code, e.g. `55P03`.
        sqlstate: Option<String>,
    },

    /// A migration step failed (after any lock-timeout retries).
    #[error(
        "Migration '{migration_id}' step {} ('{step_name}') failed: {cause}",
        .step_index + 1
    )]
    StepFailed {
        /// Migration ID.
        migration_id: String,
        /// Zero-based index of the step (the message numbers steps from 1).
        step_index: usize,
        /// Step name.
        step_name: String,
        /// The underlying error. Its text is part of this error's message,
        /// like every other variant here, so it is deliberately not exposed
        /// as `Error::source` (error-chain reports would print it twice).
        cause: Box<MigrationError>,
    },

    /// General migration error.
    #[error("Migration error: {0}")]
    Other(String),
}

#[cfg(feature = "postgres")]
impl From<prax_query::QueryError> for MigrationError {
    /// Keep the message and the SQLSTATE, so lock-timeout retries can
    /// classify errors raised inside Rust data steps too.
    fn from(e: prax_query::QueryError) -> Self {
        // The driver's own Display is often just "db error"; the server's
        // message lives further down the source chain. A cause usually
        // restates what is already said (`db error: ERROR: <message>`):
        // only what it adds (a hint, a detail) is kept.
        let mut message = e.to_string();
        let mut source = std::error::Error::source(&e);
        while let Some(cause) = source {
            let text = cause.to_string();
            let news: Vec<&str> = text
                .lines()
                .map(unprefixed_cause_line)
                .filter(|line| !line.is_empty() && !message.contains(line))
                .collect();
            if !news.is_empty() {
                message.push_str(": ");
                message.push_str(&news.join("; "));
            }
            source = cause.source();
        }
        Self::Sql {
            sqlstate: e.sqlstate().map(str::to_string),
            message,
        }
    }
}

/// A line of a driver error's text without what only restates its kind:
/// the driver's `db error` (with its `: `) and the server's severity
/// (`ERROR: `, `FATAL: `, ...). Empty when nothing is left.
#[cfg(feature = "postgres")]
fn unprefixed_cause_line(line: &str) -> &str {
    let mut line = line.trim();
    loop {
        let before = line;
        if line == "db error" {
            return "";
        }
        line = line.strip_prefix("db error: ").unwrap_or(line);
        for severity in [
            "ERROR: ",
            "FATAL: ",
            "PANIC: ",
            "WARNING: ",
            "NOTICE: ",
            "DEBUG: ",
            "INFO: ",
            "LOG: ",
        ] {
            line = line.strip_prefix(severity).unwrap_or(line);
        }
        if line == before {
            return line;
        }
    }
}

impl MigrationError {
    /// Create a database error.
    pub fn database(msg: impl Into<String>) -> Self {
        Self::Database(msg.into())
    }

    /// Create a schema error.
    pub fn schema(msg: impl Into<String>) -> Self {
        Self::Schema(msg.into())
    }

    /// Create a data loss error.
    pub fn data_loss(msg: impl Into<String>) -> Self {
        Self::DataLoss(msg.into())
    }

    /// Create a lock failed error.
    pub fn lock_failed(msg: impl Into<String>) -> Self {
        Self::LockFailed(msg.into())
    }

    /// Create an other error.
    pub fn other(msg: impl Into<String>) -> Self {
        Self::Other(msg.into())
    }

    /// Create a shadow database error.
    pub fn shadow_database(msg: impl Into<String>) -> Self {
        Self::ShadowDatabaseError(msg.into())
    }

    /// Create an execution unavailable error.
    pub fn execution_unavailable(msg: impl Into<String>) -> Self {
        Self::ExecutionUnavailable(msg.into())
    }

    /// Create a not-implemented error.
    pub fn not_implemented(msg: impl Into<String>) -> Self {
        Self::NotImplemented(msg.into())
    }

    /// Create a resolution file error.
    pub fn resolution_file(msg: impl Into<String>) -> Self {
        Self::ResolutionFile(msg.into())
    }

    /// Create a resolution conflict error.
    pub fn resolution_conflict(msg: impl Into<String>) -> Self {
        Self::ResolutionConflict(msg.into())
    }

    /// Create a migration conflict error.
    pub fn migration_conflict(m1: impl Into<String>, m2: impl Into<String>) -> Self {
        Self::MigrationConflict(m1.into(), m2.into())
    }

    /// Create a migration file error.
    pub fn migration_file(msg: impl Into<String>) -> Self {
        Self::InvalidMigration(msg.into())
    }

    /// The SQLSTATE code of the failed statement, if this error carries one.
    pub fn sqlstate(&self) -> Option<&str> {
        match self {
            Self::Sql { sqlstate, .. } => sqlstate.as_deref(),
            Self::ConnectionRefused { sqlstate, .. } => Some(sqlstate),
            Self::StepFailed { cause, .. } => cause.sqlstate(),
            _ => None,
        }
    }

    /// Whether retrying the same operation later, unchanged, can succeed
    /// without anyone checking the database first: a lock that was busy, a
    /// database that could not be reached, a connection lost between or
    /// inside transactional steps (each commits with its event, so a retry
    /// resumes from the last one recorded), or a server that refused or
    /// ended the session for a transient reason (see
    /// [`is_transient_sqlstate`]).
    ///
    /// False for a connection lost while a non-transactional step was
    /// running ([`ConnectionLostInStep`](Self::ConnectionLostInStep)): the
    /// step may have partly run, and its effects must be checked before a
    /// retry runs it again. False as well for every other error, which a
    /// retry would repeat.
    ///
    /// This is advice for the caller; the migrator's own step retries cover
    /// lock timeouts (`55P03`) and deadlocks (`40P01`) only.
    pub fn is_recoverable(&self) -> bool {
        matches!(
            self,
            Self::LockFailed(_)
                | Self::AlreadyApplied(_)
                | Self::NoChanges
                | Self::ConnectionFailed(_)
                | Self::ConnectionLost(_)
        ) || self.sqlstate().is_some_and(is_transient_sqlstate)
    }
}

/// What to do when a migration step fails because a NOT NULL column has
/// rows without a value (`23502`, "column ... contains null values"): the
/// usual cause is a required column added to a table that has rows.
const NOT_NULL_HINT: &str = "(hint: the column is NOT NULL, but rows already in the table \
    have no value for it. Give the field a `@default(...)`, make it optional (`Type?`), or \
    add it in a manual migration step: add the column nullable, backfill it, then SET NOT \
    NULL)";

/// `err`, the error of a failed migration step, with a hint appended to a
/// SQL error's message when there is one for it (see `NOT_NULL_HINT`).
#[cfg_attr(not(feature = "postgres"), allow(dead_code))]
pub(crate) fn with_step_hint(err: MigrationError) -> MigrationError {
    match err {
        MigrationError::Sql { message, sqlstate }
            if sqlstate.as_deref() == Some("23502") && message.contains("contains null values") =>
        {
            MigrationError::Sql {
                message: format!("{message} {NOT_NULL_HINT}"),
                sqlstate,
            }
        }
        other => other,
    }
}

/// Whether a SQLSTATE says the server refused or ended a session for a
/// reason that can pass: class `08` (connection exception), `53300` (too
/// many connections), `57P01` (admin shutdown), `57P02` (crash shutdown)
/// and `57P03` (cannot connect now, e.g. starting up).
pub fn is_transient_sqlstate(code: &str) -> bool {
    code.starts_with("08") || matches!(code, "53300" | "57P01" | "57P02" | "57P03")
}

/// Whether a SQLSTATE says the server ended an established session
/// (`57P01` admin shutdown, `57P02` crash shutdown).
pub fn is_session_ended_sqlstate(code: &str) -> bool {
    matches!(code, "57P01" | "57P02")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A NOT NULL column the table's rows have no value for (`23502`,
    /// "column ... contains null values") gets a hint saying what to do;
    /// any other error is left as it is.
    #[test]
    fn a_not_null_column_with_null_rows_gets_a_hint() {
        let null_rows = MigrationError::Sql {
            message: "Invalid parameter [P5003]: column \"name\" of relation \"T\" contains \
                      null values"
                .to_string(),
            sqlstate: Some("23502".to_string()),
        };
        let hinted = with_step_hint(null_rows);
        assert_eq!(hinted.sqlstate(), Some("23502"));
        let text = hinted.to_string();
        for needle in [
            "contains null values",
            "@default(...)",
            "optional",
            "backfill",
            "manual migration step",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }

        let other = MigrationError::Sql {
            message: "relation \"T\" does not exist".to_string(),
            sqlstate: Some("42P01".to_string()),
        };
        assert_eq!(
            with_step_hint(other).to_string(),
            "SQL error: relation \"T\" does not exist"
        );
    }

    #[test]
    fn rust_step_needs_application_display_is_exact() {
        let err = MigrationError::RustStepNeedsApplication {
            migration_id: "2026_x".to_string(),
            step_name: "seed".to_string(),
        };
        assert_eq!(
            err.to_string(),
            "migration '2026_x' has Rust data step 'seed'; apply it from the application \
             with PgMigrator (the CLI cannot run Rust steps)"
        );
    }

    /// A driver error whose causes restate the server's message
    /// (`db error: ERROR: …`, then `ERROR: …`) is stated once; what a cause
    /// adds (a hint) is kept.
    #[cfg(feature = "postgres")]
    #[test]
    fn a_query_errors_restated_causes_are_dropped() {
        #[derive(Debug)]
        struct Cause(&'static str, Option<Box<Cause>>);
        impl std::fmt::Display for Cause {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.0)
            }
        }
        impl std::error::Error for Cause {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                self.1.as_deref().map(|c| c as _)
            }
        }
        let server = "relation \"nope\" does not exist";
        let err = prax_query::QueryError::database(format!("ERROR 42P01: {server}"))
            .with_sqlstate("42P01")
            .with_source(Cause(
                "db error: ERROR: relation \"nope\" does not exist\nHINT: create it first",
                Some(Box::new(Cause(
                    "ERROR: relation \"nope\" does not exist\nHINT: create it first",
                    None,
                ))),
            ));
        let text = MigrationError::from(err).to_string();
        assert_eq!(text.matches(server).count(), 1, "{text}");
        assert!(!text.contains("db error"), "{text}");
        assert_eq!(text.matches("HINT: create it first").count(), 1, "{text}");
        assert_eq!(text.matches("SQL error").count(), 1, "{text}");
    }

    #[test]
    fn sqlstate_is_read_through_step_failed() {
        let sql = MigrationError::Sql {
            message: "lock timeout".to_string(),
            sqlstate: Some("55P03".to_string()),
        };
        assert_eq!(sql.sqlstate(), Some("55P03"));
        let step = MigrationError::StepFailed {
            migration_id: "m1".to_string(),
            step_index: 2,
            step_name: "up.sql".to_string(),
            cause: Box::new(sql),
        };
        assert_eq!(step.sqlstate(), Some("55P03"));
        let text = step.to_string();
        assert!(text.contains("m1") && text.contains("up.sql"), "{text}");
        // Step numbers are one-based in messages (the index stays zero-based).
        assert!(text.contains("step 3 ('up.sql')"), "{text}");
        assert!(text.contains("lock timeout"), "{text}");
        assert!(std::error::Error::source(&step).is_none());
        assert_eq!(MigrationError::other("x").sqlstate(), None);
    }

    #[test]
    fn test_error_display() {
        let err = MigrationError::NotFound("20231215_test".to_string());
        assert!(err.to_string().contains("20231215_test"));
    }

    #[test]
    fn test_checksum_mismatch_display() {
        let err = MigrationError::ChecksumMismatch {
            id: "test".to_string(),
            expected: "abc".to_string(),
            actual: "xyz".to_string(),
        };
        let msg = err.to_string();
        assert!(msg.contains("recorded abc"), "{msg}");
        assert!(msg.contains("file now xyz"), "{msg}");
        // Both remedies, the PostgreSQL-only one marked as such.
        assert!(
            msg.contains("by adding an `AcceptChecksum` entry for it to resolutions.toml"),
            "{msg}"
        );
        assert!(
            msg.contains(
                "on PostgreSQL, with `prax migrate resolve --checksum test` \
                 (`PgMigrator::accept_checksum`)"
            ),
            "{msg}"
        );
    }

    #[test]
    fn test_is_recoverable() {
        assert!(MigrationError::NoChanges.is_recoverable());
        assert!(MigrationError::LockFailed("timeout".to_string()).is_recoverable());
        assert!(!MigrationError::Database("connection".to_string()).is_recoverable());
    }

    /// A connection that failed or was lost is worth retrying once the
    /// database is reachable again.
    #[test]
    fn connection_failures_are_recoverable() {
        assert!(MigrationError::ConnectionFailed("refused".to_string()).is_recoverable());
        assert!(MigrationError::ConnectionLost("reset".to_string()).is_recoverable());
    }

    /// Transient server refusals are recoverable, whichever variant carries
    /// their SQLSTATE; permanent ones (wrong password, missing database,
    /// a failed statement) are not.
    #[test]
    fn transient_server_refusals_are_recoverable() {
        for code in [
            "08000", "08001", "08004", "08006", "53300", "57P01", "57P02", "57P03",
        ] {
            let refused = MigrationError::ConnectionRefused {
                message: format!("FATAL {code}"),
                sqlstate: code.to_string(),
            };
            assert!(refused.is_recoverable(), "{code}");
            let sql = MigrationError::Sql {
                message: format!("FATAL {code}"),
                sqlstate: Some(code.to_string()),
            };
            assert!(sql.is_recoverable(), "{code}");
            let step = MigrationError::StepFailed {
                migration_id: "m".to_string(),
                step_index: 0,
                step_name: "up.sql".to_string(),
                cause: Box::new(sql),
            };
            assert!(step.is_recoverable(), "{code}");
        }
        for code in [
            "28P01", "28000", "3D000", "42P01", "23505", "55P03", "40P01",
        ] {
            let refused = MigrationError::ConnectionRefused {
                message: format!("FATAL {code}"),
                sqlstate: code.to_string(),
            };
            assert!(!refused.is_recoverable(), "{code}");
        }
        assert!(is_session_ended_sqlstate("57P01"));
        assert!(is_session_ended_sqlstate("57P02"));
        assert!(!is_session_ended_sqlstate("57P03"));
    }

    /// A lost connection does not promise that every migration committed
    /// atomically: non-transactional steps may have partly run.
    #[test]
    fn connection_lost_message_mentions_non_transactional_steps() {
        let msg = MigrationError::ConnectionLost("reset by peer".to_string()).to_string();
        assert!(msg.contains("reset by peer"), "{msg}");
        assert!(
            !msg.contains("each migration commits with its event"),
            "{msg}"
        );
        assert!(msg.contains("transactional = false"), "{msg}");
        assert!(msg.contains("partly"), "{msg}");
        assert!(msg.contains("prax migrate status"), "{msg}");
    }
}
