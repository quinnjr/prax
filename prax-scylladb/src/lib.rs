//! # prax-scylladb
//!
//! `ScyllaDB` database driver for Prax ORM - high-performance Cassandra-compatible database.
//!
//! `ScyllaDB` is a drop-in replacement for Apache Cassandra that offers significantly
//! better performance. This driver provides async support for `ScyllaDB` operations
//! within the Prax ORM ecosystem.
//!
//! ## Features
//!
//! - **High Performance**: Built on the official `scylla` async driver
//! - **Connection Pooling**: Automatic connection management with configurable pool sizes
//! - **Prepared Statements**: Efficient query execution with automatic caching
//! - **Async/Await**: Full async support with Tokio runtime
//! - **Type Safety**: Strong typing with automatic CQL type conversions
//! - **Lightweight Transactions**: Support for conditional updates (LWT)
//!
//! ## Quick Start
//!
//! ```text
//! use prax_scylladb::{ScyllaConfig, ScyllaPool};
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // Configure the connection
//!     let config = ScyllaConfig::builder()
//!         .known_nodes(["127.0.0.1:9042"])
//!         .default_keyspace("my_keyspace")
//!         .build();
//!
//!     // Create connection pool
//!     let pool = ScyllaPool::connect(config).await?;
//!
//!     // Execute queries
//!     let result = pool
//!         .query("SELECT * FROM users WHERE id = ?", (user_id,))
//!         .await?;
//!
//!     Ok(())
//! }
//! ```
//!
//! ## Driver versions
//!
//! prax-scylladb is built on the `scylla` 1.x driver (1.10). Compared with
//! prax-scylladb 0.14, which used scylla 0.14:
//!
//! - [`ScyllaPool::query`], [`ScyllaPool::execute`],
//!   [`ScyllaEngine::execute_raw`] and [`ScyllaConnection::execute_raw`]
//!   return scylla 1.x's `scylla::response::query_result::QueryResult`,
//!   which deserializes rows on demand instead of carrying a `rows` field.
//!   Use [`into_rows`] (or [`into_rows_with_column_names`]) to get the
//!   untyped rows.
//! - [`ScyllaPool::session`] returns `scylla::client::session::Session`, and
//!   [`ScyllaPool::prepare`] `scylla::statement::prepared::PreparedStatement`.
//! - [`FromScyllaRow::from_row`] takes `scylla::value::Row`; `CqlValue` and
//!   the `Cql*` value types now live in `scylla::value`.
//! - The `cloud` feature is gone (scylla 1.x dropped `ScyllaDB` Cloud
//!   bundles); `ssl` maps to scylla's `openssl-010` feature.
//! - `ScyllaConfig::application_name` is now sent to the cluster.
//!
//! ## Configuration
//!
//! ```rust
//! use prax_scylladb::ScyllaConfig;
//!
//! let config = ScyllaConfig::builder()
//!     .known_nodes(["node1:9042", "node2:9042", "node3:9042"])
//!     .default_keyspace("production")
//!     .username("admin")
//!     .password("secret")
//!     .connection_timeout_secs(10)
//!     .request_timeout_secs(30)
//!     .build();
//! ```
//!
//! ## Prepared Statements
//!
//! For frequently executed queries, use prepared statements:
//!
//! ```text
//! use prax_scylladb::ScyllaEngine;
//!
//! async fn get_user(engine: &ScyllaEngine, id: uuid::Uuid) -> Result<Option<User>, Error> {
//!     engine
//!         .query_one("SELECT * FROM users WHERE id = ?", (id,))
//!         .await
//! }
//! ```
//!
//! ## Batch Operations
//!
//! Execute multiple statements atomically:
//!
//! ```text
//! use prax_scylladb::ScyllaEngine;
//!
//! async fn transfer_funds(
//!     engine: &ScyllaEngine,
//!     from: uuid::Uuid,
//!     to: uuid::Uuid,
//!     amount: i64,
//! ) -> Result<(), Error> {
//!     engine.batch()
//!         .add("UPDATE accounts SET balance = balance - ? WHERE id = ?")
//!         .add("UPDATE accounts SET balance = balance + ? WHERE id = ?")
//!         .execute_with_values(((amount, from), (amount, to)))
//!         .await
//! }
//! ```

#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(clippy::all)]
#![warn(clippy::pedantic)]
#![allow(clippy::module_name_repetitions)]
// QueryError is intentionally large; see prax-query/src/lib.rs.
#![allow(clippy::result_large_err)]
// Pedantic lints intentionally relaxed to match the rest of the workspace.
#![allow(
    clippy::missing_errors_doc,
    clippy::missing_fields_in_debug,
    clippy::match_same_arms,
    clippy::large_futures,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::cast_possible_wrap,
    clippy::should_implement_trait,
    clippy::collapsible_if,
    clippy::collapsible_match,
    clippy::needless_pass_by_value,
    clippy::approx_constant,
    dead_code,
    missing_docs
)]

mod config;
mod connection;
mod engine;
mod error;
mod pool;
mod row;
pub mod row_ref;
mod types;

pub use config::{ConsistencyLevel, ScyllaConfig, ScyllaConfigBuilder, SerialConsistencyLevel};
pub use connection::ScyllaConnection;
pub use engine::{ScyllaBatch, ScyllaEngine};
pub use error::{ScyllaError, ScyllaResult};
pub use pool::ScyllaPool;
pub use row::{FromScyllaRow, into_rows, into_rows_with_column_names};
pub use types::{ScyllaValue, ToCqlValue};

/// Prelude module for convenient imports.
pub mod prelude {
    pub use crate::config::{ScyllaConfig, ScyllaConfigBuilder};
    pub use crate::connection::ScyllaConnection;
    pub use crate::engine::{ScyllaBatch, ScyllaEngine};
    pub use crate::error::{ScyllaError, ScyllaResult};
    pub use crate::pool::ScyllaPool;
    pub use crate::row::FromScyllaRow;
    pub use crate::types::{ScyllaValue, ToCqlValue};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_builder() {
        let config = ScyllaConfig::builder()
            .known_nodes(["127.0.0.1:9042"])
            .default_keyspace("test")
            .build();

        assert_eq!(config.default_keyspace(), Some("test"));
        assert_eq!(config.known_nodes().len(), 1);
    }

    #[test]
    fn test_config_from_url() {
        let config = ScyllaConfig::from_url("scylla://localhost:9042/my_keyspace").unwrap();
        assert_eq!(config.default_keyspace(), Some("my_keyspace"));
    }
}
