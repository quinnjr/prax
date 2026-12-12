//! Error types for the redb driver.

use std::time::Duration;

use prax_query::error::{ErrorCode, QueryError};
use prax_query::row::RowError;
use thiserror::Error;

/// Result type for redb operations.
pub type RedbResult<T> = Result<T, RedbError>;

/// Error type for redb operations.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum RedbError {
    /// The underlying redb database reported an error.
    #[error("redb error: {0}")]
    Storage(#[source] Box<redb::Error>),

    /// The statement could not be parsed.
    #[error("syntax error: {0}")]
    Syntax(String),

    /// The statement is valid SQL but outside the subset this driver runs.
    #[error("not supported by prax-redb: {0}")]
    Unsupported(String),

    /// The statement names a table that does not exist.
    #[error(
        "no such table: {0} (create it with `RedbEngine::ensure_table` or a CREATE TABLE statement)"
    )]
    NoSuchTable(String),

    /// The statement names a column that does not exist.
    #[error("no such column: {0}")]
    NoSuchColumn(String),

    /// A schema change conflicts with the existing schema.
    #[error("schema error: {0}")]
    Schema(String),

    /// A primary key or unique index already holds the value.
    #[error("unique constraint violated on {table} ({columns})")]
    UniqueViolation {
        /// Table the write targeted.
        table: String,
        /// Comma-separated columns of the violated key.
        columns: String,
    },

    /// A NOT NULL column was given NULL.
    #[error("{table}.{column} may not be NULL")]
    NotNullViolation {
        /// Table the write targeted.
        table: String,
        /// Column that received NULL.
        column: String,
    },

    /// A value does not fit the operation or the declared column type.
    #[error("type error: {0}")]
    Type(String),

    /// A placeholder refers to a parameter that was not bound.
    #[error("invalid parameter: {0}")]
    Parameter(String),

    /// Another write transaction held the database for too long.
    #[error("timed out after {0:?} waiting for another write transaction to finish")]
    Busy(Duration),

    /// The transaction was already committed or rolled back.
    #[error("the transaction is already finished")]
    TransactionClosed,

    /// A statement or nested transaction failed or was cancelled, so the
    /// transaction can only roll back.
    #[error("the transaction is aborted because an earlier part of it did not complete")]
    TransactionAborted,

    /// A stored or returned row could not be decoded into the model.
    #[error("row decoding failed: {0}")]
    Decode(#[from] RowError),

    /// Data on disk does not have the layout this driver writes.
    #[error("corrupt data: {0}")]
    Corrupt(String),

    /// The background task running the statement panicked or was cancelled.
    #[error("background task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

macro_rules! from_redb {
    ($($ty:ident),* $(,)?) => {
        $(impl From<redb::$ty> for RedbError {
            fn from(e: redb::$ty) -> Self {
                Self::Storage(Box::new(e.into()))
            }
        })*
    };
}

from_redb!(
    StorageError,
    TableError,
    TransactionError,
    CommitError,
    DatabaseError,
    SetDurabilityError,
);

impl From<RedbError> for QueryError {
    fn from(e: RedbError) -> Self {
        let message = e.to_string();
        let base = match &e {
            RedbError::UniqueViolation { table, columns } => {
                QueryError::unique_violation(table, columns)
            }
            RedbError::NotNullViolation { table, column } => {
                QueryError::not_null_violation(table, column)
            }
            RedbError::Unsupported(_) => QueryError::unsupported(message),
            RedbError::Syntax(_) => QueryError::new(ErrorCode::SqlSyntax, message),
            RedbError::Parameter(_) => QueryError::new(ErrorCode::InvalidParameter, message),
            RedbError::Type(_) => QueryError::new(ErrorCode::InvalidDataType, message),
            RedbError::Busy(_) => QueryError::new(ErrorCode::QueryTimeout, message),
            RedbError::TransactionClosed => QueryError::new(ErrorCode::TransactionClosed, message),
            RedbError::TransactionAborted => QueryError::transaction(message),
            RedbError::Decode(_) => QueryError::deserialization(message),
            RedbError::Task(_) => QueryError::internal(message),
            _ => QueryError::database(message),
        };
        base.with_source(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constraint_errors_keep_their_codes() {
        let q: QueryError = RedbError::UniqueViolation {
            table: "users".into(),
            columns: "email".into(),
        }
        .into();
        assert_eq!(*q.error_code(), ErrorCode::UniqueConstraint);
        assert!(q.is_constraint_violation());

        let q: QueryError = RedbError::NotNullViolation {
            table: "users".into(),
            column: "email".into(),
        }
        .into();
        assert_eq!(*q.error_code(), ErrorCode::NotNullConstraint);
    }

    #[test]
    fn busy_is_a_timeout() {
        let q: QueryError = RedbError::Busy(Duration::from_secs(1)).into();
        assert!(q.is_timeout());
    }
}
