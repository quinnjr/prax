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
use std::sync::Arc;

use prax_migrate::MigrateResult;
use prax_migrate::postgres::{BoxFuture, PgMigrator};
use prax_postgres::PgEngine;

/// A Rust data step (`rust = "backfill_slugs"` in a `migration.toml`).
/// For a transactional step, `engine` is bound to the step's transaction.
fn backfill_slugs(engine: &PgEngine) -> BoxFuture<'_, MigrateResult<()>> {
    Box::pin(async move {
        engine
            .batch_execute("UPDATE posts SET slug = lower(title) WHERE slug IS NULL")
            .await?;
        Ok(())
    })
}

let migrator = PgMigrator::builder()
    .url("postgres://user:pass@localhost/app")
    .migrations_dir("migrations")
    .data_step("backfill_slugs", Arc::new(backfill_slugs)) // a DataStepFn
    .build()
    .await?;

migrator.deploy().await?;          // apply pending migrations
let status = migrator.status().await?;
migrator.rollback_last().await?;
```

(The same example is compiled as a doctest in `src/postgres/mod.rs`.)

`build()` fails when the migrations directory does not exist or is not a
directory, and `deploy`, `status` and `reset` check it again, so a wrong
path never looks like "nothing to do". An applied migration whose directory
is missing from disk adds a warning to the deploy result (and is logged with
the `tracing` feature, by `status` too).

`PgMigrator` also provides dry-run (`.dry_run(true)`), `history`, `resolve`,
`accept_checksum`, `reset` / `reset_schema`, `rollback_last_with` and
`rollback_to`.

`.schema(...)` names the schema holding the `_prax_migrations` event log
only: migration SQL runs under the connection's `search_path`. `reset`
drops and recreates that schema (under the advisory lock) and redeploys.

A `resolutions.toml` in the migrations directory is loaded by `build()`, as
by `MigrationEngine`: skip, baseline, rename, accept-checksum,
force-apply and removed entries apply to deploy, dry run and status. A force-apply
entry re-runs a changed applied migration from its first step; if that
re-run fails part-way, the next deploy resumes it after the steps it
completed. A `Rename` entry
(`Resolution::rename(recorded_id, file_id, reason)`) says that the
migration whose directory has id `from_id` is recorded in the history as
the entry's `migration_id`: deploy records and looks it up under that id,
and `accept_checksum`, `resolve`, `rollback_last` and `rollback_to` take
either id (a full directory name names that directory exactly, and is not
found when that directory is gone; a bare id
that is one directory's recorded id and another's own id is refused as
ambiguous). When a recorded id names more than one directory (a `Rename`
onto another directory's own id), every operation refuses the ambiguous
configuration instead of recording two directories under one id.

When an applied migration's file changes, deploy fails with
`ChecksumMismatch`. If the change is intended, accept it with
`PgMigrator::accept_checksum(id, reason)` (CLI: `prax migrate resolve <id>
--checksum`), or with an `AcceptChecksum` entry in `resolutions.toml`, which
works with every engine; baselined and adopted migrations stay protected
from rollback. `rollback_last` and `rollback_to` (dry runs too) refuse a
migration whose file changed since it was applied until the change is
accepted that way, since its `down.sql` may not undo what was applied. The
checksum covers the up SQL and manifest steps, not `down.sql`.

### Upgrading a V1 migration table

A `_prax_migrations` table from older prax versions (a boolean
`rolled_back` column) is not upgraded automatically: `PgMigrator` refuses
it (deploy, status, dry run), and adoption cannot take it over. The error
carries the upgrade, which `Bootstrap::upgrade_sql(schema, v1_table,
log_table)` also returns: back up the database and run it once. In one
transaction it renames the V1 table to `<v1_table>_v1_backup`, creates the
event log and appends an `applied` event for each V1 row with
`rolled_back = false`. The applied migrations then show as applied, and
deploy runs only newer ones.

### Removed and squashed migrations

An applied migration whose directory is gone is reported by status
(`MigrationStatus::missing`) and warned about by deploy. When it was removed
on purpose (squashed into a baseline that existing databases record with
`resolve(id, true, reason)` and new ones run), acknowledge it with a
`Removed` entry in `resolutions.toml` (`Resolution::removed(id, reason)`;
CLI: `prax migrate resolve <id> --removed`), and it is no longer reported.
A removed migration cannot be rolled back.

```toml
[resolutions.20240101000000]
migration_id = "20240101000000"
action = { type = "removed" }
reason = "squashed into 20260301000000_baseline"
created_at = "2026-03-01T00:00:00Z"
```

### Migration directories and `migration.toml`

Each migration is a directory holding `up.sql` and (optionally) `down.sql`.
Add a `migration.toml` for multi-step migrations. With a manifest, its steps
are the migration (`up.sql` is read only when a step names it); `down.sql`
is still what rollback runs. Each completed step is recorded, so an
interrupted migration resumes where it stopped; resume is refused if a
completed step has changed. The checksum covers the manifest and every SQL
step.

A migration whose run failed at a step after its first is **partly
applied**: the steps before the failed one stay committed. It is still
pending, and `MigrationStatus::partly_applied` lists it (with the step that
failed; also when its directory is gone). The CLI's `prax migrate status`
shows it as `◐ Partly applied (step N of M failed)` and exits non-zero.
`deploy` refuses to run (applying nothing) while one's directory is gone:
it cannot finish it, so restore the directory or resolve the migration.
`rollback_last` and `rollback_to` refuse to run while one is partly applied,
since they would undo an earlier migration its committed steps may use.
Recover it in one of two ways:

- fix the failing step and `deploy` again: it resumes at that step and
  finishes the migration (CLI: `prax migrate deploy`);
- revert the steps it applied by hand, then mark it rolled back with
  `resolve(id, false, reason)` (CLI: `prax migrate resolve <migration>
  --rolled-back`).

```toml
# migrations/20260301000000_backfill_emails/migration.toml
baseline = false          # optional; true marks the [migrate.adopt] baseline
snapshot = "schema.json"  # optional JSON schema snapshot in this directory

