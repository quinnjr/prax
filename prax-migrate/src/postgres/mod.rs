//! PostgreSQL migration runtime: event store and history, advisory lock,
//! step executor and the [`PgMigrator`] facade.

mod adopt;
mod executor;
mod lock;
mod migrator;
mod store;

pub use adopt::{AdoptionVerifier, EntrySetVerifier};
pub use executor::{DataStepFn, parse_unregistered_step_message};
pub use lock::pg_advisory_lock;
pub use migrator::{PgMigrator, PgMigratorBuilder};
pub use prax_query::traits::BoxFuture;
pub use store::PgMigrationStore;
