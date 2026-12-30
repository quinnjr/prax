//! PostgreSQL migration runtime: event store and history, advisory lock,
//! step executor and the [`PgMigrator`] facade.
//!
//! ```no_run
//! use std::sync::Arc;
//!
//! use prax_migrate::MigrateResult;
//! use prax_migrate::postgres::{BoxFuture, PgMigrator};
//! use prax_postgres::PgEngine;
//!
//! /// A Rust data step (`rust = "backfill_slugs"` in a `migration.toml`).
//! /// For a transactional step, `engine` is bound to the step's transaction.
//! fn backfill_slugs(engine: &PgEngine) -> BoxFuture<'_, MigrateResult<()>> {
//!     Box::pin(async move {
//!         engine
//!             .batch_execute("UPDATE posts SET slug = lower(title) WHERE slug IS NULL")
//!             .await?;
//!         Ok(())
//!     })
//! }
//!
//! # async fn run() -> MigrateResult<()> {
//! let migrator = PgMigrator::builder()
//!     .url("postgres://user:pass@localhost/app")
//!     .migrations_dir("migrations")
//!     .data_step("backfill_slugs", Arc::new(backfill_slugs))
//!     .build()
//!     .await?;
//!
//! migrator.deploy().await?; // apply pending migrations
//! let status = migrator.status().await?;
//! migrator.rollback_last().await?;
//! # let _ = status;
//! # Ok(())
//! # }
//! ```

mod adopt;
mod catalog;
mod executor;
mod lock;
mod migrator;
mod store;

pub use adopt::{AdoptionVerifier, CONFIGURE_ADOPTION_HINT, EntrySetVerifier};
pub use catalog::{CATALOG_FILE, Catalog, CatalogVerifier};
pub use executor::DataStepFn;
pub use lock::pg_advisory_lock;
pub use migrator::{
    PgMigrator, PgMigratorBuilder, RESOLVE_API_REFERENCE, RollbackOptions, RollbackToError,
};
pub use prax_query::traits::BoxFuture;
pub use store::{PgMigrationStore, with_lock_timeout_option};