# At least one step; each has exactly one of sql, rust or drop_legacy.
[[steps]]
sql = "schema.sql"        # a file in this directory (paths cannot leave it)

[[steps]]
rust = "backfill_emails"  # registered with PgMigratorBuilder::data_step

[[steps]]
sql = "index.sql"
transactional = false     # default true; false: no transaction, no retry

[[steps]]
drop_legacy = [
  { trigger = "users_audit", table = "users" },       # schema optional
  { function = "audit_fn", args = "integer, text" },  # schema optional
]
```

Unknown keys are errors. The migration `AdoptionConfig` adopts as its
baseline must say `baseline = true`; for a plain `up.sql` baseline that is:

```toml
# migrations/20260101000000_baseline/migration.toml
baseline = true

[[steps]]
sql = "up.sql"
```

Without it, adoption is refused with the exact `migration.toml` to write.

Checksums are SHA-256. Migrations recorded with the older checksum still match.
Two migration directories with the same id are an error, as is a
`drop_legacy = []` step, an `up.sql` or SQL step with no statement (empty,
or only whitespace and comments), and so is a `<timestamp>_<name>` directory holding
none of `up.sql`, `migration.sql` or `migration.toml`. A directory without
a `<timestamp>_<name>` name is ignored unless it holds one of those files:
then it is refused, deliberately, since a misnamed migration would otherwise
be skipped without a word.

Each transactional SQL step (`up.sql`, or a manifest step without
`transactional = false`) runs in a transaction prax opens, together with its
`StepApplied` event. A top-level `BEGIN`, `START TRANSACTION`, `COMMIT`,
`ROLLBACK`, `ABORT` or `END` statement in it is refused when the migration
is loaded; put such SQL in a step with `transactional = false`. Statements
inside strings, quoted identifiers, comments, dollar-quoted bodies (PL/pgSQL
`BEGIN ... END`) and `BEGIN ATOMIC ... END` function bodies do not count.

### Locking and retry

Deploys hold a `pg_advisory_lock` on a dedicated session, released when the
lock is dropped. Transactional steps that hit a lock timeout (SQLSTATE
`55P03`) or deadlock (`40P01`) are retried per `LockRetryPolicy` (default: 5s
lock timeout, 9 retries, 4s backoff). Non-transactional steps
(`transactional = false`) are never retried: nothing rolled the failed
attempt back, so deploy records one `Failed` event and returns the error
(SQLSTATE kept). A failed `CREATE INDEX CONCURRENTLY` leaves an `INVALID`
index; find it through `pg_index.indisvalid` and drop it before deploying
again. Use `LockRetryPolicy::from_env_vars` to configure it
from the environment (the CLI reads `PRAX_MIGRATE_LOCK_TIMEOUT_MS` and
`PRAX_MIGRATE_LOCK_RETRIES`, which override `[migrate]`). A lock timeout must
be between 1ms and `i32::MAX` ms; `build()` refuses anything else. The lock
session uses TCP keepalives, and deploy stops before the next migration if
that session dies.

### Shadow databases

`ShadowDatabase` runs each step the way `deploy` does: transactional steps in
a transaction with `SET LOCAL lock_timeout`, non-transactional steps as one
plain batch, with session state reset between steps, so it predicts deploy
failures (for example `CREATE INDEX CONCURRENTLY` in a transactional step).
The base must be a `postgres://` URL. `auto_cleanup` drops a shadow still
`Ready` when it is dropped, waiting at most 10 seconds (on timeout a warning
names the database, which may be left behind). `timeout_seconds` is the connect timeout;
like deploy, shadow connections have no statement timeout unless you set one
with `with_statement_timeout`.

