//! PostgreSQL-backed migration event store and history.

mod lock;
mod store;

pub use lock::pg_advisory_lock;
pub use store::PgMigrationStore;
