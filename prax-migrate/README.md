# prax-migrate

Database migration engine for Prax ORM.

## Overview

`prax-migrate` provides automatic schema diffing and migration generation for Prax schemas.

## Features

- Automatic schema diffing
- Migration file generation
- Up/down migration support
- Migration history tracking with event sourcing
- Shadow database for safe migrations
- Introspection from existing databases
- PostgreSQL runtime (`postgres` feature): advisory-locked deploys, multi-step migrations, resume, adoption
- Complete audit trail of all migration operations
- Property-based tested state projection

## Usage

```rust
use prax_migrate::{MigrationEngine, MigrationConfig};

let engine = MigrationEngine::new(config).await?;

// Generate migrations from schema changes
engine.generate("add_user_table").await?;

// Apply pending migrations
engine.migrate().await?;

// Rollback last migration
engine.rollback(1).await?;
```

## Event Sourcing

`prax-migrate` uses event sourcing to track migration history. Every migration operation (apply, rollback, failure, resolution) is recorded as an immutable event. The current state is derived by replaying all events.

Benefits:
- Complete audit trail of all operations
- State can be reconstructed at any point in time
- Failed migrations are recorded but don't affect state
- Supports conflict resolution and migration editing

```rust
use prax_migrate::event::{EventData, EventType};
use prax_migrate::event_store::{InMemoryEventStore, MigrationEventStore};
use prax_migrate::state::MigrationState;

// Create event store
let store = InMemoryEventStore::new();

// Record apply event
store.append_event(
    "20260425120000_create_users",
    EventType::Applied,
    EventData::Applied {
        checksum: "abc123".to_string(),
        duration_ms: 150,
        applied_by: Some("system".to_string()),
        up_sql_preview: None,
        auto_generated: true,
    },
).await?;

// Build current state from events
let events = store.get_all_events().await?;
let state = MigrationState::from_events(events);

// Check if migration is applied
if state.is_applied("20260425120000_create_users") {
    println!("Migration is applied");
}
```

See `examples/event_sourcing.rs` for a complete walkthrough.

## PostgreSQL runtime

Enable the `postgres` feature (`prax-migrate = { version = "...", features = ["postgres"] }`)
to apply migrations to a PostgreSQL database with `PgMigrator`:

```rust
use prax_migrate::postgres::PgMigrator;

let migrator = PgMigrator::builder()
    .url("postgres://user:pass@localhost/app")
    .migrations_dir("migrations")
    .data_step("backfill_slugs", backfill_slugs) // Rust data steps
    .build()
    .await?;

migrator.deploy().await?;          // apply pending migrations
let status = migrator.status().await?;
migrator.rollback_last().await?;
```

`PgMigrator` also provides dry-run (`.dry_run(true)`), `history`, `resolve`,
`rollback_last_with` and `rollback_to`.

### Migration directories and `migration.toml`

Each migration is a directory holding `up.sql` and (optionally) `down.sql`.
Add a `migration.toml` for multi-step migrations: an ordered list of steps,
each `Sql` (a file in the directory), `Rust` (a registered data step) or
`DropLegacy`, plus optional `baseline` and `snapshot` flags. Step paths cannot
leave the migration directory and unknown keys are errors. Each completed
step is recorded, so an interrupted migration resumes where it stopped; resume
is refused if a completed step has changed.

Checksums are SHA-256. Migrations recorded with the older checksum still match.

### Locking and retry

Deploys hold a `pg_advisory_lock` on a dedicated session, released when the
lock is dropped. Steps that hit a lock timeout (SQLSTATE `55P03`) or deadlock
(`40P01`) are retried per `LockRetryPolicy` (default: 5s lock timeout, 9
retries, 4s backoff); use `LockRetryPolicy::from_env_vars` to configure it
from the environment.

### Adopting a legacy tracking table

`AdoptionConfig` with an `AdoptionVerifier` (for example `EntrySetVerifier`)
lets `deploy` take over a foreign migration-tracking table. After verification
the table is renamed to `_prax_migrations_legacy` and its entries are recorded
as resolved (`adopted`). Adoption runs only in `deploy` and is atomic;
adopted and baseline migrations cannot be rolled back.

See the migrations guide (`docs/src/pages/database/migrations.astro`) for the
CLI (`prax migrate deploy | resolve | history | rollback | reset | status | dev`,
`[migrate]` and `[migrate.adopt]` configuration).

## CLI

```bash
# Generate a new migration
prax migrate generate add_posts_table

# Apply all pending migrations
prax migrate up

# Rollback the last migration
prax migrate down

# Show migration status
prax migrate status

# View migration history
prax migrate history

# Rollback with reason
prax migrate rollback --reason "Schema change needed"
```

## License

Licensed under either of Apache License, Version 2.0 or MIT license at your option.

