// QueryError is intentionally large; see prax-query/src/lib.rs.
#![allow(clippy::result_large_err)]

//! SQLite database driver for Prax ORM.
//!
//! This crate provides SQLite support for the Prax ORM, using `rusqlite`
//! with a bundled SQLite.
//!
//! # Features
//!
//! - Async/await support via [`AsyncConnection`], which runs each
//!   `rusqlite` connection on its own thread
//! - Connection pooling
//! - Type-safe query building
//! - Transaction support
//! - In-memory and file-based databases
//!
//! # Example
//!
//! ```rust,ignore
//! use prax_sqlite::{SqlitePool, SqliteConfig};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let config = SqliteConfig::from_url("sqlite://./mydb.db")?;
//!     let pool = SqlitePool::new(config).await?;
//!
//!     // Use the pool...
//!     Ok(())
//! }
//! ```
//!
//! See [`SqliteEngine`]'s doc block for 0.7 breaking changes.

pub mod async_conn;
pub(crate) mod capabilities;
pub mod config;
pub mod connection;
pub mod engine;
pub mod error;
pub mod pool;
pub mod raw;
pub mod row;
pub mod row_ref;
pub mod types;

#[cfg(feature = "vector")]
pub mod vector;

/// The `rusqlite` this crate is built on. Depend on it through this re-export
/// to share prax-sqlite's SQLite (only one `libsqlite3-sys` can be linked).
pub use rusqlite;

pub use async_conn::{AsyncConnection, AsyncConnectionError};
pub use config::{DatabasePath, JournalMode, SqliteConfig, SynchronousMode};
pub use connection::SqliteConnection;
pub use engine::SqliteEngine;
pub use error::{SqliteError, SqliteResult};
pub use pool::{PoolConfig, SqlitePool, SqlitePoolBuilder};
pub use raw::{SqliteJsonRow, SqliteRawEngine};
pub use row::FromSqliteRow;
