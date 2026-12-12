# prax-redb

[redb](https://www.redb.org) driver for Prax ORM: an embedded, pure-Rust
database with no C dependencies and no server.

redb is a transactional key-value store without a query language. This crate
stores typed rows and indexes in it and executes the SQL that Prax's query
builders generate, so the normal client API works unchanged.

## Usage

```bash
cargo add prax-orm --no-default-features --features redb
# Used by the code that `#[derive(Model)]` generates
cargo add prax-query
cargo add serde --features derive
cargo add tokio --features macros,rt-multi-thread
```

```rust,ignore
use prax_orm::{Model, PraxClient, client};
use prax_orm::redb::RedbEngine;

#[derive(Model, Debug)]
#[prax(table = "users")]
struct User {
    #[prax(id, auto)]
    id: i64,
    email: String,
}

client!(User);

let engine = RedbEngine::file("app.redb").await?;
engine.ensure_table::<User>().await?;

let client = PraxClient::new(engine);
let user = client.user().create().set("email", "a@example.com").exec().await?;
let found = client
    .user()
    .find_many()
    .r#where(user::email::contains("example.com"))
    .exec()
    .await?;
```

Use `RedbEngine::in_memory()` for tests, and `RedbConfig` to set the cache
size, durability and write timeout.

## Creating tables

`ensure_table::<M>()` creates the table for a model, or adds the columns an
existing table lacks. A model does not expose its unique fields, column types
or defaults. For those, run DDL:

```rust
use prax_query::traits::QueryEngine;
use prax_redb::RedbEngine;

# #[tokio::main(flavor = "current_thread")]
# async fn main() -> Result<(), Box<dyn std::error::Error>> {
let engine = RedbEngine::in_memory().await?;
engine
    .execute_raw(
        "CREATE TABLE IF NOT EXISTS products (
             id INTEGER PRIMARY KEY,
             sku TEXT NOT NULL UNIQUE,
             price DECIMAL NOT NULL,
             created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
         )",
        vec![],
    )
    .await?;
engine
    .execute_raw("CREATE INDEX products_price ON products (price)", vec![])
    .await?;
# Ok(())
# }
```

Declare decimal columns as `DECIMAL`: Prax binds decimals as text, and only a
declared column compares and sorts them as numbers. A primary key made of one
integer (or untyped) column is numbered automatically when an insert leaves it
out, and numbers are never reused.

Also supported: `DROP TABLE`, `CREATE [UNIQUE] INDEX`, `DROP INDEX` and
`ALTER TABLE ... ADD COLUMN`. The `prax migrate` CLI does not support redb.

## What is supported

- All operations of the client: find, create, update, upsert, delete, their
  `_many` forms, count, aggregates, group by, cursors, relation includes and
  filters, and nested writes.
- Transactions, through `QueryEngine::transaction`.
- Lookups by primary key and by index for equality, `IN` and ranges,
  including leading columns of composite keys. Other queries scan the table,
  and sorting happens in memory unless it follows the primary key.

Joins, CTEs, set operations, window functions, `DISTINCT ON`, JSON operators,
views, `CHECK` constraints, generated columns and row locks return an
"unsupported" error.

## Behaviour to know about

- **One writer.** Reads run concurrently on snapshots, but redb allows a
  single write transaction. Others wait, and fail with a timeout after
  `write_timeout` (5 seconds by default). Inside a transaction, use only the
  engine passed to the closure: writing through the outer one waits for the
  transaction itself and times out.
- **Failed writes abort the transaction**, even if the closure handles the
  error, as in PostgreSQL. So does a nested `transaction` call that fails or
  is cancelled.
- **Foreign keys are not enforced.** They are accepted in `CREATE TABLE` and
  logged as a warning.
- **Comparisons convert to the declared type.** Text compared with a numeric
  column is read as a number, and numbers compared with a `TEXT` column as
  text. As in SQLite, untyped columns are compared as stored, and text that
  is not a number sorts after every number. An `IN` list is
  compared in one type common to all its items, and `COALESCE` and `NULLIF`
  convert their arguments in the same way. In arithmetic,
  text is only accepted together with a decimal.
- **`LIKE` is case-sensitive**, as in PostgreSQL and unlike SQLite. `ILIKE`
  ignores case.
- **Size limits.** Expressions may be nested 1000 levels deep, as in SQLite
  (a chain of `AND` or `OR` counts as one level), and extremely long
  conditions are refused with an error. JSON values may be nested 127 levels
  deep.
- **One process.** A database file can only be open in one process at a time.

## License

Licensed under either of Apache-2.0 or MIT at your option.