### Adopting a legacy tracking table

`AdoptionConfig` with an `AdoptionVerifier` (for example `EntrySetVerifier`)
lets `deploy` take over a foreign migration-tracking table. After verification
the table is renamed to `_prax_migrations_legacy` and the baseline migration
(the first migration, marked `baseline = true` in its `migration.toml`, see
above) is recorded as adopted (`Resolved { "adopted" }`); the legacy table's
individual entries are verified, not recorded. Adoption runs only in `deploy` and is atomic;
adopted and baseline migrations cannot be rolled back.

See the migrations guide (`docs/src/pages/database/migrations.astro`) for the
CLI (`prax migrate deploy | resolve | history | rollback | reset | status | dev`,
`[migrate]` and `[migrate.adopt]` configuration).

## CLI

The `prax` CLI (`prax-orm-cli`) drives the PostgreSQL runtime through
`prax migrate`:

```bash
# Development: apply pending migrations, diff the schema against the
# database, write a new migration (up.sql, plus down.sql when every
# statement can be undone) and apply it
prax migrate dev --name add_posts_table
prax migrate dev --name add_posts_table --create-only   # write, don't apply

# Production: apply every pending migration (or preview with --dry-run)
prax migrate deploy
prax migrate deploy --dry-run

# Show the SQL the schema needs, without writing or applying it
prax migrate diff

# Applied and pending migrations, sorted by id; flags modified ones and
# then exits non-zero (deploy refuses to run until they are resolved), as
# it does for a partly applied one ("◐ Partly applied", see above)
prax migrate status

# Record a decision without running anything
prax migrate resolve 20260101000000_add_posts_table --applied
prax migrate resolve 20260101000000_add_posts_table --rolled-back
prax migrate resolve 20260101000000_add_posts_table --checksum

# Roll back the last migration, or back to (not including) a target
prax migrate rollback --reason "Schema change needed"
prax migrate rollback --to 20260101000000_add_posts_table

# The event log, for every migration or one
prax migrate history
prax migrate history --migration 20260101000000_add_posts_table

# Drop and recreate the configured schema, then deploy (development only)
prax migrate reset
```

`migrate dev` warns about list relations no foreign key backs: implicit
many-to-many relations (`Post.tags Tag[]` with `Tag.posts Post[]`), which
are not supported yet (no join table is generated), and lists whose target
has no field pointing back. The warning shows the explicit join model to
write instead.

Commands that take a migration accept its directory name, which always
names that directory, or its bare id. In a rename chain a bare id can be one
directory's recorded id and another directory's own id; it is then refused
as ambiguous, and the error asks for the directory name.

## License

Licensed under either of Apache License, Version 2.0 or MIT license at your option.

