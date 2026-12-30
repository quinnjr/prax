# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.20.0] - 2026-12-30

### Added

- **schema**: a field or enum variant whose attributes do not fit on one
  line can list them in a `{ ... }` block, one per line and without the
  `@` (`slug String { unique` / `map "url_slug" }`). Inside a block the
  parentheses are optional (`map "x"` is `map("x")`), and an attribute's
  named arguments can go in a nested block, one `key: value` per line
  (`relation { fields: [authorId]` / `references: [id] }`). Model-level
  attributes take the same forms after `@@` (`@@index [embedding] { type:
  Hnsw ... }`). A block and the inline form parse to the same schema;
  existing schemas parse unchanged, with one exception: in an enum, a
  bare name on the same line after a `@@` attribute without arguments
  (`@@deprecated User`) is now refused as ambiguous; put the variant on
  its own line. A schema that uses a block does not parse with 0.19 or
  earlier.
- **schema**: `@@check` and `@@index`/`@@unique` with expression keys keep
  their parentheses and can take their named arguments in a block
  (`@@check(number >= 1) { map: "positive" }`); their argument lists and
  key lists may break across lines.
- **schema**: lists and argument lists in an attribute may break across
  lines, with an optional trailing comma, and an attribute value may be a
  triple-quoted string (`"""..."""`), which is kept exactly as written.
- **cli**: `prax format` keeps every line within 100 columns. A field that
  fits stays on one line; one that does not becomes a block, and an
  attribute that still does not fit moves its named arguments into a block
  of its own or breaks its list one item per line. Only a single-line
  string longer than the limit is left over it. `prax format --check`
  fails on a schema with a line it would re-lay.

### Changed

- **cli**: `prax format` no longer pads a field that has no attributes
  with trailing spaces. The first run on a schema formatted by an earlier
  version removes them.
- **cli**: `prax import` writes its schema in the layout `prax format`
  writes (four-space indent, aligned columns, lines within 100 columns)
  instead of a layout of its own.
- **cli**: `prax db pull` breaks a `@@timescale.*` attribute past 100
  columns into one argument per line.

### Fixed

- **schema**: a comment line of four or more slashes (a `//////` banner)
  is a plain comment, not the documentation of the item below it, and a
  documentation line keeps its indentation past `/// `, which is how it
  marks a code block or a nested list.
- **codegen**: the GraphQL plugin writes a `@deprecated` reason as an
  escaped string, and a bare `@deprecated` tag as the directive without a
  reason instead of `reason: ""`. Generated Rust doc comments are hidden
  from doctest collection (`cfg_attr(not(doctest), doc = ...)`), so an
  example in a schema comment is not compiled as a doctest in the crate
  that uses the generated code. Tag lines
  (`@deprecated ...`, `@validate: ...`) are left out of generated Rust
  doc comments and of GraphQL descriptions. With the async-graphql
  derives enabled, a field's description is emitted as its doc comment,
  which async-graphql reads, instead of a `desc` key it does not have.

## [0.19.0] - 2026-12-29

### Added

- **schema/query/codegen**: `@increment_on_change([passwordHash, status])`, or
  `#[prax(increment_on_change(password_hash, status))]` on a derived model, is
  a counter that every typed update increments, in the same statement, when it
  changes a listed column: update, update many, the update branch of an upsert
  and nested writes. New: `prax_query::change_counter::ChangeCounter`,
  `Model::CHANGE_COUNTERS`, `NestedWriteOp::Counted`,
  `SqlDialect::distinct_sql` and `SqlDialect::json_sql`.
  `NestedWriteBuilder::build_disconnect_sql` takes the related model as a type
  argument, as its siblings do.
- **redb**: `CASE`, `IS [NOT]` between any two values, and
  `IS [NOT] DISTINCT FROM`.
- **migrate/cli**: adopting a legacy tracking table compares the database with
  what the baseline builds, and refuses with every difference listed. It does
  so again with the legacy table locked, as every `AdoptionVerifier` now does.
  `prax migrate snapshot` writes that to `catalog.txt` in the baseline's
  directory. New in `prax_migrate::postgres`: `Catalog`, `CatalogVerifier`
  and `CATALOG_FILE`; new `[migrate.adopt]` key and public field of
  `AdoptionConfig`: `verify_catalog`.
- **schema/migrate/cli**: `@comment("...")` and `@@comment("...")` are the
  comments of a column and a table on PostgreSQL. Migrations set, change and
  (with an empty text) remove them; one the schema does not declare is left,
  with a warning. `prax db pull --comments` writes them. New:
  `prax_migrate::comments::CommentDiff` and the public field `comments` of
  `ModelDiff` and `ModelAlterDiff`.
- **migrate/query**: `prax_migrate::record_server_version` and the new public
  fields `DatabaseSchema::server_version` and
  `SchemaDiff::explicit_timestamps`.
- **migrate/query**: `prax_migrate::record_foreign_key_index` and the new
  public field `TableInfo::foreign_key_indexes`: the foreign keys of a MySQL
  table that have an index the server made for them.
- **migrate/query**: `prax_migrate::record_column_dependent`, the new public
  field `ColumnInfo::dependents` with its type `ColumnDependent`, and
  `prax_query::introspection::queries::dependents_query`: what SQL Server
  refuses to change a column under.
- **migrate/query**: `prax_migrate::record_unordered_indexes`, the new public
  field `TableInfo::ignores_index_order`, and
  `prax_query::introspection::mysql_ignores_index_order`.
- **migrate/query**: `prax_migrate::record_implicit_default`, the new public
  field `ColumnInfo::implicit_default`, and `prax_query::introspection`'s
  `is_implicit_mysql_default` and `mssql_column_default`.
- **migrate/query**: `prax_migrate::MARIADB_JSON`, the new public field
  `ColumnInfo::column_options`, and `prax_query::introspection`'s
  `mysql_column_options` and `mysql_column_default`.
- **schema/cli**: SQL Server and DuckDB are providers of a schema's
  `datasource` and of `PraxConfig`: `provider = "mssql"` (or `"sqlserver"`,
  `"sql_server"`) and `"duckdb"`. `"pg"`, `"sqlite3"` and `"mongo"` are read
  in a schema as in `prax.toml`. New: `DatabaseProvider::ALL`, `aliases()`
  and `accepted_names()`.
- **migrate/query**: `prax_migrate::record_column_type`,
  `prax_query::introspection::mssql_column_type` and the new public field
  `ColumnInfo::column_type`, the column's type in full on MySQL and SQL
  Server.
- **schema/cli/mysql**: `provider = "mariadb"` is supported wherever `mysql`
  is: in a schema's `datasource`, where it was silently read as PostgreSQL,
  in the runtime `PraxConfig`, which refused it, and in `prax db seed`.
  `prax-mysql` takes `mariadb://` URLs, as the documentation says.
- **cli**: `[schema] path` in `prax.toml`, a file or a directory, is read by
  every command that reads the schema, and is where `db pull` and `import`
  write by default. The documentation described it, but it was ignored.
  `--schema` and `--output` override it.
- **cli**: without `--schema`, and when `prax/schema.prax` does not exist,
  every command that reads the schema (`validate`, `format`, `generate`,
  `migrate dev`, `migrate diff`, `db push`) reads the directory
  `prax/schema/`, as `--schema prax/schema` does. When `prax/schema.prax`
  exists nothing changes. `db pull` and `import`, whose default output is
  `prax/schema.prax`, refuse to create it beside a schema directory (it
  would be read in the directory's place) without `--force` or `--output`.
  `prax init` beside a schema directory, or over a `prax.toml` that sets
  `[schema] path`, keeps that schema and creates no `prax/schema.prax`.
- **codegen**: the query macros (`find_many!` and the others) find the
  schema as the CLI does when `PRAX_SCHEMA` and `[generator.client] schema`
  are not set: `[schema] path`, `prax/schema.prax`, then `prax/schema/`. Any
  of these settings may name a directory. A file added to it is noticed the
  next time the crate is compiled.
- **schema/migrate/cli**: a column of `@@index` and `@@unique` can have a
  sort order: `@@index([userId, createdAt(sort: Desc)])`, with `nulls:
  First` or `nulls: Last` on PostgreSQL. It combines with `where:`,
  `type: BTree`, `ops:` and `map:`; `db pull` writes it, and `migrate dev`
  and `migrate diff` compare it (a changed order recreates the index, a
  spelled-out default does not). Until now such an index was left alone
  with a warning, and pulled as a comment. A `@@unique` with an order is a
  unique index, not a constraint. MySQL, SQLite and SQL Server support
  `sort: Desc` (not `nulls:`); DuckDB refuses both.
- **schema/migrate/cli**: CHECK constraints, on PostgreSQL:
  `@@check(iff(state = Merged, mergedAt is not null), map: "merged")`. The
  condition is an expression on the model's fields, checked against their
  types: comparisons, `in [...]`, `is null`, `and`/`or`/`not`, `+`/`-`, and
  `iff`, `both_or_neither`, `exactly_one`, `not_both`, `is_distinct_from`,
  `coalesce`, `lower` and `now`. `migrate dev` and `migrate diff` create,
  compare, rename and drop them, and `db pull` writes them. One whose
  condition a schema cannot declare (it has a cast of its own, `LIKE`, or is
  `NOT VALID` or inherited) is left alone, with a warning. On other
  databases `@@check` is a schema error.
  `detect_drift` reports them in the new `SchemaDrift::check_differences`.
- **schema/migrate/cli**: an index's `where:` can be such an expression too
  (`where: state in [Draft, Open]`), and `db pull` writes one where it can.
  SQL in a string still works, and the two are compared by meaning.
- **schema/migrate/cli**: a key of `@@index` and `@@unique` can be an
  expression, on PostgreSQL: `@@unique([lower(email)])`,
  `@@index([coalesce(sentAt, failedAt)])`, or `@@unique([true])` for a table
  of at most one row. It is written as in `@@check`, without `now()`, takes
  no `sort:` or `nulls:`, and mixes with fields, `where:`, `ops:` and `map:`.
  `migrate dev` and `migrate diff` create, compare and drop such an index,
  and `db pull` writes it. Such a `@@unique` is a unique index, not a
  constraint, and is no key a relation can reference.
- **schema/migrate**: the keys of `@@index` and `@@unique` can be given as
  `fields:`, and after other arguments (`@@index(map: "a", [id])`).

- **schema/migrate/cli**: a PostgreSQL sequence of its own is declared with
  `sequence TicketNumber { start = 1000 @@map("ticket_number_seq") }`:
  `type`, `start`, `increment`, `min`, `max`, `cache` and `cycle`, each with
  PostgreSQL's default. Migrations create, alter and drop it (the drop needs
  `--allow-destructive`), and `db pull` writes it. An undeclared sequence a
  column's default uses is kept, with a warning. An undeclared one nothing
  uses, which was ignored, is now reported as a drop held back. New:
  `Schema::sequences`, `SchemaDiff::{create,alter,drop}_sequences`.

- **schema/migrate/cli**: a PostgreSQL search column is declared with its
  fields and weights: `search String? @db.TsVector @generated(tsvector(
  language: "english", weights: { title: A, content: B }))`. `db pull` writes
  one so. New: `AttributeValue::SearchVector` and `Model::generated`.
- **migrate/cli**: what generates a PostgreSQL column is read, pulled and
  compared. `@generated` was only used to create a column: a changed
  expression was ignored, and `db pull` wrote an ordinary column. A changed
  one is dropped and added again, with its indexes, CHECK constraints and the
  views on it. Removing `@generated` keeps the values. Adding it to an
  ordinary column loses them, so it needs `--allow-destructive`.

### Changed

- **migrate** (breaking): adoption without a `catalog.txt` in the baseline's
  directory is refused. Write it with `prax migrate snapshot`, or set
  `verify_catalog = false`.
- **migrate**: on MySQL, MariaDB, SQL Server and SQLite, the default of a list
  is the JSON array it is stored as (`'["a"]'`), not PostgreSQL's `'{a}'`. The
  next migration changes the default of existing columns (on SQLite, which
  cannot, it warns); rows that got the old one keep it, and have to be
  updated by hand.
- **migrate**: on MySQL before 8.0.13, a default it cannot take, that is
  `@default(uuid())` or any on a text or JSON column, is an error that says
  what to declare instead; the migration failed with a syntax error (1064). A
  `@db.Text` with a default, a `VARCHAR(255)` until 0.18.1, is one: before
  upgrading, declare such a field `@db.VarChar(n)` or remove the default.
- **migrate**: **breaking** on SQL Server: `@db.DateTime2(n)` creates a
  `DATETIME2(n)`; the precision was ignored, for 7. The next migration changes
  existing columns, rounding their values to `n` digits.
- **migrate**: **breaking** on MySQL and MariaDB: `@db.Text` is a `TEXT`
  column; it was created as `VARCHAR(255)`. The next migration changes
  existing ones to `TEXT` (a `MEDIUMTEXT` or `LONGTEXT` is left alone). In a
  primary key, unique, index or foreign key, where MySQL refuses `TEXT`, it
  is an error. Remove `@db.Text` there: a plain `String` keeps an existing
  column as it is, whatever its type. Or declare `@db.VarChar(n)`, with `n` no
  less than the longest value: the migration fails on a longer one.
- **migrate/cli**: on MySQL and SQL Server, a change of nullability alone is
  applied; it was a comment in the migration. The next migration makes the
  changes left out until now, and one to `NOT NULL` fails if there are NULLs.
- **cli**: on MariaDB, `db pull` writes `Json` for a `JSON` column, not
  `String`. A schema with `String` there still matches.
- **schema/import**: an unknown `provider` in a schema's `datasource`, or in
  an imported Prisma schema, is an error that lists the accepted names. It
  was read as PostgreSQL without a word. Prisma's `cockroachdb` is still
  imported as `postgresql`.
- **schema/import**: new variants `SqlServer` and `DuckDB` of
  `ast::DatabaseProvider`, and `Mssql` and `DuckDb` of
  `config::DatabaseProvider`: code that matches these exhaustively needs
  updating. `prax_import`'s `SchemaBuilder::with_datasource` returns a
  `Result`.
- **schema**: new variant `ast::DatabaseProvider::MariaDB`: code that matches
  the provider exhaustively needs updating. `is_mysql()` is true for it and
  for `MySQL`.
- **migrate**: on SQL Server, a `String` column in a primary key, unique,
  index or foreign key is created as `NVARCHAR(450)` instead of
  `NVARCHAR(MAX)`, which SQL Server refuses there. That is 900 bytes, the
  most a clustered key can hold. `@db.VarChar(n)` or `@db.NVarChar(n)` sets
  another length. Existing columns are not changed: `migrate dev` and
  `migrate diff` warn when one becomes part of a key or index, with the
  `ALTER COLUMN` to run first if it is `NVARCHAR(MAX)`.
- **migrate**: on SQL Server, a field's `@unique` is now created. Until
  0.18.1 it was left out of new tables and columns without a word, so the
  next `migrate dev` or `migrate diff` adds the missing constraints; it
  fails if there are duplicates. SQL Server's UNIQUE allows one NULL.
- **import**: `PrismaFieldAttribute::Unique` is now a struct variant with
  `map` and `descending`.
- **schema/migrate**: new variant `AttributeValue::IndexFieldList` and new
  public fields `IndexField::nulls`, `IndexDiff::orders` and
  `prax_migrate::IndexInfo::orders`: code that matches or builds these
  exhaustively needs updating.
- **migrate/cli**: an index on an expression that a schema can now declare,
  and yours does not, is dropped by the next `migrate dev`, which left it
  alone until now. `migrate dev` and `migrate diff` warn about each, with the
  `@@index` or `@@unique` line that keeps it.
- **schema**: an `@@index` or `@@unique` without a list of fields is an
  error. It was skipped, and nothing was created.
- **schema**: an index's `where:` that compares a time with a time zone and
  one without is an error: PostgreSQL refuses such an index.
- **schema/migrate**: new variant `ast::AttributeValue::IndexKeyList`, and new
  fields `IndexDiff::expressions`, `prax_migrate::IndexInfo::expressions` and
  `prax_query`'s `IndexColumn::expression` and `IndexInfo::is_exclusion`: code that matches the values
  exhaustively, or builds these by hand, needs updating.
- **migrate/cli**: a CHECK constraint that the schema does not declare, and
  could, is now **dropped** by `migrate dev`: until 0.18.1 migrations ignored
  them all. Before the first `migrate dev`, declare them, or run `db pull`,
  which writes them. `migrate dev` and `migrate diff` warn about each one
  they drop, with the `@@check` line that keeps it.
- **schema/migrate**: new variant `AttributeValue::Expr` and new public
  fields `IndexDiff::condition`, `ModelDiff::checks`, `ModelAlterDiff::add_checks`, `drop_checks` and
  `rename_checks`: code that matches or builds these exhaustively needs
  updating.
- **migrate/cli**: an index with a sort order that the schema does not
  declare is now **dropped** by `migrate dev`, like any other undeclared
  index. Until 0.18.1 these indexes were reported as never compared, dropped
  or recreated. Before the first `migrate dev`, declare them, or run `db
  pull`, which writes them. `migrate dev` and `migrate diff` warn about each
  one they drop, or recreate without its order, with the `@@index` line that
  keeps it.
- **cli**: commands that read the schema now read `prax.toml` for `[schema]
  path`, so an invalid `prax.toml` fails `validate`, `format` and `import`,
  which ignored it before.
- **migrate**: on SQLite, removing or changing a `@unique` or `@@unique` that
  was created with its table is an error: SQLite cannot drop the constraint,
  and the SQL generated before failed when it ran.
- **migrate**: on MySQL and SQL Server, a new table's foreign keys are added
  after every table and index is created, not in `CREATE TABLE`.
- **import**: `PrismaModelAttribute::Id` is now a struct variant, and `Id`,
  `Unique` and `Index` have a `map`; the fields of the last two are
  `PrismaIndexField`s.
- **migrate/cli**: an existing descending index column is now compared. On
  PostgreSQL, an `@@index` or `@@unique` declared without the order of the
  database's index of that name (which was taken to be it) is a change:
  add `sort:`/`nulls:` to keep the index. MySQL, SQLite and SQL Server
  index columns are now read as descending where they are, instead of
  always ascending.

### Fixed

- **query**: `increment`, `decrement`, `multiply` and `divide` in the update
  of an upsert. PostgreSQL refused the statement: the column was ambiguous.
- **query**: a nullable column that is not text can be read when it has a
  value, on SQLite, DuckDB, MySQL, SQL Server, Cassandra, ScyllaDB and
  MongoDB. Reading one failed with "not text".
- **codegen**: writing through a relation whose foreign key the model itself
  holds (`team: { connect: ... }` on the model with `teamId`) does not compile.
  It set the primary key of the related row. Set `teamId` instead. Derived
  models have no `connect` and `create` for such a relation any more. Neither
  does writing through a relation whose key is of several columns or does not
  refer to the primary key: the key got the wrong value. Nor does writing
  through a one-to-one relation that does not tell which side has the key,
  such as by a primary key that both rows share: mark the generated one
  `@auto` or `@default(uuid())`, or set the key as a field.
- **query**: a nested `create` of rows with different columns puts each value
  in its own column. It went by the columns of the first row.
- **codegen**: with several relations between two models, a nested write goes
  by the fields that the relation states, or else by its name. It wrote the
  foreign key of the first.
- **codegen**: a derived `#[prax(relation(...))]` field that is not a `Vec` is
  a clear error. It never compiled.
- **codegen**: nested writes in macros, and the precompiled SQL constants of a
  schema's models, name columns: `@map` was ignored.
- **query**: connecting a row that does not exist is a "not found" error, also
  when it is the only one.
- **mssql**: a row with a `NULL` in a column that is not `INT` can be read.
- **mysql**: an update counts the rows it finds, not only those it changes, as
  on other databases. A nested update to the values a row already had failed
  with "not found", and an upsert with nested writes inserted the row again.
  `execute_raw` of an upsert that changes nothing returns 1, not 0.
- **postgres/mysql/sqlite**: `QueryEngine::in_transaction` is true for the
  engine a transaction's closure gets. It was always false.
- **query/cli**: `prax db pull --comments` writes each line of a table's
  comment as documentation. A comment of several lines made a schema that
  does not parse.
- **schema**: the `@@sql` of a view can be its whole `CREATE VIEW name AS`
  statement. It was written after another one, which no database takes. One
  that says more, or creates another view, is an error.
- **schema**: `@@sql("""...""")` is read inside a view, as documented, and an
  index's `where:` can be in three quotes. `prax format` keeps SQL of several
  lines in them.
- **migrate**: an optional `@auto` column settles. Its `NOT NULL`, which
  `SERIAL` brings, was dropped by the next migration.
- **schema**: a view can have a relation to a model on one of its fields.
  `prax validate` said that the field did not exist.
- **cli**: `prax format` keeps comments, each with the item it is above, or
  after on its line. It deleted every comment from the file.
- **schema**: `///` lines are the documentation of the item right below them,
  as documented: they are in the generated code. They were ignored.
- **cli**: `db pull` writes a column as `@auto` when it is what `serial`
  makes, key or not, and otherwise its `nextval(...)` and the sequence: one
  that is shared, has other options or fills a nullable column. A new
  database lacked the sequence, or had another.
- **migrate**: `@auto` on a `@db.SmallInt` column is a `SMALLSERIAL`. It had
  no sequence.
- **migrate**: a generated column is added after the columns it reads and
  their type changes, and dropped before them. PostgreSQL and SQL Server
  refused the others.
- **typegen**: documentation with `*/` in it does not end its comment.
- **schema**: a whole number that is too large is an error. It panicked.
- **postgres**: a `String @db.TsVector` field is read, as PostgreSQL prints
  it. Reading a row with one failed.
- **codegen/typegen**: create and update inputs leave out `@generated` and
  aggregate fields, which cannot be written.
- **migrate**: a PostgreSQL `@generated` column that is not optional is
  created `NOT NULL`, and one with `@unique` with its constraint. Both were
  left out.
- **cli**: `prax format` keeps `policy`, `serverGroup` and `@@sql` blocks. It
  deleted them from the file.
- **cli**: `db pull` writes a default as SQL (`dbgenerated`) when a value of
  the schema would not be all of it: a number with more digits than a float
  keeps, a cast that cuts or rounds (`'abc'::varchar(2)`), `CURRENT_DATE`,
  an enum value named `true`, a list of enum values with a NULL.
- **migrate/cli**: the index of an EXCLUDE constraint is left alone, with a
  warning. `migrate dev` tried to drop it, which PostgreSQL refuses, and `db
  pull` wrote it as a plain index.
- **cli**: on PostgreSQL, a column whose type is an enum of another schema is
  `Unsupported("other.Mood")`, which migrations leave alone. It was taken for
  the enum of the same name in the migrated schema.
- **schema**: a pulled `Unsupported(...)` or `Bit` column with a literal
  default validates.
- **cli**: `db pull` says in a comment that it leaves out an index on a column
  of a type prax cannot map. It said nothing.
- **cli**: `db pull --include-materialized-views` writes a view's index that a
  schema cannot declare (with `INCLUDE`, say) as a comment. It wrote
  `@@index([], ..., unmanaged: true)`, from which `migrate dev` made invalid SQL.
- **migrate**: a materialized view with such an index can be changed and rolled
  back. The view is recreated without the index, and a warning says so.
- **cli**: `db pull` writes a list's default as a list (`@default([])`, not
  `"{}"`), and one that a schema has no value for (`NaN`, an infinity, `money`,
  a list with a NULL) as `dbgenerated("...")`. `prax validate` refused them.
- **migrate**: an index's `where:` can end in a `--` comment.
- **migrate/cli**: a partial index of a materialized view is no longer dropped
  and created again by every `migrate dev` when PostgreSQL writes its `where:`
  another way.
- **migrate**: on MySQL and MariaDB, a variant added to an enum is added to a
  native `ENUM` column of it; the diff reported no changes, and a default of
  the new variant failed (error 1067). Variants the schema lacks stay. One
  that differs from an existing one in case only is warned about.
- **migrate**: on MySQL and MariaDB, a time default such as
  `@default("2020-01-01")` no longer repeats on every diff: it is compared as
  the server completes it, `2020-01-01 00:00:00`.
- **migrate**: `Json` and list fields such as `String[]` no longer repeat on
  every diff on SQL Server, nor lists on MySQL, MariaDB and SQLite.
- **migrate/cli**: on MySQL and MariaDB, a foreign key with `onDelete` or
  `onUpdate` is no longer dropped and added again on every diff: its actions
  are read, where `NO ACTION` was assumed. `db pull` writes them. A schema
  pulled before lacks them, so the next migration would take the action off
  the foreign key: before upgrading, pull again or add them.
- **cli**: on MySQL and MariaDB, `db pull` writes the default of an `ENUM`
  column as the variant, `@default(A)`; `@default("A")` was refused by prax
  itself.
- **migrate/cli**: on SQL Server, a default too large for an `INT`, such as
  `@default(9007199254740993)`, no longer repeats on every diff, and `db pull`
  no longer writes a point after it.
- **migrate/cli**: on MariaDB, a change of a column's nullability, type or
  default keeps its `CHECK`; the `MODIFY COLUMN` deleted it without a word.
- **migrate/cli**: on MariaDB, removing `@default(now())` from a required
  `TIMESTAMP` removes it (`SET STATEMENT explicit_defaults_for_timestamp = 1
  FOR ALTER TABLE ...`); it was reported as no change. This needs MariaDB
  10.3.36, 10.4.26, 10.5.17, 10.6.9 or later. Where the setting is off, as it
  is by default before 10.10, almost any later change of the table, such as
  `ADD COLUMN` or `CREATE INDEX`, makes the server give the default back.
  Every statement prax writes for such a table therefore has the prefix; a
  change made without prax needs it too, for prax does not report that the
  default is back. So has the one that creates the table or adds the column,
  where the first such column of a table was given that default. The rows
  already there then get `0000-00-00 00:00:00`, as on MySQL 8, where they got
  the time of the migration: see the next entry.
- **migrate**: on MySQL and MariaDB, a migration that adds a required
  `DateTime` or `Date` without a default to an existing table has a warning.
  The rows already there get `0000-00-00 00:00:00` in a `TIMESTAMP`, which is
  no date and cannot be read as one, without an error; in a `DATETIME` or
  `DATE` MariaDB does the same and MySQL refuses it. Give the column a
  `@default(...)`, or add it optional, fill it, and make it required later. So
  does one that makes an optional `TIMESTAMP` required: MariaDB gives the rows
  where it is `NULL` the time of the migration.
- **migrate**: on MySQL and MariaDB, replacing an index that a foreign key
  needs works together with a new type of one of its columns: `DROP INDEX`,
  `MODIFY COLUMN` and `ADD INDEX` are one `ALTER TABLE`.
- **migrate/cli**: on MySQL and MariaDB, removing the last index a foreign key
  can use works: the migration adds the one the server would have made for it,
  named as the foreign key. The server refused it (errors 1553 and 1025).
  Where that cannot be done, as for a primary key that changes, the diff is an
  error that says which `@@index` to add first. Indexes that go and those that
  come are one `ALTER TABLE`: the server drops the one it made for an unnamed
  foreign key by itself as soon as another can take its place, so dropping it
  afterwards failed (error 1091), and an index could go before its replacement
  was there (error 1553).
- **migrate/cli**: on MySQL and MariaDB, a schema can declare the index of a
  foreign key under the name of the foreign key
  (`@@index([userId], map: "posts_user_fk")`). `db pull` leaves that index out,
  as the server makes it, and every diff created it again (error 1061).
  Dropping or renaming the foreign key drops the index the server made for it
  in the same migration, not in the next one, and the down migration of an
  index that takes its place works.
- **migrate**: on MySQL and MariaDB, an index the schema declares stays when a
  foreign key is added, renamed or replaced, or the primary key changes. The
  server drops one it made for a foreign key by itself when the index of
  another foreign key, or the primary key, begins with the same columns, so the
  next diff was not empty. The migration now drops and adds such an index
  first, which builds it again; so does one that drops a foreign key on those
  columns and keeps the index. An index beside another that begins with the
  same columns is not built again, for the server did not make it. The down of
  a primary key that takes the place of such an index works (errors 1553 and
  1025).
- **migrate**: on MySQL and MariaDB, a new foreign key whose name an index on
  other columns has is an error of the diff that says which `@@index` to add,
  unless a foreign key added before it has an index for both; the migration
  failed halfway (error 1061).
- **migrate**: on MySQL and MariaDB, an index can take the name of a full-text
  index that is renamed in the same migration (error 1061), and a migration
  that turns several full-text indexes into others has a down.
- **migrate**: on MySQL and MariaDB, a full-text index can take the name of the
  index the server made for a foreign key, if the foreign key can use another;
  if not, the diff says which `@@index` to add. The migration failed halfway
  (errors 1091 and 1061).
- **migrate**: on SQL Server, MySQL and MariaDB, computed columns are dropped
  before the columns they read; the server refused it (errors 5074, 3108 and
  1054).
- **migrate/cli**: on MySQL and MariaDB, a time default with a zone, such as
  `@default("2020-01-01T10:00:00Z")` or, of a `Time`, `@default("10:00:00Z")`,
  is written in UTC without it; the server refused it. A `TIMESTAMP` default
  is read in the time zone of the session that runs the migration, so run it
  in UTC.
- **migrate/cli**: on MySQL and MariaDB, the default of a `BIT` column no
  longer repeats on every diff, and `db pull` writes `@default(true)` or
  `@default(false)` for a `BIT(1)`.
- **cli**: `db pull` gives each foreign key a field name of its own; two to
  the same table had the same, and the next diff dropped them and added one
  back. It also writes the name of a foreign key that is not prax's default
  (`map:`), where the next diff renamed it, or dropped it and added it again.
  Pulling again on MySQL, MariaDB, SQL Server or SQLite can change the
  generated client: of relations that had the same name, the first keeps it
  now and the others get a number (`user`, `user_2`); before, the last one was
  the one the client had.
- **migrate/cli**: on MariaDB, a `Json` field on a `LONGTEXT` whose `CHECK`
  asks for more than `json_valid`, and a `@unique` on a `TEXT` column, no
  longer repeat on every diff. A column changed to `Json` that keeps a `CHECK`
  of its own is given `json_valid` too.
- **migrate/cli**: on SQL Server, a column under an index or unique can be
  given another type, a shorter length or precision, or be made `NOT NULL`:
  the index is dropped before and created again after, which takes time and
  locks on a large table. SQL Server refused the change (error 5074). What
  prax cannot create again as it was (a clustered, filtered or compressed
  index, one with `INCLUDE`, statistics, a primary key, a foreign key, a
  `CHECK`, a computed column, a schema-bound view) is named in a warning: drop
  it before the migration, and create it again after. A computed column the
  migration itself drops is not.
- **migrate**: on SQL Server, a migration that changes or drops something of a
  table makes all its changes of tables, indexes and foreign keys in one
  transaction (one batch, with `XACT_ABORT ON`): if one fails, every table is
  left as it was, and the same file can be run again. An index, default or
  foreign key dropped for a change that failed was lost. The locks are held
  until the end. Views and procedures come after, in batches of their own.
- **migrate**: dropping a column works when an index that covers it keeps its
  name but loses the column. On SQLite and SQL Server the old index is dropped
  first; on MySQL and MariaDB the column is dropped last, and an index removed
  with a change of its column to `TEXT` is dropped in the same statement.
- **migrate**: on MySQL and MariaDB, a column given another type keeps its
  collation, comment, `ON UPDATE`, `AUTO_INCREMENT` and `INVISIBLE`, as far as
  the new type can have them; the migration dropped them. On SQL Server it
  keeps its collation, and one with a default can be given another type.
- **migrate**: on MariaDB 10.6, removing a `@default(now())` from a `DateTime`
  works: the server ignores `DROP DEFAULT` for one, so the column is defined
  again without it.
- **migrate/cli**: on MySQL 5.7 and MariaDB before 10.8, which take a `DESC`
  index column but index it ascending, such an index no longer differs from
  the schema on every diff.
- **migrate/cli**: on MySQL 5.7 and MariaDB without
  `explicit_defaults_for_timestamp`, the default and `ON UPDATE` the server
  gives a required `TIMESTAMP` on its own are no longer a change to undo on
  every diff. An optional one is now created as `TIMESTAMP NULL`; it came out
  required there.
- **migrate/cli**: on SQL Server and MariaDB, defaults no longer repeat on
  every diff: they are read without the server's own spelling of them
  (`('x')`, `((0))`, `(getdate())`, `current_timestamp()`). On MySQL and
  MariaDB, neither do a string default that looks like a number or a keyword,
  `@default(uuid())`, or a plain `Boolean` field. `db pull` writes such
  defaults as values, not as `dbgenerated(...)`.
- **migrate**: on SQL Server, `@default(true)` is written as `1`; `TRUE` was an
  error. A change of nullability alone no longer drops the default and adds it
  again.
- **migrate**: on MySQL, `@default(now())` works with `@db.Timestamp(n)`, whose
  precision the default must repeat, and can be set on an existing column. A
  backslash in a string default is kept.
- **migrate/cli**: on SQLite, a field with a type such as `@db.VarChar(64)` or
  `@db.Decimal(10, 2)` no longer warns on every diff that its column's type
  changes.
- **migrate**: on SQLite, adding a column whose default is computed (`now()`,
  `uuid()`) warns that it fails if the table has rows, and what to do instead.
- **migrate/cli**: on MariaDB, a `Json` field no longer repeats its `MODIFY
  COLUMN` on every diff: a `longtext` with a `json_valid` check is read as
  JSON.
- **migrate**: on MySQL, a column given another type gets the type `CREATE
  TABLE` would give it, not PostgreSQL's name for it (`TIMESTAMP WITH TIME
  ZONE`), which MySQL refuses. On MySQL, SQL Server and SQLite an enum field
  is text, and no longer differs from the text column it created.
- **migrate**: on MySQL, the default of a text or JSON column is written as an
  expression, `DEFAULT ('x')`, the only form MySQL takes (since 8.0.13).
- **migrate**: on SQLite, adding a required column without a default warns
  that it fails if the table has rows, and what to do instead. On an empty
  table it works, as on PostgreSQL.
- **migrate/cli**: on MySQL, MariaDB and SQL Server, a column's length and
  precision are read. A `@db.*` type such as `@db.VarChar(64)` or
  `@db.Decimal(10, 2)` no longer repeats its `MODIFY COLUMN` or `ALTER
  COLUMN` on every `migrate dev` and `migrate diff`, and `@db.TinyText` and
  `@db.Year` are no longer reported as types prax cannot change. A field
  without a `@db.*` type still accepts a column of any length.
- **migrate**: on SQLite, adding a `@unique` column to an existing table
  works: the column is added plain and given a unique index, as SQLite refuses
  `ADD COLUMN ... UNIQUE`. It can be rolled back.
- **migrate**: on SQL Server, a dropped column's default constraint is dropped
  first; the migration failed on it. Adding a column with a default or
  `@unique` can now be rolled back.
- **migrate**: on SQL Server, an index or unique is renamed in place
  (`sp_rename`) instead of dropped and created again, which fails while a
  foreign key references it.
- **migrate**: on SQL Server, a multi-column UNIQUE constraint is read as one,
  so rolling back its removal restores a constraint, not an index.
- **migrate**: on SQLite and SQL Server, the indexes on a dropped column are
  dropped before it. SQLite cannot drop a column that was created `UNIQUE`
  with its table: `--allow-destructive` now reports that as an error instead
  of writing a migration that fails.
- **migrate**: the warning about a sort-ordered index a migration drops no
  longer suggests an `@@index` on a field the schema does not have.
- **cli**: `prax init` creates the schema `[schema] path` names when it does
  not exist, and takes a directory without `.prax` files as no schema. It
  used to say that the schema was there, and create none.
- **import**: a Prisma field's `@unique(map: "...")` keeps its name, and one
  with `sort: Desc` becomes an `@@unique` with that order (it was a syntax
  error). A field or attribute that spans lines, such as a multi-line
  `@@index([...])`, is read instead of dropped.
- **codegen**: a crate that uses the query macros is compiled again when the
  `prax.toml` that chooses its schema changes, not only the schema files.
- **cli**: `prax init` keeps an existing `prax/schema.prax`, says so, and
  creates the rest. It used to replace the file with the example schema,
  without asking when there was no `prax.toml`.
- **cli/migrate**: on MySQL, `validate`, `migrate dev` and `migrate diff`
  warn about a relation that references columns with only a non-unique
  index, and say to add `@@unique`: MySQL 8.4 refuses that foreign key by
  default. It is not an error because MariaDB, which may also be used with
  `provider = "mysql"`, accepts it; `provider = "mariadb"` is not warned. The error for columns with no index at all now
  suggests `@@unique` too, instead of `@@index`.
- **import**: a Prisma `@@index` or `@@unique` keeps its fields' `sort:` and
  its `map:`. A sorted field used to be written as `created_at(sort:_desc)`,
  which prax cannot read, and the name was lost. `@@id` with `map:`, and all
  three with `fields:`, are no longer left out.
- **cli**: importing a Prisma directory writes `[schema] path` by default,
  and refuses `prax/schema/` when `prax/schema.prax` would be read in its
  place. `import` creates the directory of the file it writes. `import` and
  `db pull` refuse a `[schema] path` that does not exist and does not end in
  `.prax`.
- **migrate**: on SQL Server, a plain `@@unique` or `@unique` removed or
  changed is dropped as the constraint it is; `DROP INDEX` fails on one.
- **migrate**: on SQLite, a `@@unique` with `map:` created with its table no
  longer shows as renamed on every diff.
- **migrate**: on MySQL, a changed index is replaced in one statement, so one
  that a foreign key of the table needs can change.
- **cli**: a schema path that cannot be read says why (`failed to read
  file: prax/schema (No such file or directory (os error 2))`).

## [0.18.1] - 2026-12-27

### Fixed

- **migrate/cli**: a PostgreSQL view naming its table's schema whose
  select-list `*` is in parentheses is no longer refused (exit 5, "declares
  field ..., which its SQL does not produce") when its table gains a column
  declared on the view; 0.18.0 counted only a `*` outside parentheses. A
  view has a `*` when any select list in it, at any depth (a parenthesised
  set-operation arm, a subquery, a `WITH` query, a scalar subquery), has a
  bare `*`, `t.*`, `schema.t.*` or `(expr).*`, or when it uses `TABLE
  name` (`SELECT * FROM name`, never counted before): such a view is
  recreated, keeping its privileges, with the new column when its outer
  select list has the `*`, and its fields are not checked. So a
  schema-qualified view whose only `*` is in a subquery or `WITH` query
  (`SELECT id FROM (SELECT * FROM public.people) s`) is now recreated when
  its table gains a column, where 0.18.0 left it alone. A `*` in a
  function's arguments (`count(*)`), a multiplication, a `t.*` outside a
  select list (`WHERE t.* IS NOT NULL`, `ORDER BY t.*`, `GROUP BY t.*`)
  and anything in a string, quoted identifier or comment do not count;
  block comments nest, as PostgreSQL's do. A clause keyword ends a select
  list only when it is that clause: not `WITHIN GROUP (...)`, nor `ORDER
  BY` or `WHERE` inside an aggregate's or window's parentheses, nor a word
  after `.` or `AS` (`p.order`, `id AS limit`, an identifier); such a word
  is never `TABLE` or `SELECT` either (`1 AS table` has no `*`).
- **migrate/cli**: a declared view field the view's SQL does not produce
  is now refused on the first `dev` also when the view names the schema
  of the table the migration creates (`SELECT id, age FROM
  public.people`); 0.18.0 left it unchecked. The table is created in its
  schema (and the schema, when missing) inside the check's transaction,
  which is rolled back, so nothing is left behind. That attempt waits at
  most a few hundred milliseconds for another session's lock, and any
  failure of it falls back to a temporary table, as before, without
  failing the check: without `CREATE` on the schema, or while another
  session is creating the same table or schema, a view naming the schema
  of a table the migration creates stays unchecked, as in 0.18.0.

## [0.18.0] - 2026-12-27

### Breaking

- **scylladb**: prax-scylladb moves from `scylla` 0.14 to `scylla` 0.15.
  `ScyllaPool::query` / `execute`, `ScyllaEngine::execute_raw` and
  `ScyllaConnection::execute_raw` return scylla 0.15's `QueryResult`, which
  has no `rows` field: use the new `prax_scylladb::into_rows` (or
  `into_rows_with_column_names`) to collect untyped rows. The driver types
  prax-scylladb exposes (`Session`, `PreparedStatement`, `Row`, `CqlValue`)
  are scylla 0.15's.
- **migrate/cli**: a declared PostgreSQL view field that the view's SQL
  does not produce is now refused (exit 5) by `migrate dev` and
  `migrate diff`, before anything is written, including for a view
  created together with its tables (the first `dev`). Such a schema
  generated a client that failed reading the view (42703); a schema
  declaring such a field must fix the view's `@@sql` or its fields when
  upgrading.

### Changed

- **scylladb**: `ScyllaConfig::application_name` is reported to the cluster
  instead of being ignored with a warning.
- **deps**: `sha2` 0.11 (migration checksums), `convert_case` 0.10 and
  `pastey` 0.2. Generated names are unchanged: convert_case 0.10 keeps the
  empty words around leading and doubled underscores (`_id` in camel case
  would be `Id`), which prax still drops.

### Added

- **migrate**: `canonical::TableChange`, `table_changes`,
  `canonicalization_sql_with` and `canonicalize_with` (views rendered
  against the tables as a migration leaves them: the columns it adds),
  and `CanonicalForms::view_columns_of`/`insert_view_columns` (the
  columns PostgreSQL gives a rendered view),
  `current_view_columns_of`/`insert_current_view_columns` (the columns the
  database's view has) and `view_columns_unknown`/
  `insert_view_columns_unknown` (a view reading a changed table by a
  schema-qualified name). `TableChange::created` marks a table the
  migration creates (listed with all its columns): views over it are
  rendered over a temporary table with those columns.
- **migrate**: `canonical_comparison_needed`, whether reading PostgreSQL's
  form of a schema's SQL can change the diff (`migrate dev` says it could
  not read it only then).

### Fixed

- **migrate/cli**: a PostgreSQL `SELECT *` view picks up a column added
  to its table. `migrate dev` renders every declared view's SQL through
  PostgreSQL on every run (it rendered only views whose SQL differed as
  written, and PostgreSQL expands `*` when it creates a view). Whether the
  view's SQL changed is decided on its definition over the tables as they
  are; apart from that, the view is recreated when its columns over the
  tables as the migration leaves them (the columns it adds) differ from
  the ones it has (after the column is added, with its privileges and
  settings kept). A view naming its columns, materialized or not, is left
  alone by a column added to its table (it keeps its oid); `dev` used to
  say "No changes" for a `SELECT *` view and the generated client failed
  with 42703. A view with a select-list `*` (`SELECT *`, `p.*`) naming
  its table's schema (`public.people`, not found through the copy) is
  recreated when its table gains a column, its fields unchecked; a `*`
  elsewhere (`count(*)`, a multiplication, a subquery's select list) does
  not count, so a schema-qualified view naming its columns keeps its oid.
  A declared view field the view's SQL does not produce is refused before
  anything is written, naming the view and the field, also for a view
  created together with its tables (rendered over temporary tables with
  their columns); a produced column no field declares is a warning when
  the view is created or recreated (not a column the same migration drops
  from a table it reads). Not checked: offline, without TEMP, a view
  reading another view the migration creates or recreates, a view naming
  the schema of a table the migration creates, or a schema-qualified
  `SELECT *` over a table gaining a column. `canonical_requests` lists
  every declared view's SQL.
- **migrate/cli**: dropping a column a declared `SELECT *` view reads,
  the view no longer declaring it (and its SQL not naming it), is no
  longer refused: with `--allow-destructive` the view is dropped before
  the column and created again after it, keeping its privileges and
  settings; without it the column drop and the view's recreation are held
  back together, as other drops are. The migration is irreversible, as
  any column drop.
- **cli**: on a database without TEMP, `migrate dev` says it could not
  read PostgreSQL's form of the schema's SQL only when that could change
  the diff (a view whose SQL changed as written, a new view, a column
  added to a table a view reads, a default or index predicate), once;
  not on every run of a schema with views.
- **cli**: a view reading a table's whole row (`row_to_json(a)`) counts as
  reading every column of that table only, not of every relation it reads:
  retyping a column of a table it joins (`b`) but does not read no longer
  recreates it.
- **migrate**: a migration recreating a PostgreSQL view on a database
  without the TEMP privilege (`REVOKE TEMP ... FROM PUBLIC`) fails with a
  message naming the privilege and the `GRANT` that gives it (still
  42501), for `deploy` as for `dev`.
- **migrate**: a PostgreSQL view or materialized view recreated because
  its SQL changed gets a mirrored down when its previous SQL is known
  (prax's record of it): the down drops the new form and creates the
  previous one again, with its privileges, options and indexes; such a
  migration now has a `down.sql` and rolls back. `ViewDiff::previous` is
  set for such views too.
- **docs**: the gated drop of an undeclared materialized-view index is
  "as dropping a table is" (a table's index drops are not gated);
  removing a materialized view's own `@@unique`/`@@index` needs
  `--allow-destructive`, unlike a table's; recreating a view needs TEMP
  on the database; a hand-set `check_option` on a view whose new SQL is
  not updatable fails the migration until it is reset.

## [0.17.0] - 2026-12-18

### Breaking

- **migrate/cli**: `migrate dev` drops an index of a materialized view the
  schema does not declare (one it stopped declaring, or one made by hand,
  such as the unique index `REFRESH MATERIALIZED VIEW CONCURRENTLY` needs)
  only with `--allow-destructive`, as it drops a table: without it the drop
  is listed as skipped (exit 5 when nothing else changed). `SchemaDiff`
  gains `drop_view_indexes` (a materialized view's indexes to drop, apart
  from `drop_indexes`).
- **migrate**: `SchemaDiff` gains `record_views` (views whose record
  alone is written again), `CanonicalKind` gains `View`, and
  `SchemaDiffer::with_view_definitions` takes the database's definitions
  (`ViewDefinition`); `prax_query::introspection::ViewInfo` gains `viewdef`.
- **migrate**: `ViewDiff` gains `reached_by` (`ViewReach`: the changes
  reaching a view recreated only because of them) and `previous` (the
  view as the database has it, which the down recreates).
- **migrate**: widening an integer column (`SMALLINT` -> `INTEGER` ->
  `BIGINT`) is reversible: its down narrows it back (failing, rather than
  losing a value, when one no longer fits), so such a migration now gets a
  `down.sql`.
- **migrate**: `ViewDiff` gains `indexes` and `lost_indexes`;
  `prax_query::introspection::ViewInfo` gains `indexes`, and PostgreSQL
  introspection fills `columns` (from `pg_attribute`).
- **migrate**: `SchemaDiff` gains `view_dependencies`
  (`ViewDependency`, from `SchemaDiffer::with_view_dependencies`); the
  PostgreSQL generator drops views without `CASCADE`.
  `prax_query::introspection::ViewInfo` gains `dependencies`
  (`ViewDependencyInfo`).
- **migrate**: `ViewDiff` derives `Default` and gains `index_changes`
  (the index changes of a materialized view kept in place,
  `ViewDiff::keep`);
  `prax_migrate::sql::view_record`/`parse_view_record` are
  `view_comment`/`parse_view_comment` (`ViewComment`), the record format
  `prax:view:v2` (`prax:view:v1` records are still read).
  `prax_query::introspection::ViewInfo` gains `comment`.
- **migrate**: `EnumAlterDiff` gains `rename_values` (and `Default`);
  `EnumDiff` and `EnumAlterDiff` values are the values the database stores
  (a variant's `@map`, else its name), not the variants' names.
- **migrate**: `Deferrability::Immediate` renders `DEFERRABLE INITIALLY
  IMMEDIATE` (the same constraint PostgreSQL made of `DEFERRABLE`).
- **migrate/cli**: `prax validate`, `prax migrate dev`/`diff` and
  `SchemaDiffer::diff` reject a schema whose objects share a name in one
  namespace (see Fixed); a schema PostgreSQL would have refused is now a
  schema error (exit 3) before anything is written.
- **cli**: `prax db pull` writes `prax/schema.prax` by default (was
  `./schema.prax`), and refuses to overwrite an existing output file unless
  `--force` is given (it used to ask), except the schema `prax init` wrote,
  unchanged; `--output -` prints the schema.
- **migrate**: `ModelAlterDiff` gains `alter_foreign_keys` (a foreign key
  whose only change is its deferrability); `SchemaError::SyntaxError`'s
  message (now part of its `Display`) names the line and column.
- **query/cli**: `prax_query::introspection::camel_case` lowercases a
  leading acronym as a word (`HTTPCode` is `httpCode`, `ID` is `id`; it
  was `hTTPCode`, `iD`), so `prax db pull` names such fields differently.
- **migrate**: `MigrationStatus` gains `partly_applied`
  (`PartlyApplied`: migrations a failed deploy applied part of).
- **query/migrate**: `prax_query::introspection::pascal_case` and
  `prax_migrate::introspect::to_pascal_case` split words on every character
  an identifier cannot hold (not only `_`) and prefix a leading digit with
  `V`: `Order Line` is `OrderLine`, `1099-forms` is `V1099Forms`.
- **cli**: `migrate dev` writes enum values added and used in one run as a
  migration of their own (`<timestamp>_<name>_enum_values`) followed by the
  rest, instead of one migration with `enum_values.sql` and a
  `migration.toml`.
- **migrate/query**: `ForeignKeyDiff` gains `deferrability`, the
  introspected `ConstraintInfo` gains `deferrability`, and
  `prax_query::introspection::ForeignKeyInfo` gains `deferrable` and
  `initially_deferred` (both `#[serde(default)]`); struct literals need the
  new fields (`Default::default()` keeps the old behaviour).
- **migrate**: an introspected composite primary key is the model's
  `@@id([...])`, and its columns are not `@id`; a unique on one of them is
  its own `@unique`/`@@unique`, compared alike on both sides.
- **cli**: `prax db pull` for PostgreSQL names fields in camelCase with
  `@map` to their columns (as before) but now writes the schema `migrate
  dev` diffs against, so its output differs in places: enum columns are
  their enum, `uuid` is `String @db.Uuid`, `vector(n)` is `Vector @dim(n)`,
  other unmapped types are `Unsupported("type")`, and a relation to a model
  another relation (or the model itself) also targets is named after its
  foreign key.
- **cli**: `prax validate` reports its errors in the failure message
  (stderr), `Found N validation error(s):` followed by each error, instead
  of a separate stdout section.

- **migrate**: migration checksums are now lowercase hex SHA-256
  (`compute_checksum` is public). The old `DefaultHasher` value is kept as
  `legacy_checksum`; migrations recorded with a legacy checksum still match,
  and legacy `AcceptChecksum` resolutions are still honoured.
- **migrate**: `MigrationError` is not `#[non_exhaustive]`, and gains the
  variants `Sql`, `StepFailed`, `RustStepNeedsApplication`,
  `ConnectionFailed`, `ConnectionRefused`, `ConnectionLost`,
  `ConnectionLostInStep` and `InvalidDatabaseUrl` (a URL that does not
  parse or is not a PostgreSQL URL; the CLI exits 2 for it, as for any
  configuration error). One rule
  classifies connection errors on every path (a pool checkout for a store
  query, the advisory-lock session, the reset session), with the same
  message on each: a new connection the server answered and refused with a
  SQLSTATE (`3D000` missing database, `53300` too many connections, `57P03`
  starting up, class `28` authentication, class `08`) is
  `ConnectionRefused { message, sqlstate }` with the server's message; no
  server response at all (refused, unreachable, timed out, TLS handshake)
  is `ConnectionFailed`, including on the advisory-lock session that used
  to report this as `LockFailed`; a connection lost after a `PgMigrator`
  operation took the advisory lock, or a session the server ended
  (`57P01` admin shutdown, `57P02` crash shutdown, also inside a failed
  step), is `ConnectionLost`, whose message says that transactional steps
  commit with their event while a running non-transactional step may have
  partly run. An exhausted pool is `Database`. `is_recoverable()` is true
  for `ConnectionFailed`, `ConnectionLost` and any error carrying a
  transient SQLSTATE (class `08`, `53300`, `57P01`, `57P02`, `57P03`; see
  the new `is_transient_sqlstate`); step retries still cover only `55P03`
  and `40P01`. A connection lost while a non-transactional step was running
  is `ConnectionLostInStep { message, migration_id, step_index, step_name }`
  instead, which is not recoverable: the step may have partly run and was
  not recorded, so its effects must be checked before a retry. Exhaustive
  matches must handle the new variants.
- **migrate**: `MigrationStatus` gains `modified: Vec<ModifiedMigration>`
  (applied migrations whose file changed without an accepted checksum
  change), `missing: Vec<String>` (applied migrations with no directory on
  disk) and `directories` (each migration's directory name by id, see
  `MigrationStatus::display_name`); code building a `MigrationStatus` by
  hand needs the fields.
  `MigrationStatus::applied` and `MigrationState::get_applied` are sorted
  by id. `MigrationStatus::pending` lists a migration a `Rename` resolution
  renames under its recorded id (the id deploy records it under and its
  dry run reports), sorted, in `MigrationEngine::status` and in
  `PgMigrator::status` alike, with or without an event log and while a
  legacy table awaits adoption; it used to list the directory id.
- **migrate**: `EventType::StepApplied` and `EventData::StepApplied` are new
  variants; exhaustive matches on `EventType` / `EventData` must handle them.
- **migrate**: `MigrationFile` gains the fields `steps`, `baseline`,
  `snapshot` and `has_manifest`, and the engine's state projection tracks
  completed steps; code building a `MigrationFile` by hand needs the new
  fields. Serialized values from earlier versions still deserialize (the
  new fields default, and `steps` is rebuilt from `up_sql`).
- **migrate**: the new public enums `MigrationStep`, `LegacyObject` and
  `TrackingTableShape` are `#[non_exhaustive]`: matches on them need a
  wildcard arm.
- **migrate**: `CHECK_V1_FORMAT_SQL` and `CHECK_V2_FORMAT_SQL` take the
  schema as a `$1` parameter (they read `pg_catalog`, so the answer no
  longer depends on privileges on the table).
- **migrate**: `POSTGRES_EVENT_LOG_INIT_SQL` creates the `valid_event_type`
  constraint with `step_applied` and no longer contains an `ALTER TABLE`;
  upgrading a table created by an earlier version needs the new
  `POSTGRES_EVENT_LOG_CONSTRAINT_UPGRADE_SQL` (`PgMigrationStore::initialize`
  runs it only when the constraint lacks `step_applied`).
- **migrate**: `ShadowDatabase::drop_sql` uses `DROP DATABASE ... WITH
  (FORCE)`, which needs PostgreSQL 13 or later. `ShadowConfig::base_url`
  must be a `postgres://` URL (key=value strings are refused), and
  `auto_cleanup` now really drops a still-`Ready` shadow when its
  `ShadowDatabase` is dropped, waiting at most 10 seconds (then it logs a
  warning naming the database, which may be left behind). `ShadowConfig`
  gains the public field `statement_timeout_seconds`, so struct literals
  need it (or `..Default::default()`).
- **migrate**: `ChecksumMismatch`'s message (and the plan's warning) reads
  "recorded ..., file now ..." and names both remedies: an `AcceptChecksum`
  entry in `resolutions.toml`, or on PostgreSQL `prax migrate resolve
  --checksum` / `PgMigrator::accept_checksum`; when the recorded checksum
  is in the legacy form, `actual` also shows the file's legacy form.
- **migrate**: two migration directories with the same id, and an empty
  `drop_legacy = []` step, are now errors. So is an `up.sql` (or
  `migration.sql`, or a manifest's SQL step) holding no statement (empty,
  or only whitespace, comments and `;`): it is refused when the migration
  is loaded, naming the step and the migration, instead of being recorded
  as applied having done nothing. Manifests whose steps are all Rust steps
  are unaffected.
- **migrate**: a failed non-transactional step (`transactional = false`)
  is never retried, whatever its SQLSTATE: deploy records exactly one
  `Failed` event and returns the error with its SQLSTATE, plus guidance on
  finding an `INVALID` index left by `CREATE INDEX CONCURRENTLY`
  (`pg_index.indisvalid`). A retry used to build on the failed attempt's
  partial effects (`CREATE INDEX CONCURRENTLY IF NOT EXISTS` "succeeded"
  and kept the invalid index). Transactional steps are retried as before.
- **migrate**: `PgMigratorBuilder::build` fails when the migrations
  directory does not exist or is not a directory (it used to succeed and
  every operation then saw no migrations), and `PgMigrator::deploy`,
  `status` and `reset` check it again. `ShadowDatabase::migrator` (default
  `./migrations`) fails the same way. Applied migrations with no directory
  on disk add a warning to `deploy`'s result and are logged with the
  `tracing` feature (by `status` too).
- **migrate**: a `ForceApply` re-run of an applied migration that fails
  part-way resumes, on the next deploy, after the steps it completed (its
  `StepApplied` events since the last `Applied` event) instead of starting
  again at step 0. `MigrationState::steps_since_last_applied` exposes those
  steps.
- **migrate**: `PgMigrator::rollback_last` and `rollback_to` (and their
  dry runs) refuse a migration whose file changed since it was applied
  (checksum differs from the recorded one) unless the change was accepted
  with `accept_checksum` / `prax migrate resolve --checksum` or an
  `AcceptChecksum` resolution; they used to run the current `down.sql`.
- **migrate**: `MigrationEngine::migrate`, `plan` and `status`, and
  `PgMigrator::deploy` (dry run included) and `status`, refuse a
  `Rename` resolution whose recorded id is another migration directory's
  own id (the same ambiguity check id lookups such as `accept_checksum`
  already ran), instead of applying both directories under one id. A
  directory with its own `Rename` is known by its recorded id only, so a
  rename chain (`b` recorded as `a`, `a` recorded as `z`) is not
  ambiguous.
- **migrate**: a generated down migration is the exact inverse of its up
  migration, statement by statement in reverse order, for every dialect:
  an added column is dropped, an index or foreign key added to an existing
  table is dropped, a tightened `NOT NULL` is relaxed, a changed default is
  restored, and new tables, enum types, views, indexes and procedures are
  dropped after everything that depends on them. An extension the up
  migration installs (`CREATE EXTENSION IF NOT EXISTS`) is never dropped by
  the down migration (it may have been installed already, and other objects
  may use it) and does not make the migration irreversible. It used to
  undo only creations: rolling back left added columns, indexes and foreign
  keys behind (the next deploy then failed, e.g. `42701` duplicate
  column), failed to drop a new enum type still used by an added column,
  or dropped a table `CASCADE` together with a foreign key from an older
  table. Down migrations no longer use `CASCADE` (PostgreSQL `DROP TABLE`,
  `DROP VIEW`, `DROP EXTENSION`): a dependency left behind fails the
  rollback, in its transaction, instead of being dropped silently. When any
  up statement has no safe inverse (a dropped table, column, enum type,
  index, view, extension, foreign key, procedure or trigger, an added enum
  value, a column type change, relaxing `NOT NULL`, a recreated view; on
  MySQL and SQL Server every column alter, on MySQL a foreign key added to
  an existing table (MySQL may create an index for it, which dropping the
  constraint would leave behind; a warning says so), on SQLite an added
  `UNIQUE` column, on SQL Server an added column with a default, on DuckDB
  an added foreign key), there is no down migration at all and
  `MigrationSql::irreversible` (a new public field) names those
  statements. `MigrationSql` derives `Default`; struct literals need the
  new field (or `..Default::default()`). `ProcedureSqlGenerator`'s down
  migration now runs in reverse order too (triggers before the functions
  they call).
- **cli**: `prax migrate dev` writes no `down.sql` for a migration with an
  irreversible statement; it warns "No down.sql written", naming each such
  statement (also listed as `-- IRREVERSIBLE (no down.sql):` comments at
  the top of `up.sql`), and `prax migrate rollback` refuses the migration.
- **cli**: `prax migrate status` lists applied and pending migrations
  together, sorted by id (they used to come out in hash order), and marks
  an applied migration whose file changed since it was applied ("✗
  Modified since applied — run `prax migrate resolve --checksum <dir>`"),
  each named by its directory (`20240101000000_init`, not the bare id).
  When any is modified, or an applied migration's directory is missing
  (warned about, as deploy does), `status` then exits non-zero naming them;
  pending migrations alone still exit 0.
- **cli**: `prax migrate dev` refuses, before generating anything, when an
  applied migration's file changed (the checksum mismatch `deploy`
  reports), and when the migrations directory is missing while the
  database has applied migrations (it used to report "No changes").
- **migrate**: `PgMigrationStore::event_log_exists` is public.
- **postgres**: `PgError` renders the server's message for driver and
  pool errors (`FATAL 28P01: password authentication failed for user
  "app"`) instead of tokio-postgres' bare "db error", via the new public
  `describe_pg_error`; a pool checkout refused with SQLSTATE class 28 maps
  to `ErrorCode::AuthenticationFailed` instead of `ConnectionFailed`.
- **cli**: `prax migrate` (`status`, `history`, `deploy`, `rollback`,
  `dev`) and `prax db pull` on PostgreSQL report a refusal by the server (a
  wrong password, a missing database, too many connections) with the
  server's message and SQLSTATE, and a database that does not answer as
  "Could not connect to the database: ..."; the separate "Database
  unreachable" / "Database not reachable" wording is gone. A missing
  database (`3D000`) on a pool checkout used to read "Could not connect",
  and `migrate dev` then treated it as a new database.
- **cli**: `prax migrate` output is pluralised ("Applied 1 migration
  successfully!", "1 pending migration found:", "1 change skipped", "Seeded
  1 record"), and a deploy that only adopted a legacy table says "Adopted 1
  legacy migration successfully!" instead of "Applied 0 migrations".
  `MigrationPlan::summary` reads "1 pending migration; 1 baseline".
- **query**: `QueryError::invalid_input` and `constraint_violation` given
  an empty field or model leave it out ("Invalid input: ...",
  "Constraint violation: ...") instead of printing "Invalid input for :
  ...", and do not record an empty field/model in the context. The
  PostgreSQL driver now passes the column (not-null violations) and table
  (unique, foreign key and check violations) the server reports, so a
  failed `migrate dev` apply reads "Invalid input for email: ERROR 23502:
  column \"email\" of relation ... contains null values".
- **query**: `prax_query::tenant::UnverifiedJwtClaimExtractor` is now
  exported (only its `JwtClaimExtractor` alias was reachable), and the
  crate's docs build with `RUSTDOCFLAGS="-D warnings"` (broken intra-doc
  links and unescaped generics in doc comments fixed).
- **cli**: `prax init -u <url>` no longer writes the URL (and its
  password) into `prax.toml`: `prax.toml` gets `url = "${DATABASE_URL}"`,
  the URL goes in `.env` (appended to an existing `.env` that does not set
  DATABASE_URL, or replacing an empty `DATABASE_URL=`; one that sets it, or
  has a DATABASE_URL line that does not parse, is left alone with a
  warning, never given a second line), and `.env` is added to
  `.gitignore`. The URL is quoted so it reads back exactly (single quotes,
  or double quotes escaping `\`, `"` and `$`): unquoted, a password with
  `$` was expanded and one with `\`, `'` or a space dropped the line. A
  `.env` line that does not parse is reported with its file and line
  instead of being skipped silently. Without `-u`, `.env`'s DATABASE_URL is a
  commented-out example. The CLI now reads `.env` from the project root
  when resolving `${VAR}` in `[database] url` and the DATABASE_URL
  fallback (the process environment wins over `.env`); a `${VAR}` set in
  neither is an error naming it, instead of silently falling back to
  DATABASE_URL. `${env('VAR')}` is accepted as a spelling of `${VAR}`.
- **cli**: errors end the CLI with the exit codes the README documents: 2
  configuration, 3 schema, 4 database connection (unreachable or refused),
  5 migration, 1 anything else (it always exited 1). `prax migrate dev`
  whose only changes need `--allow-destructive` (it creates nothing, "the
  database does not match the schema") exits 5.
- **cli**: a `[database] url` referencing a variable set nowhere is a
  configuration error for every command, `migrate dev` and `migrate diff`
  included, before anything is written; only a project with no `url` and
  no DATABASE_URL is treated as having no database ("No database URL
  configured"). `dev` used to report "No DATABASE_URL configured", write a
  full-schema migration and then fail.
- **cli**: `${VAR}` / `$VAR` in `[database] url` are expanded in one pass:
  a `$` inside a substituted value (a password) is no longer expanded
  again.
- **cli**: `prax migrate dev` / `diff` on PostgreSQL converge for columns
  with `@db.*` native types (`VarChar(n)`, `Char(n)`, `Decimal(p, s)`,
  `Real`, `SmallInt`, `Timestamp`, a `Time` / `Timestamp` / `Timestamptz`
  precision, ...) and for defaults PostgreSQL rewrites (`'it''s'::text`,
  `'-1'::integer`): a second run finds no changes instead of writing an
  `ALTER` migration every time. `@db.Time(p)`, `@db.Timestamp(p)` and
  `@db.Timestamptz(p)` now create the precision asked for, and
  `@db.Decimal(p)` creates `DECIMAL(p)`. `prax_migrate::ColumnInfo` gains
  `numeric_scale` and `datetime_precision`, `SchemaBuilder` gains
  `with_postgres_native_types`, and `prax_query::introspection::ColumnInfo`
  gains `datetime_precision` (struct literals need the fields).
- **cli**: a server that refuses the connection reads the same on every
  `prax migrate` command ("The database refused the connection: ..."), and
  a database that does not answer the same ("Could not connect to the
  database: ..."); `deploy`, `rollback` and `reset` no longer prefix the
  message with "connect for advisory lock" / "connect for reset".
- **migrate**: refusing to roll back a migration marked applied by a
  resolution reads "migration 'x' was marked applied (resolution:
  adopted), not run".
- **cli**: `prax migrate dev` warns about list relations no foreign key
  backs: implicit many-to-many relations such as `Post.tags Tag[]` /
  `Tag.posts Post[]` (not supported yet: no join table is generated and the
  generated client cannot load them; the warning shows the explicit join
  model to write) and list fields whose target has no field pointing back.
- **cli**: `prax init`'s example schema relates Post and Tag through an
  explicit join model, `PostTag` (`post_tags`: a foreign key to each side
  with `onDelete: Cascade`, composite `@@id([postId, tagId])`, an index on
  `tagId`), instead of an implicit many-to-many relation that produced no
  join table. The schema docs (overview, relations, examples) show the same
  pattern. `prax validate` accepts a model-level `@@id([...])` as a primary
  key (it required a field-level `@id`, refusing join models).
- **cli**: colored output honours `NO_COLOR` (and `FORCE_COLOR` /
  `CLICOLOR_FORCE`), and is plain when stdout/stderr is not a terminal.
- **docs**: the `prax-migrate` README lists the real `prax migrate`
  commands (`dev`, `deploy`, `diff`, `reset`, `status`, `resolve`,
  `rollback`, `history`), not `generate`/`up`/`down`.
- **cli**: `[migrations].table_name` was never honoured (the event log
  table is always `_prax_migrations`). Any other value is now a
  configuration error naming the fixed table; `prax init` no longer writes
  the key, and its `[migrate]` table documents every key in comments.
- **query**: new `postgres_column_type(data_type, udt_name)` turns
  PostgreSQL's array udt names (`_int4`, `_Role`) into `element[]`, so
  `normalize_type` reads an array column as an array of its element
  (user-defined element names keep their case); `prax db pull` uses it, so
  array columns come out as `Int[]` instead of `Unsupported<_int4>`. The
  unreachable `[]` branch inside the PostgreSQL built-in mapping is gone.
- **migrate**: ids an operator types (`PgMigrator::resolve`,
  `accept_checksum`, `rollback_to`, `history_of`; `prax migrate resolve`,
  `rollback --to`, `history --migration`) are matched by full directory
  name exactly; a full directory name no directory has is
  `MigrationFileNotFound` (it used to fall back to its bare id, which in a
  rename chain can be another migration's recorded id). In a rename chain, a bare id that is one directory's
  recorded id and another directory's own id is refused as ambiguous,
  naming both directories, instead of silently naming the renamed one.
- **migrate**: a `<timestamp>_<name>` migration directory with none of
  `up.sql`, `migration.sql` or `migration.toml` is an `InvalidMigration`
  error naming the directory instead of being skipped. A directory without
  a timestamp name is ignored unless it holds one of those files; then it
  is refused too.
- **migrate**: a transactional SQL step (`up.sql`, or a manifest step
  without `transactional = false`) that contains a top-level `BEGIN`,
  `START TRANSACTION`, `COMMIT`, `ROLLBACK`, `ABORT`, `END` or `PREPARE
  TRANSACTION` statement is refused when the migration is loaded, with an
  error suggesting `transactional = false`; so is such a statement in
  `down.sql`, which rollback runs in one transaction with its `RolledBack`
  event. Strings, quoted identifiers, comments, dollar-quoted bodies,
  `BEGIN ATOMIC ... END` bodies and routine bodies (`CREATE FUNCTION /
  PROCEDURE / TRIGGER ... BEGIN ... END`) are not scanned; a `BEGIN`
  elsewhere in a statement is an identifier (`ADD COLUMN begin date`), as
  is one in a routine's signature (`CREATE FUNCTION f(begin date)`,
  `RETURNS TABLE (begin date)`, `UPDATE OF x, begin`), so a later
  top-level `COMMIT` is still found.
- **migrate**: `ResolutionConfig::add` returns `MigrateResult<()>` and
  never replaces an entry silently: adding an identical resolution (same
  action and same `expires_at`; `reason` and `created_by` are not compared)
  is a no-op, and any other resolution for a migration that already has one
  is a `ResolutionConflict`, as is a resolution keyed by the directory id a
  `Rename` maps (or a `Rename` whose `from_id` is another entry's key;
  two `Rename`s forming a chain are fine), or a second `Rename` from a
  directory id another `Rename` maps.
  `ResolutionConfig::load` refuses an entry whose `migration_id` differs
  from its key, and the same conflicts. `ResolutionConfig::merge` returns
  `MigrateResult<()>` and adds through the same checks, all or nothing
  (it used to keep existing entries and skip the checks). The new
  `ResolutionConfig::check_consistency` applies these rules to a whole
  config; `ResolutionConfig::save` refuses to write a config that fails it,
  and `MigrationEngine::plan`, `migrate` and `status` run it first, so
  resolutions installed with `with_resolutions` or `resolutions_mut` cannot
  bypass them.
- **migrate**: `ResolutionWarning::BaselineNotFound` and
  `RenameSourceNotFound` are removed: nothing ever produced them (there is
  no check of resolutions against the migration files that reports
  warnings).
- **cli**: `prax migrate dev` on PostgreSQL applies pending migrations
  (listing each one applied) before it diffs the schema against the
  database, so the new migration no longer repeats their DDL. With
  `--create-only`, pending migrations are an error asking to apply them
  first (`prax migrate deploy`); nothing is generated. A status that cannot
  be read stops `dev` before anything is written (an invalid migration
  directory, a refused adoption, an ambiguous `Rename`, a build without the
  `postgres` feature, or an unreachable database while migrations exist);
  it is skipped only when no database URL is configured, or when the
  database is unreachable and there are no migrations yet.
- **cli**: PostgreSQL introspection (`prax db pull`, `prax migrate dev`)
  also accepts URLs that only `PgConfig` understands,
  such as `?search_path=app`, so it connects with every URL the migration
  runtime connects with.
- **query**: `normalize_type` keeps the case of a PostgreSQL type it does
  not know (an enum, domain or composite type, also as an array element):
  `NormalizedType::Unknown("Role")`, no longer `Unknown("role")`. Built-in
  type names still match case-insensitively. `prax migrate dev` therefore
  resolves columns of a mixed-case enum (`prax init`'s example `Role`,
  created as `"Role"`), which it used to leave out of the diff source, so
  every later `dev` re-added the column and failed.
- **cli**: on PostgreSQL, `prax migrate dev` introspects `[migrate].schema`
  (default `public`) instead of always `public`, and leaves the adoption
  rename target (`[migrate.adopt].rename_to`) out of the comparison, so it
  never proposes to drop it. `IntrospectionConfig::default()` also excludes
  `_prax_migrations_legacy`; `IntrospectionConfig::exclude_table` adds one
  exclusion.
- **cli**: `prax migrate` writes `up.sql` and `down.sql` instead of
  `migration.sql`. A new migration never reuses an existing directory's id
  (a second migration within one second takes the next free second) and
  never overwrites an existing directory. `migration.sql` is still read, as an alias for `up.sql`.
- **cli**: on PostgreSQL, `migrate deploy`, `resolve`, `history`,
  `rollback`, `reset`, `status` and `dev` now run against the database
  instead of printing a stub. Other providers get an "unsupported" error.
  A build without the `postgres` feature tells a PostgreSQL project to
  rebuild with `--features postgres` (and `status` no longer falls back to
  marker files for it).
- **cli**: `MigrateConfig::lock_retry_policy` returns a `CliResult`: a
  `[migrate].lock_timeout_ms` outside 1..=2147483647 is a configuration
  error. `migrate resolve` needs exactly one of `--applied`,
  `--rolled-back` or `--checksum`.

- **migrate**: `ModelAlterDiff` gains `change_indexes: Vec<IndexChange>`
  (an index recreated because its definition changed), and its
  `drop_indexes` is now `Vec<IndexDiff>` (the dropped indexes as the
  database has them, so a UNIQUE constraint's is dropped as a constraint),
  not their names. `IndexDiff` gains `opclasses` and `default_opclasses`
  (one operator class for every column, or one per column; see
  `column_opclasses`), `predicate`, `nulls_not_distinct` and `constraint`
  (a UNIQUE constraint's index), and `introspect::IndexInfo` gains
  `opclasses`, `default_opclasses`, `predicate`, `nulls_not_distinct`,
  `options` and `is_constraint` (it now derives `Default`). In
  prax-query, `introspection::IndexInfo` gains `nulls_not_distinct`,
  `options` and `is_constraint`, and `IndexColumn` gains `opclass` and
  `opclass_is_default`. Code building these by hand needs the fields.
- **migrate**: `ModelAlterDiff` gains `rename_indexes: Vec<IndexChange>`
  and now derives `Default`; `IndexDiff` gains `explicit_name` and
  `unmanaged`; `introspect::IndexInfo` gains `unsupported`;
  `MigrationStatus` gains `pending_adoption`. In prax-query,
  `introspection::IndexInfo` gains `has_expressions` and `include`. Code
  building these by hand needs the fields.
- **migrate**: dropping an `@@index`, `@@unique` or `@unique` is no longer
  held back for `--allow-destructive` (an index holds no data), and every
  dialect's down migration recreates it from the database's definition
  instead of marking the migration irreversible.
- **migrate**: two indexes of a table whose names clash (two
  `@@index([name])` with different options derive `idx_<Model>_name`; also
  `@@unique`, `@unique` and explicit names) are an error from `migrate dev`,
  `migrate diff` and `prax validate`, naming both declarations; set `map:`
  on one of them. Such a schema used to keep only one of the indexes.
- **migrate**: `ModelAlterDiff::drop_foreign_keys` is a
  `Vec<ForeignKeyDiff>` (it was the constraint names); `UniqueConstraint`
  gains `nulls_not_distinct`; prax-query's `introspection::IndexColumn`
  gains `collation`. Code building these by hand needs the changes.
- **migrate**: dropping a foreign key (removing a relation) is no longer
  held back for `--allow-destructive` (a foreign key holds no data); the
  down adds it back when its columns and the ones it references still
  exist (PostgreSQL, MySQL, SQL Server), else the migration is
  irreversible. A drop held back for the flag holds back what still depends
  on it: a table kept keeps its foreign keys, so the unique one of them
  references is not dropped either (the SKIPPED note names the foreign
  key).
- **migrate**: index name clashes are checked across every model on
  PostgreSQL (indexes, UNIQUE constraints, primary keys and tables share
  one namespace per schema) and as PostgreSQL keeps names, cut to 63 bytes;
  a relation whose `references:` is neither the primary key nor a unique key
  (a `@unique` removed while the relation stays) is an error naming the
  relation and the field. `migrate dev` and `migrate diff` report both as
  schema errors, exit code 3 (they exited 5), as `prax validate` does.
- **migrate**: a plain `@@unique` (no `where:`, method, operator class or
  parameters; `nulls: NotDistinct` allowed) is a UNIQUE constraint both in
  `CREATE TABLE` and when added to an existing table (it was a `CREATE
  UNIQUE INDEX` there, and a `NULLS NOT DISTINCT` one was an index in
  `CREATE TABLE`). A database that has it either way does not change.
- **migrate**: PostgreSQL creates new tables without their foreign keys and
  adds every foreign key last, after column adds and index/unique creates
  (the down drops them first).

- **migrate**: `ModelAlterDiff` gains `rename_foreign_keys:
  Vec<ForeignKeyRename>` and `primary_key: Option<PrimaryKeyChange>`, and
  `ModelDiff` gains `primary_key_name: Option<String>`
  (`ForeignKeyRename`, `PrimaryKeyChange` and `PrimaryKeyDiff` are new).
  `SchemaDiffer::diff` fails on a schema with an explicit PostgreSQL name
  over 63 bytes (see `identifier_length_problems`).

### Added

- **schema/migrate/cli**: a materialized view takes `@@index` and
  `@@unique` on its fields (as a model does; a plain view's is a schema
  error). `migrate dev` creates them with the view, creates and drops them
  as the schema changes, and creates them again whenever it recreates the
  view. An undeclared index a recreation would lose holds the recreation
  (and a column type change it is needed for) back until
  `--allow-destructive`, which warns that it drops it.
- **migrate**: `prax_migrate::postgres::RESOLVE_API_REFERENCE`, the text
  naming `PgMigrator::resolve` in the partly-applied rollback refusal, which
  a front end with its own resolve command (the CLI) removes.
- **schema**: `Unsupported("type")` parses as a field type (a column of a
  type prax cannot map, which migrations leave alone).
- **migrate**: `Deferrability` (`NotDeferrable`, `Immediate`, `Deferred`).
  `@relation(..., deferrable: Deferred|Immediate)` creates the foreign key
  `DEFERRABLE INITIALLY DEFERRED|IMMEDIATE` (PostgreSQL); `migrate dev`
  compares it with the database's, so changing it alone alters the foreign
  key in place (`ALTER TABLE ... ALTER CONSTRAINT ... [NOT] DEFERRABLE`, no
  revalidation; the down restores it), and a foreign key rebuilt for
  another reason keeps it. Introspection and `prax db pull` write it as the same
  argument, so a pulled schema rebuilds it. The schema validator rejects
  any other value.
- **migrate**: `namespace_conflicts`, `name_conflicts` and
  `sequence_name_warnings` are public.

- **migrate**: `relation_reference_problems` and `foreign_keys_of` are
  public.

- **migrate**: an explicit `map:`/`name:` (or `@unique(map:)`) that differs
  from the database's name on an otherwise identical index renames it
  (`ALTER INDEX ... RENAME TO`, or `RENAME CONSTRAINT` for a UNIQUE
  constraint's), undone by the down; a name it frees can be taken by
  another index in the same migration. `extensions_created_by` and
  `index_name_conflicts` are public.

- **migrate**: `@@index` / `@@unique` options on PostgreSQL, end to end
  (generated, introspected, compared, recreated when changed): `type:`
  (`BTree`, `Hash`, `Gin`, `Gist`, `SpGist`, `Brin`, `Hnsw`, `IvfFlat`),
  `ops:` (a pgvector distance or any operator class, e.g.
  `jsonb_path_ops`: one for every column, or a list of one per column,
  `ops: [int4_ops, gin_trgm_ops]`), `where:` (partial indexes and partial
  uniques),
  `nulls: NotDistinct`, and `m:`, `ef_construction:`, `lists:`. An option
  the database cannot honour, or a malformed one, is an error naming the
  model and the index. Changing an index's method, operator class,
  predicate or parameters drops and recreates it, reversibly; a UNIQUE
  constraint is dropped and restored as a constraint, and one a foreign
  key references is not recreated (`dev` stops, naming the foreign key).
  Indexes pair one to one, so two indexes on the same columns (a B-tree
  and a partial one, HNSW cosine and inner product) stay two. A pgvector
  parameter left out compares as pgvector's default (`m` 16,
  `ef_construction` 64, `lists` 100). A well-known operator class on a
  column of another type (`gin_trgm_ops` on an `Int`) is an error naming
  the column. GiST and SP-GiST are exercised end to end. MySQL, SQLite
  and SQL Server alters now also create added indexes.
- **migrate**: SQL-expression defaults (`@default(dbgenerated(...))`,
  `now() + interval '1 day'`, casts, arithmetic) and partial index
  predicates are compared in PostgreSQL's own form, rendered in one
  rolled-back round trip, so `dev` converges on expressions PostgreSQL
  rewrites (`CanonicalForms`, `canonical_requests`). Offline they are
  compared as written. The rendering resolves names in `[migrate].schema`
  first (it need not be on the connection's `search_path`) and waits at
  most 5 s for a lock and 10 s for a statement
  (`CANONICAL_LOCK_TIMEOUT_MS`, `CANONICAL_STATEMENT_TIMEOUT_MS`); past
  that `dev` warns and compares as written.
- **cli**: `prax migrate diff --from-empty` prints the schema's full DDL
  without connecting to the database (e.g. for squashing migrations).

- **migrate**: refusing to adopt a legacy table because the baseline
  migration is not marked `baseline = true` now names its `migration.toml`
  and prints the exact manifest to write (its steps, or `sql = "up.sql"`
  for a migration without a manifest). The `migration.toml` format
  (`baseline`, `snapshot`, `[[steps]]` with `sql` / `rust` / `drop_legacy`
  and `transactional`) is documented in the migrations guide and the
  `prax-migrate` README, with a worked adoption example; `prax init`'s
  `[migrate.adopt]` comments say the baseline needs `baseline = true`.
- **migrate**: `migration.toml` manifest for multi-step migrations
  (`MigrationStep::{Sql, Rust, DropLegacy}`), with `baseline` and `snapshot`
  flags. Paths are confined to the migration directory and unknown keys are
  rejected (`deny_unknown_fields`). `MigrationStep::sql_batch` renders a
  step's SQL.
- **migrate**: `StepApplied` events. An interrupted migration resumes at its
  first incomplete step; resume is refused if a completed step has changed.
  All checks run up front.
- **migrate**: `postgres` feature with `PgMigrator`
  (`PgMigrator::builder()`): `deploy`, dry-run, `status`, `history`,
  `resolve`, `accept_checksum`, `reset`, `reset_schema`, `rollback_last`,
  `rollback_last_with` and `rollback_to` (`RollbackToError`). Backed by
  `PgMigrationStore`, `PgExecutor` and Rust data steps (`DataStepFn`,
  registered with `PgMigratorBuilder::data_step`).
- **migrate**: `PgMigrator::accept_checksum(id, reason)` accepts the current
  content of an applied migration whose file changed, recording
  `Resolved { "checksum" }`; baselined and adopted migrations stay protected
  from rollback. `accept_checksum`, `resolve` and `reset` are refused on a
  dry-run migrator.
- **migrate**: `PgMigratorBuilder::build` loads
  `<migrations_dir>/resolutions.toml`, like `MigrationEngine`; deploy, dry
  run, status and the unregistered-Rust-step check honour it. Baseline
  resolutions are recorded as `Resolved { "baseline" }` through the new
  `MigrationHistoryRepository::record_baseline` (defaulted), so they are
  never rolled back. `MigrationEngine::status` honours skip and rename
  resolutions.
- **migrate**: a migration renamed by a `Rename` resolution is now applied
  and baselined under the id the resolution records, so the next deploy no
  longer runs it again. `PgMigrator::accept_checksum`, `resolve` and the
  rollbacks, and the new `PgMigrator::history_of` (used by `prax migrate
  history --migration`), accept its directory's id or its recorded id; an id that more
  than one file maps to is refused as an ambiguous configuration.
  `Resolution::rename`'s parameters are now named `recorded_id` and
  `file_id` (same order), and the `Rename` docs say which is which.
- **migrate**: `PgMigrator::reset` / `reset_schema` drop and recreate the
  event log's schema (`PgMigratorBuilder::schema`) on a TLS-aware session
  under the advisory lock. Migration SQL itself runs under the
  connection's `search_path`; objects in other schemas are not dropped.
  `reset` loads the migration files and checks that every Rust step is
  registered before it drops anything.
- **migrate**: `pg_advisory_lock` on a dedicated session, released by closing
  the session when the `MigrationLock` drops. `statement_timeout`,
  `lock_timeout` and `idle_session_timeout` (PostgreSQL 14+) are cleared on
  that session, and TCP keepalives are enabled on it. Deploy checks the
  session before each migration and stops with `LockFailed` if it died
  (`MigrationEngine::migrate_with_lock_check`); `rollback_to` and
  `rollback_last` check it before each rollback.
- **migrate**: `LockRetryPolicy` (5s lock timeout, 9 retries, 4s backoff by
  default; retries SQLSTATE 55P03 and 40P01), with `from_env_vars`,
  `from_values`, `override_from_env_vars`, `override_from_values`,
  `validate` and `timeout_ms` (a sub-millisecond timeout never renders as
  `0ms`), plus `LOCK_TIMEOUT_ENV`, `LOCK_RETRIES_ENV`,
  `MAX_LOCK_TIMEOUT_MS` and `is_valid_lock_timeout_ms`.
  `PgMigratorBuilder::build` refuses a lock timeout outside
  1ms..=`i32::MAX` ms.
- **migrate**: adoption of a foreign legacy tracking table
  (`AdoptionConfig`, `AdoptionVerifier`, `EntrySetVerifier`). Deploy-only and
  atomic; the old table is renamed to `_prax_migrations_legacy` and the
  baseline migration is recorded as `Resolved { "adopted" }` (the legacy
  table's entries are verified, not recorded). Rolling back adopted or
  baseline migrations is refused.
- **migrate**: `normalize_migration_id` accepts a migration id or its
  directory name; working Postgres shadow databases (`ShadowDatabase`,
  `ShadowDatabaseManager`) that run steps the way deploy does (transactional
  steps in a transaction with `SET LOCAL lock_timeout`, non-transactional
  ones as a plain batch, `RESET ALL` between steps), use `timeout_seconds`
  as the connect timeout, set no statement timeout unless
  `ShadowConfig::with_statement_timeout` (`statement_timeout_seconds`) asks
  for one, as deploy does, and mark the shadows `cleanup_all` drops as
  `Dropped`. `cleanup_all` (and `ShadowDatabaseManager::is_shadow_database`)
  match only names of the exact generated shape, the prefix, 11 lowercase
  hex digits (the millisecond timestamp), `_` and 8 lowercase hex digits
  (`generate_name` now zero-pads both parts), so a prefix such as `app`
  never matches `app_production`, nor `app_` match `app_dead_beef`. `ShadowConfig::validate_base_url`.
- **postgres**: `PgConfig::from_url` honours libpq's `options` parameter
  (`?options=-csearch_path%3Dapp`, as tokio-postgres and psql take it):
  its `-c key=value` / `--key=value` assignments become `options` entries.
  It used to be sent as a GUC named `options`, which the server refused, so
  every connection (pool, migration lock, steps) failed; a malformed value
  is now a configuration error.
- **postgres**: `PgEngine::batch_execute`, `connect_standalone`, and
  SQLSTATE on `QueryError` via `QueryError::sqlstate()`.
  `connect_standalone` logs a driver error that ends the connection.
- **cli**: `[migrate]` and `[migrate.adopt]` sections in `prax.toml`
  (lock timeout, retries, adoption). `PRAX_MIGRATE_LOCK_TIMEOUT_MS` and
  `PRAX_MIGRATE_LOCK_RETRIES` override `[migrate]`.
- **cli**: `prax migrate resolve <id> --checksum` accepts a changed
  migration; `--reason` is recorded for every kind of resolution.
  `prax migrate reset` holds the advisory lock and its warning names the
  event log's schema it drops.

### Fixed

- **cli/query**: `db pull --include-views/--include-materialized-views`
  writes views the schema can read: a `view` block (`@@materialized` for a
  materialized one; it wrote an unparseable `materializedView`), its
  columns as typed fields (read from `pg_attribute`; there were none),
  `@@map` to its real name, a materialized view's indexes, and its SQL
  (prax's record for a view `migrate dev` created, else PostgreSQL's
  definition). The pulled schema validates and `migrate dev` finds no
  changes in its views. The other providers' views are written the same
  way. Pulled indexes (a table's or a materialized view's) leave their
  default operator classes out (no `defaultOps:`); a non-default one is
  `ops:`.
- **migrate**: a PostgreSQL view or materialized view a migration
  recreates keeps what was set on it in the database: its privileges
  (column ones too, and no other: what the schema's default privileges
  grant on the new view is revoked), owner, options (`security_barrier`,
  `security_invoker`, `check_option`, storage parameters), comments,
  column defaults, rules and `INSTEAD OF` triggers; a materialized one its
  statistics targets and that it holds no data (`WITH NO DATA`: it is
  not filled). What cannot be set again (a rule using a column the view
  no longer has) fails the migration, naming the view. The migration captures them just before the
  drop (into a temporary table dropped at commit) and sets them again after
  the view and its indexes are created, so each database it is deployed
  to keeps its own; a comment in the migration says so. They were lost.
- **migrate**: views recreated around a column type change only it reaches
  are recreated by the down too (around the type change back, keeping
  their privileges and settings, from the schema's SQL) when the change is
  reversible, instead of making the migration irreversible. A rollback no
  longer fails on a view whose name holds a quote.
- **migrate**: view SQL ending in a `--` comment no longer makes the
  migration creating the view a syntax error.
- **migrate/cli**: a view reading a partition itself is recreated around a
  change of its partitioned table's column types, as one reading the table
  is.
- **migrate/cli**: the index changes of a materialized view whose
  recreation is held back are made in place instead of being held back
  unmentioned.
- **migrate/cli**: a declared view recreated only because a column type
  change reaches it is held back with that change when the change is held
  back (an undeclared view reading the column, without
  `--allow-destructive`): `migrate dev` no longer writes and applies a
  migration dropping and recreating it on every run. Both are listed as
  skipped, and `dev` exits 5 having written nothing, as for any skipped
  destructive change.
- **migrate/cli**: a view reading a table's whole row (`row_to_json(p)`,
  `SELECT p FROM people p`), for which PostgreSQL records no column
  dependency, is taken to read every column of the table: retyping or
  dropping any recreates it around the change (it was left in place, its
  output keeping the old row type), and an undeclared one holds the
  retype back until `--allow-destructive`.
- **migrate/cli**: removing an enum value under a view using the enum (a
  column of the type or an array of it read in any way, the table's whole
  row, or a value of it in its SQL) no longer fails
  (`cannot remove values from enum ...: column ... of view ... uses it`):
  a declared view, materialized or not, is dropped before the type is
  recreated and created again after; an undeclared one is dropped with
  `--allow-destructive` (the removal is held back with it until then).
  Introspection reads the enum types a view uses as dependencies
  (`ViewDependencyInfo`/`ViewDependency` by the type's name); `ViewReach`
  gains `Enum`.
- **migrate**: removing a materialized view's `@@unique`, or changing its
  definition, emitted `ALTER TABLE ... DROP CONSTRAINT` on the view and
  failed (42809); a materialized view's indexes are now dropped with `DROP
  INDEX` alone, and never created or dropped as constraints.
- **migrate/cli**: retyping or dropping a column (or dropping a table) an
  unchanged view reads no longer fails (`0A000 cannot alter type of a
  column used by a view`, `2BP01`). `migrate dev`/`diff` read what each
  existing view reads from `pg_depend` and drop every view the change
  reaches (directly or through other views, materialized ones included)
  before it, in dependency order, and recreate the declared ones from the
  schema after; a view reading the table but not the column is left
  alone. A view the schema does not declare is dropped only with
  `--allow-destructive`: without it, the type change it stands in the way
  of (and a recreation of a view it reads) is held back with it, listed as
  skipped. A declared view whose unchanged SQL reads a column or table the
  schema drops is refused, naming both. Views are dropped without
  `CASCADE` (what reads one is dropped first), so nothing is dropped
  silently.
- **migrate/cli**: the comment of a PostgreSQL view prax creates keeps
  someone's comment text: prax's record follows it, after a
  `prax:view:v2` marker line, and a recreated view gets the text back.
  The record also holds PostgreSQL's definition of the view as created
  (`pg_get_viewdef`, read with only `pg_catalog` searched): a view
  changed by hand (`CREATE OR REPLACE VIEW`) no longer matches it, so
  `migrate dev` recreates it from the schema instead of reporting no
  changes.
- **migrate/cli**: whether a PostgreSQL view changed is decided on
  PostgreSQL's definitions: the schema's SQL, rendered through a temporary
  view (rolled back), against the view's current `pg_get_viewdef`. prax's
  record in the view's comment is only a cache, so a comment removed or
  replaced by hand, a definition a major PostgreSQL upgrade prints
  otherwise, or a schema whose SQL is only reworded no longer recreates
  the view: `migrate dev` writes the record again (`COMMENT ON`, any
  comment text kept) and leaves the view in place. When the schema's SQL
  cannot be rendered, it is compared as written.
- **migrate**: the order views are created in reads only the relations a
  view's SQL reads (after `FROM`, `JOIN` or a comma of a `FROM` list,
  quoted or qualified): a column, alias, function or `E'...'` string named
  like another view no longer orders it after that view. A `FROM` inside a
  function call (`EXTRACT(year FROM col)`, `TRIM(BOTH FROM col)`,
  `SUBSTRING(s FROM 1)`, `OVERLAY(... FROM ...)`) or in `IS [NOT] DISTINCT
  FROM` reads no relation.
- **cli**: `migrate dev` with a partly applied migration whose directory
  is missing stops at the pending-migrations check, naming it and its
  recovery, before generating anything (it generated a migration, failed
  to apply it and removed it).
- **cli/query**: introspection (`migrate dev`/`diff`, `db pull`) leaves
  out what an extension created in the schema (`pg_depend` `deptype =
  'e'`): its tables, views, materialized views and enums. A schema with
  `pg_stat_statements` (or PostGIS's `geometry_columns`) installed in it
  never reached "No changes" (the extension's views were undeclared views
  to drop), and `--allow-destructive` failed with `2BP01`.
- **migrate**: a PostgreSQL migration drops what something depends on
  after that something: an enum after the table, column or column type
  using it (removing a model, a column or a column's type with its enum
  failed with `2BP01 cannot drop type ... because other objects depend on
  it`), and after the views and functions it changes; dropped and altered
  views before the tables and columns they read; tables before the new
  ones are created and dropped indexes before new ones (a name either
  frees can be taken); extensions last.
- **migrate/cli**: views are created in dependency order (a view after the
  views its SQL reads, else in schema order) and dropped in reverse, and a
  kept view reading an altered one is recreated with it (the altered
  view's drop takes it along). `migrate dev` reads the database's views:
  a view the schema declares unchanged is left alone (it was recreated on
  every run, so `dev` never reported "No changes"), one it no longer
  declares is dropped (held back as destructive without
  `--allow-destructive`), and views are matched by their database name
  (`@@map`), their SQL compared whitespace aside. A PostgreSQL view prax
  creates records its SQL as written in its `COMMENT` (`prax:view:v1`),
  which `dev` and `db pull` read as its definition.
- **migrate**: a dropped or recreated PostgreSQL view is dropped as a
  materialized view when the database has one, else as a view (`DROP VIEW`
  refused a removed materialized view, and a view made materialized was
  dropped with `DROP MATERIALIZED VIEW`).
- **migrate**: a migration directory that cannot be read (a manifest that
  does not parse, ...) says "Invalid migration:" once (it was repeated
  inside the message).
- **cli**: `prax migrate status` counts a partly applied migration once,
  as partly applied (it was also counted as pending, and one whose
  directory is gone was left out of the total), and for one whose
  directory is missing says to restore the directory before finishing it
  with `deploy`, or to resolve it with `--rolled-back`.
- **migrate**: `shadow::detect_drift` reports drift in schema order (models,
  then each model's fields and indexes as declared); it followed hash set
  order, so the same drift read differently from run to run.
- **cli**: `prax db pull` leaves out (with a warning) a foreign key
  referencing one partition of a partitioned table (a DEFAULT partition,
  say) instead of the table: it was pulled as a relation to a model the
  partition fold removed, an invalid schema, with exit 0. `migrate dev`
  never touches it.
- **cli**: `prax migrate dev` with a model declared for a table without a
  primary key (one `db pull` leaves alone) adds the model's primary key
  (and its other changes) instead of creating the table (which failed:
  the table exists), and keeps the foreign keys into it rather than adding
  a second one. A model declared for a partition is refused, naming it
  and its partitioned table ("table ev_def is a partition of ev; declare
  the parent instead").
- **cli**: `prax db pull` writes a table without a primary key commented
  out, with a warning, and lists it under the tables commented out (a
  model needs an `@id`; the pulled model had none, so `validate` and `dev`
  failed with exit 3 while the pull exited 0 silently). A foreign key
  referencing it is left out with a warning, and `migrate dev` never
  creates, alters or drops either, warning about each.
- **cli**: a partitioned table is one table to `prax db pull` and `prax
  migrate dev`/`diff`: its partitions are no models of their own, a
  partition's index attached to the table's is no index of its own, and a
  foreign key's clones (one per partition it references) are part of it.
  `dev` tried to drop a partition's index (`cannot drop index … because
  index … requires it`) and pulled a model per partition.
- **cli**: `prax db pull`'s summary says `tag (1 column)`, not `1 columns`.
- **migrate**: removing a value from an enum that is a partition key (of a
  table or a sub-partitioned partition, a key column or expression) stops
  before changing anything with `enum X is the partition key of table T;
  values cannot be removed automatically…`, instead of PostgreSQL's
  `cannot alter column … because it is part of the partition key`. The
  enums page also says a partitioned table's indexes are rebuilt (each
  partition's under the name PostgreSQL chooses, an `ON ONLY` one complete).
- **migrate**: a database error is stated once: the driver's restatement
  (`…: db error: ERROR: <the same message>`) is dropped (a hint or detail
  it adds is kept), and the event log's lock error no longer nests a second
  `SQL error:` (`failed (SQL error: …)`).
- **migrate/cli**: `prax migrate deploy` (and its `--dry-run`, and `dev`)
  fails with exit code 5, naming the migration and how to recover, while a
  partly applied migration's directory is missing; it reported "No pending
  migrations to apply" and exited 0.
- **migrate/cli**: steps are numbered from 1 in every message: a failed
  step (`Migration '…' step 2 ('second.sql') failed`), a connection lost in
  a non-transactional step, a changed applied step, and `migrate history`'s
  step events said `step 1` for the second step (as `status` and
  `rollback` already counted). The event log still stores zero-based
  indices.
- **migrate/cli**: `migrate diff` and `migrate dev` write the same
  migration, byte for byte, every run over the same schema and database:
  tables, enums, views and columns to create, alter and drop, and
  procedures and triggers, come out in the schema's order (drops by name),
  never a hash map's iteration order, which changed from run to run.
- **migrate**: removing an enum value no longer loses a partitioned table's
  index: it was recreated `ON ONLY` the parent, invalid and without its
  partitions' indexes (a unique one enforced nothing) while the migration
  succeeded. It is recreated on every partition, and every recreated index
  (each partition's too) must be valid or the removal fails naming it. On
  TimescaleDB a hypertable's index and its chunks' copies are recreated
  (an index made on one chunk alone is refused up front), and a
  partition's own default is kept. A default, check constraint or index
  naming a removed value fails it before anything changes, naming the
  object and the value (it was a bare `22P02`).
- **migrate**: `migrate reset` (`PgMigrator::reset`, `reset_schema`) no
  longer hangs while another session holds a lock on a table in the
  schema: the drop waits only `lock_timeout_ms`, is retried
  `lock_retries` times, then fails naming the schema and the lock, with
  nothing dropped.
- **migrate**: a shadow database's statement timeout applies to the
  connections that run migrations only, not to its `CREATE` and `DROP
  DATABASE`, which wait for a checkpoint and failed under load.
- **migrate/cli**: introspection gives tables whose names make one model
  name (`order_line` and `"OrderLine"`) a model each (`OrderLine2`, with
  its `@@map` and a warning); `db pull` dropped one silently and `migrate
  dev`'s diff source lost it.
- **cli**: `db pull`'s summary does not count a table written commented
  out (an unsupported name) as pulled; it is listed on its own.
- **cli**: the partly-applied rollback refusal reads "some of its steps"
  (was "its's"), is shown once under "Migration error:" (it was doubled),
  and names `prax migrate resolve`, not the library's `PgMigrator::resolve`.
  `migrate dev` reports a pending migration it applied part of with the
  recovery `deploy` prints; `migrate status` lists a partly applied
  migration whose directory is gone on a row of its own; `migrate
  rollback` stopped at an `_enum_values` migration says why (PostgreSQL
  cannot drop an enum value) and what to do instead.

- **migrate**: enum variants are created, added and compared by the value
  the database stores (`@map`, else the name), as defaults and the
  generated client already used it: the documented `ACTIVE @map("active")`
  with `@default(ACTIVE)` no longer fails on an empty database (22P02), a
  database with the mapped labels no longer gets irreversible `ADD VALUE`s,
  and a pulled `Very_Sad @map("Very Sad")` rebuilds a fresh database with
  the right label. Adding, changing or removing a variant's `@map` renames
  the label (`ALTER TYPE ... RENAME VALUE`, renamed back by the down) when
  the variant's name identifies the database's label (introspection names a
  label after itself); a variant replaced by another (`ADMIN` by `OWNER`,
  even in the same place) is never a rename, which would relabel its rows:
  the new value is added and the old one's removal is destructive
  (`--allow-destructive`). Labels are quoted as SQL literals (`'it''s'`).
- **migrate**: enums are compared, altered and dropped by their database
  name (`@@map`): a schema's `Role @@map("user_role")` is the `user_role`
  type introspection names `UserRole`, so the second `migrate dev` no
  longer wants `DROP TYPE` + `CREATE TYPE` (42710 forever), and a variant
  added to it is an `ALTER TYPE "user_role" ADD VALUE`.
- **cli**: an enum value added and used in one `migrate dev` (a default, a
  new column defaulting to it, an index predicate naming it) applies: the
  `ADD VALUE`s are a migration of their own
  (`<timestamp>_<name>_enum_values`), applied and committed before the
  migration with the rest, since PostgreSQL refuses a new value used in the
  transaction that added it (55P04). Each is atomic: when the rest fails,
  only its directory is removed, the applied enum values migration stays on
  disk, and the next `dev` generates only the rest, so the migrations still
  build a fresh database. `migrate diff` prints the two as separate scripts
  (and `--output` writes them as marked parts), the first to be committed
  before the second runs.
- **migrate/cli**: removing an enum value with `--allow-destructive` works on
  PostgreSQL (it produced no SQL, so `dev` said "No changes" while plain
  `dev` failed): the type is recreated in one `DO` block, rewriting every
  column (and enum array column) of it and keeping their defaults, partial
  index predicates and check constraints. A row still holding a removed
  value fails it, naming the value, table and column, and nothing changes;
  a view, function or domain using the type stops it with an error naming
  it. The migration has no down.
- **migrate/cli**: `migrate rollback` (and `--to`) refuses while a migration
  is partly applied (a failed deploy committed some of its steps), naming
  it and the recovery (finish it with `deploy`, or revert it by hand and
  `resolve --rolled-back`); it used to roll back the migration before it
  and drop its data. `migrate status` shows such a migration as
  "◐ Partly applied (step N of M failed)" and exits non-zero, and the
  `deploy` and `dev` failure messages give that recovery, suggesting a
  rollback only for an applied migration with a `down.sql`.
- **migrate/cli**: the event log's own statements (reading and appending
  events, creating the log) wait for a lock only `lock_timeout_ms` and are
  retried `lock_retries` times: an `ACCESS EXCLUSIVE` lock on
  `_prax_migrations` no longer hangs `deploy` or `status`, which fail with
  an error naming the event log and the lock.
- **cli**: a new migration's id avoids every id the event log records, not
  only those on disk (a migration `dev` removed after it failed keeps its
  `Failed` events).
- **cli**: `db pull` writes the database's real name in its header (it read
  `// Database: database`), never the URL. A table, column or enum whose
  name has characters other than letters, digits, `_` and `.` (`"Order
  Line"`, `"first name"`), which prax does not support, is written
  commented out with an "unsupported" warning instead of breaking the
  schema's syntax, so the pulled schema passes `prax validate`; a column
  of such an enum, a table whose primary key is such a column, and the
  indexes, constraints and foreign keys using them go with it. `migrate
  dev` leaves the same objects unmanaged (never created, altered or
  dropped), with the same warnings.
- **schema**: a syntax error names its line and column and what was
  expected (it read only "syntax error in schema"); an extension written
  with a `-` says to write `_` (`uuid_ossp`). An `extensions` array may
  span lines, with comments and a trailing comma. The PostgreSQL docs'
  `extensions = [pg_trgm, vector, uuid-ossp]` (a syntax error) now reads
  `uuid_ossp`.
- **migrate/cli**: introspection never drops a column whose name differs
  from another's only in case (`"id"` and `"ID"`): each gets a field of its
  own (`id_2 @map("ID")`), and keys, indexes and relations reference it.
- **cli**: `prax db pull --output -` and `--print` write only the schema
  (or JSON, or SQL) to stdout, every message to stderr, so `prax db pull
  --output - > schema.prax` validates and `--format json --print | jq`
  parses; migration tracking tables (`_prax_migrations`, its legacy and
  backup tables) are neither pulled nor listed under "Tables Introspected".
- **cli**: `prax db pull` declares the installed extensions (but `plpgsql`)
  the pulled schema holds or uses (a column's type, an index's operator
  class or method, a column default's function) as the datasource's
  `extensions`, so `diff --from-empty` of the pulled schema builds a fresh
  database; as for any declared extension, the next `migrate dev` writes
  `CREATE EXTENSION IF NOT EXISTS` until a migration file creates it.
- **migrate/cli**: `prax validate` and `prax migrate dev` (exit 3) list
  every name clash PostgreSQL would refuse: tables, views, materialized
  views and composite types (relations); enums, composite types and
  tables' and views' row types (types); a table's columns (two fields
  mapped to one column); an index named as a view; all compared as
  PostgreSQL cuts names (63 bytes). A serial column's sequence sharing a
  relation's name is a warning (`sequence_name_warnings`), not an error:
  PostgreSQL picks another name for the sequence when the name is taken,
  and only the other relation created after the sequence fails. The
  project's provider decides the rules: MySQL, SQLite and SQL Server get
  their own (tables and views, columns, their index rules), and a primary
  key name is no longer an object on SQLite.
- **cli**: a serial column of a composite primary key is pulled as `@auto`
  without `@id`, which validates and round-trips (now pinned by tests).
- **migrate**: a unique on a column of a composite primary key (or a
  `@@unique` repeating the primary key's columns) converges: PostgreSQL
  folds such a UNIQUE into the key in `CREATE TABLE`, so it is added after
  the table; moving a primary key to a composite one applies in one
  `migrate dev` and rolls back.
- **migrate**: name clashes are checked schema-wide by PostgreSQL's rules:
  tables, indexes and index-backed constraints (primary keys, uniques)
  share one namespace per schema; foreign key names are per table.
- **cli**: a primary key change held back (`--allow-destructive` not given)
  also holds back the new key's added columns, and the indexes and foreign
  keys on them.
- **cli**: `prax validate` says `1 validation error`, not `1 validation
  errors`.
- **cli**: `prax db pull` output for PostgreSQL passes `prax validate`, and
  `migrate dev` against the same database finds no changes: index `map:`
  and partial `where:` are kept, two foreign keys to one table get distinct
  relation names, a nullable self-relation is optional, an enum default is
  its value's name, a serial column is `@id @auto` without its sequence
  default, and the formatter escapes quotes and backslashes in strings.
- **migrate**: an enum default is compared and written as the value the
  database stores (`@default(read_only)` on `read_only @map("read only")`
  is `'read only'`).
- **docs**: `prax migrate deploy` exits 0, with a warning, when an applied
  migration's directory is missing; `prax migrate status` exits 5 for it.

- **migrate**: removing a relation and the `@unique` it referenced in one
  change writes a migration that applies without `--allow-destructive`
  (the unique drop was kept while the foreign key drop was held back, so it
  failed with 2BP01).
- **migrate**: a new table can reference a column or `@unique` added to an
  existing table in the same migration (it failed with 42830).
- **migrate**: a rename (or a new index) that takes a name an identical,
  kept index still holds renames that index to the schema's name for it
  first (it failed with 42P07).
- **migrate**: a step failing because a NOT NULL column meets rows without
  a value (23502, `contains null values`, e.g. a required column added to a
  populated table) says what to do: `@default(...)`, an optional field, or
  a manual step that backfills before `SET NOT NULL`.
- **migrate**: the extension scan skips dollar-quoted bodies and `E'...'`
  strings: a `CREATE EXTENSION` inside a function body is not taken as
  created by the migration files.
- **cli**: an index using a collation other than its column's (`COLLATE
  "C"`) or storage parameters other than pgvector's (`fillfactor`,
  `fastupdate`, `deduplicate_items`, ...) is introspected as one a schema
  cannot declare: left as it is with a warning, never taken to equal a plain
  declaration. Warnings about such indexes come out sorted by table and
  name, and introspected indexes, foreign keys and enums in name order.
- **migrate**: declared datasource extensions are written into a migration
  unless an existing migration file creates them, even when the development
  database already has them installed, so `migrate reset` and a fresh
  database rebuild from the files (they failed with `type "vector" does not
  exist`).
- **migrate**: within a migration, PostgreSQL drops foreign keys and
  indexes (across every table) before changing columns, and creates them
  after: a type change whose old index's operator class does not fit the
  new type, and a relation dropped with the unique it referenced, apply.
- **migrate**: introspection no longer reads an index as a different one: a
  key that is an expression, `INCLUDE` columns and DESC/NULLS FIRST columns
  are read, and such an index (or one of an unknown method) is left as it
  is with a warning naming it, never compared, dropped or recreated; a
  schema index of its name is taken to be it. `db pull` leaves it out with
  a comment.
- **cli**: composite foreign keys are introspected column by column (they
  read as every column paired with every referenced one), so a unique a
  composite foreign key references is not recreated: `dev` stops, naming
  the foreign key, instead of failing at apply with 2BP01.
- **cli**: `migrate status` shows the baseline of a legacy table not yet
  adopted as "Adopt pending (baseline)", not "Applied".
- **cli**: only a read that gave up waiting for a lock (SQLSTATE 55P03) is
  reported as a locked table; other failures (a `statement_timeout`, ...)
  surface with PostgreSQL's message. It exits with 1, as the README now
  says.

- **migrate**: a single-column `@@unique` converges (the second `dev`
  failed with 42P07: the database's constraint reads back as a field-level
  `@unique`, which the differ did not see as an index); adding or removing
  `@unique` on an existing column now creates or drops the UNIQUE
  constraint (it was ignored).
- **cli**: `migrate dev`, `migrate diff` and `db pull` read the database
  with a 10 s `lock_timeout`: behind another session's `ACCESS EXCLUSIVE`
  lock on a table they used to wait indefinitely; they now fail, naming the
  locked table and saying nothing was written. `db pull` no longer retries
  such a read without the extension catalog (which waited on the lock
  again).
- **cli**: `migrate dev` removes the migration directory it generated when
  that migration fails to apply (unless a step of it was applied), and
  shows its SQL with the error.
- **cli**: the generated-client compile test builds under
  `CARGO_TARGET_DIR` when it is set.
- **schema**: list defaults validate for every element type
  (`Boolean[] @default([true, false])`, `DateTime[]`, `Bytes[]`, `Uuid[]`),
  and Boolean list defaults converge.
- **cli**: the additive-only header of `dev`/`diff` output appears only
  when destructive statements were omitted, and says how many.
- **cli**: `prax migrate rollback` reports migrations by directory name.
- **migrate**: `dev` ignores the `<table>_v1_backup` table the V1 upgrade
  leaves (and the adopted legacy table's backup), in the configured
  schema and table.
- **migrate**: columns of types prax cannot map keep their list marker
  (`text[]` compares as `text[]`), an index on one is left alone with a
  warning, and a nullability or default change on one warns instead of
  being ignored silently.
- **migrate**: retyping a PostgreSQL column that has a default drops the
  default, changes the type and sets the default again (and the down
  likewise); retyping a column to or from an enum is detected.
- **docs**: `migrate diff` is documented as comparing with the configured
  database (it was described as printing the full schema); the squashing
  steps use `migrate diff --from-empty`. The index examples are valid
  schemas (operator classes for GIN on text, no GiST on Json, partial
  and `NULLS NOT DISTINCT` uniques), and the index-type table matches
  what each database accepts.

- **migrate**: an applied migration whose directory was removed on purpose
  (squashed into a baseline) can be acknowledged with a `removed` entry in
  `resolutions.toml` (`ResolutionAction::Removed`, `Resolution::removed`;
  CLI: `prax migrate resolve <id> --removed`), after which `migrate status`
  exits 0 and deploy no longer warns about it. `ResolutionCounts` gains
  `removed`. The migrations docs describe squashing.
- **cli**: `migrate dev` warns about applied migrations whose directory is
  missing, as `status` and `deploy` do.
- **migrate**: the refusal of a prax V1 migration table says that nothing
  upgrades it automatically and carries the SQL to run once (new
  `Bootstrap::upgrade_sql` / `Bootstrap::migration_instructions_for`, schema
  qualified, in one transaction; it also renames the V1 primary key so the
  event log can be created). It no longer points at the nonexistent
  `prax migrate init` / `prax migrate bootstrap`. `MIGRATE_V1_TO_V2_SQL` now
  writes the `type` tag the event log's readers need.

- **migrate**: `migrate dev` no longer drops or re-adds columns whose type
  prax cannot map (`interval`, `point`, ...): they stay as they are, a
  field declaring the same native type (`String @db.Interval`) compares
  equal, and a field declaring another type gets a warning instead of DDL.
- **migrate**: every PostgreSQL type the docs list (`@db.Uuid`, `@db.Json`,
  `@db.JsonB`, `@db.Time`/`@db.Timetz`, `@db.Inet`, `@db.Cidr`,
  `@db.MacAddr`, `@db.MacAddr8`, `@db.Xml`, `@db.Money`, `@db.TsVector`,
  `@db.Citext`, `@db.Bit`, ...) and scalar lists (`String[]`, `Int[]`, enum
  lists, with `@default([...])`) are generated natively and read back the
  same, so a second `migrate dev` is a no-op. `@db.Json` is `JSON` (not
  `JSONB`), and json/jsonb and time/timetz no longer compare equal. A type
  prax cannot create (a MySQL-only `@db.TinyText` on PostgreSQL, an unknown
  `@db` type, `Unsupported("...")`, `@db.Citext` without the `citext`
  extension) is an error naming `model.field` and the type, and no
  migration is written.
- **migrate**: removing a `@default` is a change: PostgreSQL and DuckDB
  `DROP DEFAULT` (the down sets the old default again), MySQL `ALTER COLUMN
  ... DROP DEFAULT`, SQL Server drops the column's default constraint
  (also before replacing a default), and SQLite warns that it cannot alter
  a column. Relaxing `NOT NULL` is reversible (`SET NOT NULL`).
- **migrate**: `@default(cuid())`, `cuid2()`, `ulid()` and `nanoid()` emit no
  SQL default (the client generates them); `dbgenerated("x")` emits `x`
  verbatim; `uuid()` is `gen_random_uuid()` on PostgreSQL and DuckDB,
  `(UUID())` on MySQL, `NEWID()` on SQL Server and a random hex string on
  SQLite. PostgreSQL defaults that are expressions (`'a'::text ||
  'b'::text`, `nextval(...)`, `lower('X'::text)`) are read back whole as
  `dbgenerated(...)`; a `::` is a cast only when a type name is all that
  follows it.
- **cli**: a UTF-8 byte order mark at the start of `.env` is skipped instead
  of making its first line unparseable.
- **cli**: a migration `migrate dev` creates without `--name` is
  `<timestamp>_migration`, no longer repeating the timestamp
  (`<timestamp>_migration_<timestamp>`).
- **cli**: a checksum mismatch from `migrate deploy` or `migrate dev` names
  the migration's directory and the CLI's remedy (`prax migrate resolve
  --checksum <directory>`), and a legacy tracking table without adoption
  points at `[migrate.adopt]`; neither names library API
  (`PgMigrator::accept_checksum`, `PgMigratorBuilder::adoption`) any more.
  The library's messages are unchanged; the adoption remedy is
  `prax_migrate::postgres::CONFIGURE_ADOPTION_HINT`.
- **cli**: `prax db push` is listed as not yet available (in its help, the
  CLI README and the migrations docs), and its error points at `prax migrate
  dev` instead of external tools.

- **migrate**: foreign keys are diffed on their whole definition (columns,
  referenced table and columns, `onDelete`/`onUpdate`, `NoAction` being the
  same as none): a changed one is dropped and added, reversibly, and one the
  database has under another name is renamed (`RENAME CONSTRAINT` on
  PostgreSQL) instead of recreated.
- **migrate**: primary keys are diffed: a moved key is dropped and added in
  one `dev` (foreign keys that reference it are dropped first and added
  again after), a renamed one is renamed, reversibly; `@id` columns are
  always `NOT NULL`. `dev` without `--allow-destructive` holds back a key
  change a kept table's foreign key references.
- **migrate**: names are compared and created as PostgreSQL keeps them (cut
  to 63 bytes, never inside a character), so a long derived foreign key,
  index or table name no longer changes on every `dev`. An explicit name
  over 63 bytes is a schema error (exit code 3) from `validate`,
  `migrate dev` and `migrate diff`, naming it and its length. Foreign key
  and mapped primary key names are part of the name clash check.
- **migrate**: relation references are checked on SQLite and SQL Server as
  on PostgreSQL (a unique key or the primary key); on MySQL the referenced
  columns need only be indexed.
- **migrate**: dropping a partial unique index emits only `DROP INDEX`.
- **cli**: `db pull` writes a unique index it cannot declare as it is
  (`DESC`, a collation, storage parameters) as `@@unique(..., map:)` when a
  foreign key references it, so the pulled schema validates.
- **cli**: the warning for an index a schema cannot declare no longer
  repeats its reason.

## [0.16.0] - 2026-12-17

### Breaking

- **schema**: prax-schema, prax-migrate and prax-orm-cli move from `toml`
  0.9 to `toml` 1.2 (#77). `SchemaError::TomlError` carries a
  `toml::de::Error` from toml 1.x, so code that builds or matches on that
  error's `source` needs toml 1.x as well.

## [0.15.0] - 2026-12-12

### Breaking

- **sqlite**: prax-sqlite moves from rusqlite 0.32 / tokio-rusqlite to
  rusqlite 0.43 (libsqlite3-sys 0.40, bundled SQLite 3.54), fixing
  RUSTSEC-2026-0459 (CVE-2026-119375). prax-sqlite no longer depends on
  tokio-rusqlite, whose releases each pin one rusqlite minor: it runs each
  connection on its own thread through a new `prax_sqlite::AsyncConnection`
  (`call(|conn| ...)` takes a closure returning `rusqlite::Result`), and
  re-exports the `rusqlite` it uses as `prax_sqlite::rusqlite`.
  - `SqliteConnection::inner()` returns `&AsyncConnection` (was
    `&tokio_rusqlite::Connection`).
  - `SqliteError::Sqlite` wraps `rusqlite::Error` (was
    `tokio_rusqlite::Error`); a stopped connection thread is the new
    `SqliteError::ConnectionClosed`. `From<tokio_rusqlite::Error>` is
    replaced by `From<AsyncConnectionError>`.
  - rusqlite's own API changed between 0.32 and 0.43 (e.g.
    `Statement::column_names()` returns an iterator).
- **sqlite**: the `vector` feature no longer depends on the
  `sqlite-vector-rs` crate (its library API pins rusqlite < 0.40). prax-sqlite
  loads the extension library itself (`find_vector_extension`,
  `load_vector_extension`, `VECTOR_LIB_ENV`); it is found the same way as
  before (`SQLITE_VECTOR_RS_LIB`, next to the executable, or `target/`).
- **sqlx**: prax-sqlx moves to sqlx 0.9.1 (its `sqlite` feature now links
  libsqlite3-sys 0.40). Raw SQL passed to sqlx is wrapped in
  `AssertSqlSafe`; `SqliteHelpers::get_columns` quotes the table name.
- **mongodb**: prax-mongodb moves from `mongodb` 2.8 / `bson` 2 to
  `mongodb` 3.11 / `bson` 3.1, and `prax-query`'s `mongodb` feature to
  `bson` 3. This drops rustls 0.21, rustls-webpki 0.101, webpki-roots 0.25
  and trust-dns/idna 0.2 from the MongoDB dependency tree, fixing
  RUSTSEC-2024-0421 (idna), RUSTSEC-2026-0346 / -0349 (rustls 0.21) and
  RUSTSEC-2026-0381 (webpki-roots 0.25) for MongoDB users.
  - Driver and BSON types re-exported or returned by prax-mongodb
    (`Bson`, `Document`, `ObjectId`, `mongodb::Collection`,
    `mongodb::ClientSession`, ...) are the 3.x types. Driver calls no longer
    take a trailing options argument (`find(filter).await`,
    `insert_one(doc).session(&mut s).await`).
  - `MongoError::Bson` wraps `bson::error::Error`; `MongoError::BsonDe` is
    removed (bson 3 has one error type for both directions). ObjectId parse
    failures still map to `MongoError::InvalidObjectId`.
  - `FilterBuilder::by_id_str` and `filter::by_id_str` return
    `bson::error::Error` instead of `bson::oid::Error`.
- **build**: MSRV is now Rust 1.94.1 (required by mongodb 3.11).
- **mssql**: prax-mssql moves from `tiberius` 0.12 / `bb8-tiberius` 0.16 to
  `tiberius` 0.13 / `bb8-tiberius` 0.17, whose TLS runs on rustls 0.23 and
  rustls-webpki 0.103. This drops rustls 0.21 and rustls-webpki 0.101 from
  the SQL Server dependency tree, fixing RUSTSEC-2026-0098, -0099, -0104,
  -0382 (rustls-webpki 0.101) and RUSTSEC-2026-0346, -0349 (rustls 0.21) for
  SQL Server users. prax-mssql's own API is unchanged, but the driver types
  it exposes are the new versions': `MssqlConfig::to_tiberius_config()`
  returns a tiberius 0.13 `Config`, `MssqlError::SqlServer` wraps a tiberius
  0.13 error, and `MssqlConnection::inner()` returns a bb8-tiberius 0.17
  pooled connection. prax-mssql's MSRV is now Rust 1.88 (tiberius 0.13's).

### Changed

- **actix**: prax-actix depends on actix-web 4.22 with default features
  off. It only uses actix-web's core types; the defaults pulled `cookie`
  0.16 (RUSTSEC-2026-0594) and, through `http2`, `h2` 0.3
  (RUSTSEC-2026-0258) into every prax-actix build. Applications enable the
  actix-web features they use (cookies, http2, compression, ...) on their
  own actix-web dependency, as before.
- **profiling**: the `cpu-profiling` feature uses pprof 0.15 for sampling
  and inferno 0.12 to render the flamegraph (`examples/profile_cpu.rs`),
  instead of pprof's own `flamegraph` / `criterion` features, which pin
  inferno 0.11 / quick-xml 0.26 (RUSTSEC-2026-0194, RUSTSEC-2026-0195) and
  criterion 0.5. The flamegraph output is unchanged.
- **deps**: mysql_async 0.37 (prax-mysql; drops lru 0.16, RUSTSEC-2026-0253,
  and rustls-pemfile), rust_decimal 1.43 (drops the optional rkyv 0.7,
  RUSTSEC-2026-0235, from Cargo.lock), and a `cargo update` that moves
  anyhow, arrow, cxx, event-listener, memmap2 and rustix to patched
  releases (RUSTSEC-2026-0190, -0442, -0202, -0221, -0186, -0486).
  prax-import's benchmarks use the workspace criterion (0.8).
- **cassandra**: TLS certificate and key files are parsed with
  rustls-pki-types' `PemObject` instead of the unmaintained `rustls-pemfile`
  (RUSTSEC-2025-0134). Accepted formats and error messages are unchanged.

### Added

- **redb Support** (`prax-redb`) - Embedded, pure-Rust engine on the
  [redb](https://www.redb.org) key-value store, with no C dependencies. Enable
  the `redb` feature of `prax-orm`. It executes the SQL Prax generates, so
  CRUD, upserts, aggregates, relation filters and includes, nested writes and
  transactions work through the normal client. `RedbEngine::ensure_table`
  creates a model's table; a DDL subset covers typed columns, defaults, unique
  constraints and indexes. Foreign keys are not enforced, and joins, CTEs and
  `prax migrate` are not supported.

## [0.14.0] - 2026-12-04

### Changed

- **BREAKING** (`workspace`): replaced the `chrono` dependency with the
  [`time`](https://docs.rs/time) crate (0.3) across every crate. Generated
  models and filters now use `time` types instead of `chrono`:
  `chrono::DateTime<Utc>` → `time::OffsetDateTime`, `NaiveDateTime` →
  `time::PrimitiveDateTime`, `NaiveDate` → `time::Date`, `NaiveTime` →
  `time::Time`. Default-value generation emits `time::OffsetDateTime::now_utc()`
  (and `.date()` / `.time()`) in place of `chrono::Utc::now()`. Driver
  features were switched to their `time` variants (`tokio-postgres`
  `with-time-0_3`, `tiberius`/`sqlx` `time`, `bson` `time-0_3`). Temporal
  values still round-trip as RFC3339/ISO-8601 strings with microsecond
  precision, so stored data is unaffected; application code that names
  `chrono` types must migrate to the `time` equivalents. See
  `docs/chrono-to-time-migration.md`.

### Fixed

- **codegen**: models with a required `time::OffsetDateTime`, `time::Date` or
  `time::Time` field compile again. The generated `CreateInput` types
  derived `Default`, which the `time` types don't implement; `Default` is
  now written out, giving required temporal fields the values chrono's
  `Default` gave (the Unix epoch, 1970-01-01, midnight).
- **codegen**: `#[derive(Model)]` fields of type `time::OffsetDateTime`,
  `time::PrimitiveDateTime`, `time::Date` and `time::Time` get comparison
  filters (`gt`, `gte`, `lt`, `lte`, `in_`, `not_in`) again, and count as
  sortable for `min`/`max` aggregates.
- **duckdb**: builds against duckdb 1.20001: `DECIMAL` values convert from
  duckdb's own `Decimal` type, and `UHUGEINT` / `GEOMETRY` values map to JSON
  text.
- **security** (`deps`): require `url` 2.5.9 (RUSTSEC-2026-0592), `serde_json`
  1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650) and duckdb 1.20001, whose
  build no longer uses `zip` 6.0.0 (RUSTSEC-2026-0545, -0547, -0548).
  `cargo deny` ignores RUSTSEC-2026-0543 (chrono unmaintained) because
  chrono now arrives only through third-party drivers.
- **repo**: the cargo-husky `pre-commit` and `pre-push` hooks used the
  bash-only `&>` redirect under `#!/bin/sh`, so on systems where `sh` is
  dash they always reported "cargo not found".

## [0.13.3] - 2026-11-16

### Fixed

- **postgres**: a `PgEngine::transaction()` future cancelled (e.g. by
  `tokio::time::timeout`) or panicking while `BEGIN`, `COMMIT` or
  `ROLLBACK` was in flight could return its connection to the pool inside
  an open transaction, so the next borrower's autocommit statements ran in
  it; `Verified` recycling cannot detect this. The transaction guard is now
  armed before `BEGIN` is sent and disarmed only once the transaction is
  settled, so a cancellation at any of those awaits retires the connection
  instead of recycling it. A failed `BEGIN`, or a `COMMIT` that fails with a
  transport (non-server) error, also retires the connection.

## [0.13.2] - 2026-11-15

### Fixed

- **postgres**: client-side TCP liveness can be configured, so a pooled
  connection whose server vanished (RDS failover, network black-hole) is
  detected instead of hanging a query for ~15 minutes (unacknowledged
  data, `tcp_retries2`) to ~2h11m (idle, keepalive defaults). `PgConfig`
  gains `keepalives`, `keepalives_idle`, `keepalives_interval`,
  `keepalives_retries` and `tcp_user_timeout` (with matching
  `PgConfigBuilder` setters), applied by `to_pg_config()`. The libpq URL
  parameters `keepalives`, `keepalives_idle` / `keepalives_interval`
  (seconds), `keepalives_count` (alias `keepalives_retries`) and
  `tcp_user_timeout` (milliseconds) now set these client options; they used
  to be forwarded to the server as `-c` GUCs, so `?tcp_user_timeout=` set
  the server's option and `?keepalives_idle=` failed the connection. An
  invalid value is a configuration error; unset or `0` keeps the previous
  driver/OS defaults.

### Security

- RUSTSEC-2026-0459 (bundled SQLite CVE-2026-119375) is fixed in every
  crate that links SQLite; its `deny.toml` ignore is removed, as are eight
  diesel ignores that diesel 2.4 made stale. The ORM-comparison benches move
  to sea-orm 2.0, diesel 2.4 and diesel-async 0.10.

## [0.13.1] - 2026-11-15

### Breaking

- **sqlite**: the `vector` feature's SQL now matches what sqlite-vector-rs
  accepts. Before, the DDL used `rowid_column=` and `col='float4[N] ...'`
  arguments and searches called `vector_distance` on a vector column; no
  released sqlite-vector-rs accepts either, so creating a vector table or
  searching failed at runtime (the tests that would have shown it were
  skipped in CI).
  - `VectorIndex::new(table, element_type, dimensions, metric)` renders
    `CREATE VIRTUAL TABLE t USING vector(dim=, type=, metric=, mode=)`;
    `.index(None)` selects `mode=exact` (default HNSW). One vector per
    table: `rowid_column`, `column()` and `VectorColumnDef` are removed.
    A vector row's `rowid` is the owning row's integer primary key.
  - New `vector_table_name(table, column)`: `{table}_{column}_vectors`.
    `prax migrate` (SQLite) creates one such table per vector field (it
    used to create one `{table}_vectors` for all of them).
  - `VectorSearchBuilder` queries `knn_match(distance, ...) LIMIT k` and
    joins on the vector table's `rowid`; its default table is
    `{table}_{column}_vectors`. `metric()` and `rowid_column()` are
    removed (the metric is set on the table).
  - `HybridSearchBuilder` ranks the vector side with `knn_match`, with a
    new `candidates(n)` (default 100); `rowid_column()`,
    `vector_column()` and `metric()` are removed.
  - `DistanceMetric::InnerProduct` (and the migration generator) renders
    `ip`; it rendered `inner`, which sqlite-vector-rs rejects. Schemas may
    use `@metric("ip")` or `@metric("inner")`.
- **ci**: a new "SQLite vector extension" job builds sqlite-vector-rs
  v0.3.1 and runs the `vector` tests and the `vector_rag` example against
  it (`PRAX_VECTOR_E2E=1` fails the tests if the library is missing).

### Fixed

- **postgres**: `chrono::DateTime<Utc>` works with `timestamp without time
  zone` columns (Prisma's `DateTime` maps to `timestamp(3)`), read and
  written as UTC wall time. Binding a `DateTime<Utc>` (or any RFC 3339
  string with an offset) to a TIMESTAMP parameter converts it to UTC
  instead of failing with "not a valid ISO-8601 naive datetime for
  TIMESTAMP"; reading a TIMESTAMP column into `DateTime<Utc>` treats the
  stored value as UTC instead of failing to deserialize. Generated models
  that declare `DateTime<Utc>` on such columns can now `create`, `find` and
  `update`. TIMESTAMPTZ behaviour is unchanged. prax-sqlx already decoded
  TIMESTAMP as UTC; its TEXT-typed string parameters still need an
  explicit `::timestamp` cast, which stores a `DateTime<Utc>`'s UTC wall
  time.
- **release**: `scripts/publish.sh` sends a User-Agent to crates.io, which
  rejects anonymous API requests (HTTP 403). It checks the exact version
  (`/api/v1/crates/<name>/<version>`), retries a failed lookup and then
  aborts instead of treating it as "not published" and re-publishing
  everything. It also looks up `prax-cli` under its package name
  `prax-orm-cli` (it used to query the unrelated `prax-cli` crate).

## [0.13.0] - 2026-11-14

### Breaking

- **core**: `FilterValue` is `#[non_exhaustive]`; downstream matches need a
  `_` arm.
- **core**: `From<u8> for FilterValue` removed; use `i64::from(x)`.
  `#[derive(Model)]` `u8` fields keep working (converted via `i64::from`).
- **core**: `From<Vec<T>>` now yields `FilterValue::Array` (was `List`);
  `Vec<u8>`/`&[u8]` yield `FilterValue::Bytes`. `FilterValue::List` is not
  expanded into placeholders when bound as one parameter (Postgres rejects
  it): use `Filter::In` / `SqlBuilder::bind_in_slice` for `IN (...)`, or
  `FilterValue::Array` with `= ANY($1)` on Postgres.
- **core**: `ToFilterValue for Vec<u8>` now yields `FilterValue::Bytes` and
  `Vec<f32>` yields `FilterValue::Array` (both used to be a `List`), so
  their serialized form is now base64 and a JSON array respectively.
  `FilterValue::Bytes` serializes as base64 but no longer deserializes
  (`skip_deserializing`).
- **core**: `FilterValue::Array` binds as JSON text on MySQL, SQLite, DuckDB
  and MSSQL, including through `prax-sqlx` (BSON array on MongoDB, list on
  CQL). A `Vec` bound into `IN (?)` on MSSQL, `prax-sqlx` MySQL or
  `prax-sqlx` SQLite used to fail with an error; it now binds one JSON-text
  parameter and **silently matches nothing**. Use `Filter::In` /
  `SqlBuilder::bind_in_slice` for `IN` lists.
- **core**: the `#[non_exhaustive]` additions below also break exhaustive
  struct and variant destructuring: add `..` (for example
  `PgListenerEvent::Lagged { dropped, .. }`).
- **core**: `Bytes` inputs now bind real bytes (`BytesFilter`,
  `BytesFieldUpdate` and `Vec<u8>` in create inputs). **Data
  that 0.12.x wrote through these inputs is stored as base64 text or as a
  JSON integer array and needs a one-off repair**; see
  [Repairing `Bytes` data written by 0.12.x](#repairing-bytes-data-written-by-012x).
- **core**: `BytesFieldUpdate.set` / `BytesNullableFieldUpdate.set` are now
  `Option<Vec<u8>>`. Their JSON is still base64 but is now strictly
  validated as standard, padded base64 (0.12.x accepted any string).
  `BytesFilter` JSON is unchanged (array of numbers).
- **query**: `RowLock`, `LockStrength` and `LockWait` are `#[non_exhaustive]`:
  build locks with `RowLock::for_update()` and friends, and add a `_` arm
  when matching the enums.
- **query**: Postgres `FOR UPDATE OF` table names must be plain identifiers.
  They are validated and emitted unquoted, like `FROM`; schema-qualified
  names such as `public.jobs` are rejected with an invalid-input error.
- **query**: `RowLock::to_postgres_sql`, `to_mysql_sql`, `to_mssql_hint` and
  `to_sql` are removed (see Removed); use `SqlDialect::row_lock_sql`.
- **postgres**: `PoolConfig`, `PgConfig` and `PoolStatus` are
  `#[non_exhaustive]`, so they cannot be built with struct literals outside
  the crate. `PgConfig` has no `Default`: create it with
  `PgConfig::from_url` or `PgConfig::builder()` and assign fields
  afterwards. For `PoolConfig`, start from `PoolConfig::default()` and
  assign fields.
- **postgres**: the default `PoolConfig::max_lifetime` of 30 minutes is now
  enforced on every pool, including `PgPool::new` and `PgPoolBuilder` pools:
  connections older than that are replaced at checkout. To keep connections
  indefinitely, as 0.12.x did, set `max_lifetime = None` on a
  `PoolConfig::default()` and pass it to `PgPool::with_pool_config`.
  Retirement is jittered (see Added).
- **postgres**: `PoolConfig::idle_timeout` no longer feeds deadpool's recycle
  timeout (it was mis-wired to it). The Verified and Clean recycle checks
  used to be bounded by `idle_timeout` (10 minutes by default); they are now
  bounded by the new `PoolConfig::recycle_timeout` (default 5 s).
- **postgres**: `PoolConfig::idle_timeout` (default 10 minutes) is now
  enforced at checkout: a connection not handed out for longer than that is
  replaced instead of reused. deadpool records when a connection was last
  handed out, not when it was returned, so a connection *held* longer than
  `idle_timeout` is also replaced at its next checkout. Set it to `None` to
  keep the 0.12.x behaviour. `PgPoolBuilder::idle_timeout` takes
  `impl Into<Option<Duration>>` (`Duration` callers still compile).
- **postgres**: `From<PgRecycling>` for deadpool's `RecyclingMethod` is no
  longer public. `PgRecycling::Fast` stays the default; it leaks session
  state (`SET`, `SET ROLE`, `search_path`, tenant GUCs) to the next
  checkout, so use `Clean` (or `SET LOCAL`) with row-level security or
  per-tenant session settings.
- **postgres**: `PgPoolBuilder::max_lifetime` takes
  `impl Into<Option<Duration>>` (`Duration` callers still compile; pass
  `None` to disable).
- **postgres**: `PgListenerOptions::ping_interval` must be at least 100 ms
  (a Config error below that), `PgListenerEvent::Lagged` is
  `#[non_exhaustive]` (see the destructuring note above), and
  `PgListenerEvent` gains `ChannelsDropped` and `Disconnected { error }`
  (a `#[non_exhaustive]` variant).
- **postgres**: with `reconnect = false` the listener's terminal error is now
  `PgError::Postgres(e)` when the driver reported the cause (read
  `.code()`); it used to be a generic
  `PgError::Connection("listener connection closed: db error")`. Listener
  error messages now include the severity and SQLSTATE.
- **postgres**: `PgListener::recv` now returns `Reconnected` / `Lagged`
  after the notifications that were already queued when it first sees the
  event, instead of before them. A blocked `recv` still gets `Reconnected`
  at once.
- **postgres**: the listener runs `SET idle_session_timeout = 0` after every
  connect (one extra round trip) so a server-side idle-session timeout
  cannot close it; SQLSTATE 42704 (servers before 14) is ignored.
- **query**: `RetryConfig::delay_for_attempt` no longer truncates to whole
  milliseconds and no longer wraps or panics for huge attempt numbers.
- **query**: `QueryError` gained a private field (its SQLSTATE), so it can no
  longer be built with a struct literal, and exhaustive struct patterns
  (`let QueryError { code, message, context, source } = err`) no longer
  compile: add `..`. Use `QueryError::new` or one of the named
  constructors to build one. Its public fields are unchanged.
- **core**: `Vec<String>` (`String[]` fields, added in 0.12.6) now lowers to
  `FilterValue::Array` of strings instead of a `FilterValue::List`, like the
  other `Vec<T>` conversions. Postgres drivers bind it as `TEXT[]`; a
  hand-built `FilterValue::List` of strings is rejected again (use
  `FilterValue::Array`).

### Repairing `Bytes` data written by 0.12.x

0.12.x (and earlier releases with the same inputs, back to 0.10) could
store two wrong encodings in binary columns:

1. **Base64 text, from `BytesFieldUpdate.set` / `BytesNullableFieldUpdate.set`.**
   The value was bound as a string, so the column holds the ASCII text of
   the base64 encoding instead of the bytes. This affected `prax-postgres`,
   MySQL, SQLite and DuckDB, including MySQL and SQLite through `prax-sqlx`.
   MSSQL, and Postgres through `prax-sqlx`, rejected the write instead.
   `prax-cassandra` is very likely affected too (not verified live): its
   0.12.x update path sent the string's UTF-8 bytes untyped, which a `blob`
   column accepts. CQL has no base64 decoder, so repair from the
   application. `prax-scylladb` rejected the write (typed `text` vs `blob`),
   and MongoDB never executed these inputs.
   - Postgres:
     `UPDATE t SET col = decode(convert_from(col, 'UTF8'), 'base64') WHERE <scope>;`
   - MySQL:
     `UPDATE t SET col = FROM_BASE64(col) WHERE <scope> AND FROM_BASE64(col) IS NOT NULL;`
     (`FROM_BASE64` returns `NULL` for invalid input instead of failing,
     hence the guard).
   - DuckDB: `UPDATE t SET col = from_base64(decode(col)) WHERE <scope>;`
   - SQLite has no built-in base64 decoder. The affected values are stored
     as `text` (correct writes are `blob`): select them with
     `SELECT rowid, col FROM t WHERE typeof(col) = 'text' AND col NOT LIKE '[%' AND <scope>`
     and write the decoded bytes back from the application.
2. **JSON integer array, from a `Vec<u8>` field in a generated create input.**
   The bytes were lowered to a list of integers. MySQL, SQLite and DuckDB
   stored it as JSON text such as `[0,159,255]`. Postgres and MSSQL
   rejected the insert, and so did `prax-sqlx` on every database. These
   values start with `[`, which never occurs in base64. Find them with
   `WHERE col LIKE '[%'` (MySQL), `WHERE typeof(col) = 'text' AND col LIKE '[%'`
   (SQLite) or `WHERE try(decode(col)) LIKE '[%'` (DuckDB). Then repair
   them from the application: parse the array and write its numbers
   (0–255) back as bytes.

Safety:

- Run each repair once, in a transaction, before any 0.13 writer touches
  the column. A second run, or a run over values 0.13 wrote correctly,
  decodes again and corrupts them.
- Scope `<scope>` to rows written through these 0.12.x inputs, for example
  by primary-key or timestamp range. Raw bytes written correctly by other
  means (raw SQL, another application) that happen to be valid ASCII base64
  would be decoded as well (`abcd` becomes `0x69b71d`).
- An overly wide scope mostly fails safe: on Postgres and DuckDB a value
  that is not valid UTF-8 makes `convert_from` / `decode` raise, and text
  that is not valid base64 makes the decode raise, aborting the
  transaction. MySQL's guard skips text that is not valid base64.

### Added

- **postgres**: `PgListener` / `PgListenerBuilder` / `PgListenerOptions` /
  `PgListenerEvent` (`Notification`, `Disconnected { error }`,
  `Reconnected`, `Lagged { dropped }`, `ChannelsDropped { channels }`) /
  `PgNotification` (constructible with `PgNotification::new`, and the
  `#[non_exhaustive]` events with `PgListenerEvent::disconnected`, `lagged`
  and `channels_dropped`, for tests of code that consumes them). With
  `reconnect` enabled, a lost connection is reported at once as
  `Disconnected` (once per outage, also while reconnect attempts keep
  failing; not on drop), followed by `Reconnected` when it is
  re-established. Reconnects with exponential backoff and jitter. The
  backoff only starts over once a re-established connection has stayed up
  for a `ping_interval`. Each connection attempt, TLS and startup handshake
  included, is bounded by `PgConfig::connect_timeout` plus `ping_interval`
  (the driver applies `connect_timeout` to each resolved address, so one
  that times out leaves time for the next). Liveness uses TCP keepalive
  (`keepalive_idle` at least 1 s) plus a `SELECT 1` ping (bounded by
  `ping_interval`, max one day). Emits `Lagged` on buffer overflow.
  `Disconnected`, `Reconnected` and `Lagged` keep their place after the
  notifications already queued, and each wakes a blocked `recv()`
  (returned at once on an empty queue). `listen`/`unlisten` during backoff
  are recorded and applied on reconnect; `LISTEN`/`UNLISTEN` are bounded by
  `ping_interval`. Channels the server rejects by name on re-`LISTEN`
  (SQLSTATE class 22, 42602 or 42622) are dropped, logged at `error!` with
  the SQLSTATE, and reported as `ChannelsDropped` just before that
  reconnect's `Reconnected`; other errors fail the attempt, which is
  retried. `PgListenerOptions::max_reconnect_attempts` (default `None`,
  unlimited; `Some(0)` is rejected) makes the listener give up with the last
  attempt's error, and 3 consecutive attempts failing with SQLSTATE class 28
  (authentication) or `3D000` (missing database) are terminal regardless.
  The listener must connect to PostgreSQL directly, not through a
  transaction-mode pooler or RDS Proxy. Any role can `NOTIFY` any channel,
  so payloads are untrusted; see the Security section of the rustdoc.
- **postgres**: `PgConnection::notify` / `PgTransaction::notify` using
  `pg_notify($1, $2)`, with client-side validation (channel at most 63 bytes
  and no NUL; payload under 8000 bytes).
- **postgres**: `PgEngine::notify(channel, payload)`, with the same
  validation (an invalid-input `QueryError`). On the transaction-bound
  engine inside `PraxClient::<PgEngine>::transaction` (`tx.engine()`) the
  notification is delivered on commit and discarded on rollback.
- **core**: `FilterValue::Array`, `FilterValue::Bytes`, `FilterValue::list(..)`
  and `FilterValue::to_json_value()`. Postgres binds `Array` as a typed array
  parameter with per-element type checks (works with `= ANY($1)`). `prax-sqlx`
  binds `Array` on Postgres too, but string, empty and all-NULL arrays bind
  as `text[]`, so comparing with a non-text column needs a cast
  (`uuid_col = ANY($1::uuid[])`). `FilterValue`'s serde form is not
  type-preserving: `Bytes` serializes as base64 and does not deserialize,
  and arrays come back as `Json`.
- **query**: row locking via `.lock(RowLock)`, `.for_update()` and
  `.for_share()` on `find_many`/`find_first`/`find_unique`, plus
  `SqlDialect::row_lock_sql`. `.lock()` requires `E: SupportsRowLocks`
  (implemented for Postgres, MySQL, MSSQL and sqlx engines). Unsupported
  combinations error at exec time (MySQL: no `NoKeyUpdate`/`KeyShare`/`OF`;
  MSSQL: no `Share`+`SkipLocked`/`NoKeyUpdate`/`KeyShare`/`OF`); `build_sql`
  silently omits such a lock. Lock plus `distinct` is rejected; with
  `include` only the root query is locked; outside a transaction the lock
  is released at statement end.
- **postgres**: `PgRecycling { Fast (default), Verified, Clean }` via
  `PoolConfig::recycling` / `PgPoolBuilder::recycling`; `Clean` preserves
  prepared statements. `Fast` keeps session state across checkouts (see
  Breaking).
- **postgres**: `PoolConfig::recycle_timeout` / `PgPoolBuilder::recycle_timeout`
  (default 5 s; `None` disables) bounds the Verified and Clean checks.
  `max_lifetime` retirement is jittered by up to 10% per connection (stable
  for a connection's life) so a pool does not expire all at once.
- **query**: `try_build_sql(dialect)` on `find_many` / `find_first` /
  `find_unique`, returning `QueryResult<(String, Vec<FilterValue>)>`: it
  reports a rejected lock (or lock plus `distinct`) as an error where
  `build_sql` omits the lock. The `exec*` methods use it.
- **sqlx**: `PgHelpers::notify` validates its arguments client-side (channel
  non-empty, at most 63 bytes, no NUL; payload under 8000 bytes), so an
  overlong channel name is an error instead of being truncated by the
  server.
- **core**: `impl FromColumn for u8` (decodes via the `i32` getter: `INT4` on
  Postgres; `SMALLINT` unsupported).
- **query**: `Sql::build_for_dialect(&dyn SqlDialect)` renders a raw query's
  placeholders for a dialect (unless `with_db_type` chose one).
- **query**: `QueryError::sqlstate()` returns the server's SQLSTATE (for
  example `"55P03"` for a `NOWAIT` lock conflict) for errors from
  `prax-postgres` and from `prax-sqlx` on PostgreSQL; `None` otherwise.
  On `prax-postgres` this includes a connection the server refuses at pool
  checkout (for example `53300` too many connections, `28P01` wrong
  password, `3D000` missing database), which stays a connection error.
  `QueryError::with_sqlstate` sets it.
- **TimescaleDB schema + migrations** (`prax-schema`, `prax-migrate`, `prax-cli`) - `@@timescale.hypertable`, `@@timescale.columnstore`, `@@timescale.retention`, and `@@timescale.continuous`. Generated, introspected, and diffed DDL for TimescaleDB 2.18 or later; `prax db pull` emits the attributes.
  - Opt-in: `prax migrate` reads and diffs the database's TimescaleDB state only when the schema lists `timescaledb` in the datasource `extensions` or declares an `@@timescale.*` attribute. For other schemas the TimescaleDB behaviour is unchanged: hypertables created by hand are migrated as plain tables, as before. Once opted in, TimescaleDB 2.18 or later is required, and a hypertable modeled without `@@timescale.hypertable` is refused (converting back to a plain table is not supported).
  - Converting an existing table requires its primary key and every unique constraint or index to include the time column (TimescaleDB rule). Prax does not change the keys of an existing table, so such a conversion is refused at diff time with the manual steps.
  - Hypertables with an integer time dimension or a `*_created_before` policy, and continuous aggregates built on them or on a relation outside the introspected schema, are left unmanaged: never altered or dropped, and refused if declared with `@@timescale.*`. `db pull` renders such hypertables as plain models and reports them, and such aggregates, in a `// prax:` comment.
  - `prax db pull` adds `extensions = [timescaledb]` to the datasource when TimescaleDB 2.18 or later is installed, and reads the TimescaleDB catalog to render the attributes and continuous-aggregate views. If that read fails, or the installed TimescaleDB is older, it warns and pulls the tables and views without TimescaleDB attributes. A hypertable or aggregate whose names cannot be written as `.prax` identifiers, or an aggregate without a refresh policy or SQL definition, is reported in a `// prax:` comment instead.

### Changed

- **BREAKING**: `SchemaDiff` gains a public `timescale` field. It is not `#[non_exhaustive]`, so struct-literal construction without `..Default::default()` breaks.
- `prax migrate` now emits `CREATE EXTENSION IF NOT EXISTS` for each datasource `extensions = [...]` entry not installed in the database (installed extensions are read from `pg_extension`). It is create-only: removing an entry never drops the extension. Aliases such as `pgvector` are normalized.
- Generated migrations record changes skipped for lacking `--allow-destructive` as `-- SKIPPED (needs --allow-destructive): …` comment lines. `prax migrate dev` also prints them, with a count, when the migration has other statements.

### Fixed

- **query**: on MSSQL, `find_many` with `take`/`skip`, `find_unique` and
  `find_first` emitted `LIMIT`, which T-SQL rejects. Row limits now go
  through `SqlDialect::write_limit_offset`: `OFFSET m ROWS FETCH NEXT n ROWS
  ONLY` on MSSQL (with `ORDER BY (SELECT NULL)` when the query has no
  `ORDER BY`), `LIMIT n OFFSET m` elsewhere as before.

- **core**: `Bytes` update inputs stored base64 text, and `Vec<u8>` create
  inputs a JSON integer array, in binary columns (data corruption; see
  [Repairing `Bytes` data written by 0.12.x](#repairing-bytes-data-written-by-012x)).
- **query**: `Bytes` `@unique` lookups (`WhereUniqueInput`) compared against
  base64 text and never matched.
- **core**: `FieldValue::to_filter_value` maps `Bytes` and `Array` (it
  returned `None`).
- **postgres**: `PoolConfig::max_lifetime` was ignored; it is now enforced at
  checkout via a `pre_recycle` hook (see Breaking). `Duration::ZERO`
  replaces the connection on every checkout (effectively disables pooling).
- **sqlx**: `PgHelpers::notify` built SQL by string escaping; it now uses
  `pg_notify($1, $2)`.
- **sqlx**: `SqlxEngine`'s `QueryEngine` methods and its transaction
  `BEGIN` / `COMMIT` turned every driver error into a generic database
  error. They now use the same classification as `From<SqlxError>`
  (constraint violations by SQLSTATE, connection and pool errors), so
  errors through `PraxClient<SqlxEngine>` carry `sqlstate()` on PostgreSQL;
  their messages no longer start with `Database error:`. `query_one` still
  reports a missing row as `not_found` for the model.
- **query**: `PraxClient::query_raw` / `execute_raw` sent a raw `Sql`'s
  default Postgres `$N` placeholders to every engine, which MySQL rejects.
  They (and `RawQueryOperation` / `RawExecuteOperation`, the CLI-generated
  client and `MysqlRawEngine::raw_sql`) now render placeholders for the
  engine's dialect (`?` on MySQL, `?N` on SQLite, `@PN` on MSSQL, and `?`
  instead of `$N` on Cassandra and ScyllaDB, whose CQL dialect only takes
  `?`) unless the query set `Sql::with_db_type`, which wins. DuckDB keeps
  `$N`. `Sql::build()` output is unchanged, except that `with_db_type` now
  also applies to values bound before it.
- **derive**: `#[derive(Model)]` handles `u8` fields written as
  `core::primitive::u8`, `std::primitive::u8` or inside
  `Option<..>`/`std::option::Option<..>` in every filter operator.
- **postgres**: `PgConfig::from_url` used the user name, password and
  database name still percent-encoded (`p%40ss` was sent as the password);
  it now decodes them, as libpq does. A URL whose password contains an
  unencoded `/`, `?` or `#` was silently misparsed (`postgres://u:8/x@host/db`
  became host `u`, port 8, database `x@host/db`); such a URL, recognised by
  an `@` after the host (in the path, the fragment or a query key), is now
  rejected with a configuration error asking to percent-encode reserved
  characters in the password. Behaviour change: these malformed URLs, and a
  database name with a literal `@` (write `%40`), no longer parse.
- **postgres**: libpq-style `user=` / `password=` query parameters in a
  `PgConfig::from_url` URL were sent to the server as `-c user=…` /
  `-c password=…` startup options (and printed by `Debug`); they now set
  the user name and password, overriding the URL's user info, with libpq's
  percent-decoding (`+` stays a plus sign). `Debug` keeps redacting them.
- **derive**: `#[derive(Model)]` fields typed `std::option::Option<T>` or
  `core::option::Option<T>` are nullable like `Option<T>`: they get
  `is_null()` / `is_not_null()` and nullable where/create/update inputs
  (they were treated as required columns).
- **postgres**: listener `Reconnected` / `Lagged` events are ordered after
  the notifications queued before them; a stale liveness flag from the old
  connection no longer carries over a reconnect; a panic in the listener's
  supervisor task is reported as `PgError::Internal`.
- **postgres**: the `FilterValue::List` bind error now points to
  `Filter::In` or `FilterValue::Array` with `= ANY($1)`; `Array` string
  elements adapt to uuid, timestamp, date, time and enum element types.
- `prax migrate` no longer reports "No changes" when changes were skipped for lacking `--allow-destructive`; skipped changes are listed.
- `db pull` no longer emits field-level `@id` on members of a composite primary key (previously both `@id` and `@@id`, which failed validation).
- `db pull` now emits `@@map` whenever the model or view name differs from the table or view name, including case-only differences (previously the table `users` became `model Users` without `@@map`).

### Removed

- **sqlx**: `PgHelpers::listen` (`LISTEN` on a pooled connection never
  receives notifications). Use `sqlx::postgres::PgListener`, or
  `prax_postgres::PgListener` if you use `prax-postgres`.
- **query**: `RowLock::to_postgres_sql`, `to_mysql_sql`, `to_mssql_hint` and
  `to_sql`; use `SqlDialect::row_lock_sql`, which quotes identifiers and
  rejects unsupported combinations instead of silently degrading them.
- **duckdb**: `prax_duckdb::types::filter_value_to_json`; use
  `FilterValue::to_json_value()`.

### Security

- **postgres**: `Debug` output of `PgConfig`, `PgConfigBuilder` and
  `PgPoolBuilder` printed the database password: the `password` field, the
  password inside the URL, and a libpq-style `?password=` parameter (in
  the URL and in `options`). It is now shown as `REDACTED`; the rest of the
  URL and the other fields are unchanged. A URL whose unencoded password
  makes it parse oddly (for example `u:8/x@host`, read as port 8) has its
  whole user info redacted. `PgPool` now implements `Debug` too, showing
  the redacted config and the pool status.
- Database-sourced names in generated migration comments (`-- WARNING:`, `-- SKIPPED`) and in `db pull` `// prax:` comments are kept on one line, so a name containing a newline can no longer end the comment and inject SQL or schema text.

## [0.12.7] - 2026-11-13

### Fixed

- `prax generate` output is clippy-clean on clippy 1.99: the generated `PraxClient::query_raw`, `execute_raw` and `transaction` carry `#[allow(clippy::result_large_err)]`. They return `QueryResult` (a large `QueryError`) directly, so consumers that run `clippy -D warnings` over the generated tree failed. `QueryError` itself is unchanged.
- `prax-cli/tests/generate_compiles.rs` also runs `cargo clippy -- -D warnings` on the generated client (required on CI; the Test and Code Coverage jobs now install clippy).

## [0.12.6] - 2026-11-12

### Fixed

- **`String[]` scalar-list fields** (`prax-query`, `prax-postgres`, `prax-sqlx`, `prax-codegen`, `prax-cli`). A schema with a `String[]` field generated code that did not compile (E0277): nothing implemented `FromColumn` or `ToFilterValue` for `Vec<String>`.
  - `FromColumn` and `ToFilterValue` for `Vec<String>`, backed by a new `RowRef::get_string_array` hook. The hook has a default implementation that errors as unsupported, so other drivers are unaffected. `Option<Vec<String>>` works through the existing blanket impls.
  - `prax-postgres` and `prax-sqlx` (Postgres) decode `TEXT[]` / `VARCHAR[]` / `CHAR[]` / `NAME[]` columns, and bind a `FilterValue::List` made only of strings (or an empty list) as a text array. That's what `String[]` writes produce, and it also lets raw queries pass text-array parameters (`scopes && $1`). Lists of other element types are still rejected.
  - `prax_schema!` generates `<field>::set(...)` with the full field type for list fields (`Vec<String>`, `Option<Vec<String>>`). It used to take the element type, which did not match `SetParam` and failed to compile.
  - `prax generate` emits `Option<Vec<T>>` for optional list fields (`String[]?`). It used to emit `Option<T>`, dropping the list.
  - A new `prax-cli` integration test compiles a generated client for a schema with `String[]` fields against the workspace `prax-query`.
- SQLite introspection reports an `INTEGER PRIMARY KEY` (rowid alias) column as non-null. SQLite reports it as nullable unless `NOT NULL` is spelled out, so diffing `Int @id @auto` against the database proposed altering the key on every run (backport from `develop`).
- **build**: require `async-trait` 0.1.92 or later. 0.1.89 added `#[must_use]` to every `#[async_trait]` method, which clippy 1.99 reports as `double_must_use`.

### Security

- Updated `rustls` 0.23 (0.23.46), `rustls-webpki` 0.103 (0.103.17), `webpki-roots` 1.x (1.0.12), `tokio` (1.54.1), `ctutils`, `zstd` / `zstd-safe` / `zstd-sys` in `Cargo.lock` for RUSTSEC-2026-0346/0347/0348/0349, 0381, 0382, 0385, 0386, 0391, 0398, 0403 and 0410. `prax-cassandra` now depends on `webpki-roots` 1.x.
- `deny.toml` ignores, with resolution paths, the advisories that only a major upstream upgrade can fix: `rustls` 0.21 / `rustls-webpki` 0.101 / `webpki-roots` 0.25 (via mongodb 2.8), the `webpki-roots` 0.26 shim (via mysql_async), `zip` < 9 (build-dependency of libduckdb-sys), and bundled SQLite in `libsqlite3-sys` 0.30 (RUSTSEC-2026-0459, via rusqlite 0.32 and sqlx-sqlite 0.8; opt-in SQLite backends; fixed by the rusqlite/sqlx upgrade planned for 0.13).

## [0.12.5] - 2026-09-17

### Fixed

- **introspection**: MySQL `enum(...)` columns no longer vanish from
  `migrate dev`/`diff` — they are registered as enums instead of failing
  type resolution and being skipped.
- **introspection**: MySQL's implicit FK-backing indexes no longer churn a
  spurious `DROP INDEX` on every run, and real user-declared `@@index`es
  covering FK columns are no longer dropped — only indexes named after
  their FK constraint are filtered.
- **migrate**: introspected enums pin their real database type name with
  `@@map` (a Postgres enum `user_role` no longer generates DDL against a
  nonexistent `UserRole` type), and sanitized variant values are pinned
  with `@map` so the diff source matches what is stored.
- **schema**: `.prax` string literals support `\"` and `\\` escapes, and
  `db pull` writers escape instead of substituting characters, so enum
  values containing quotes round-trip losslessly. Files written before
  this change parse byte-identically.

## [0.12.4] - 2026-09-16

### Fixed

- **format**: `prax format` no longer drops `datasource url` / `extensions`
  (the parser matched the pest `datasource_value` wrapper instead of the
  wrapped value, so those arms never fired) and no longer rewrites
  field-level `@id` / `@unique` / `@map` / `@index` as `@@…` (the prefix is
  now positional: `@@` at block level, `@` at field level). Output is
  idempotent.
- **format**: per-file formatting no longer runs full validation, so files
  whose relations resolve only after a multi-file merge format cleanly
  (use `prax validate` to type-check). Malformed `url` / `extensions`
  shapes are now loud parse errors instead of silent drops.

### Security

- **schema**: extension `version` values are restricted to
  `[A-Za-z0-9._-]+` at parse time, since the value is interpolated into
  `VERSION '…'` migration SQL.

## [0.12.3] - 2026-09-15

### Fixed

- **migrate**: `migrate dev`/`diff` no longer emit spurious churn when the
  schema uses `@map`/`@@map` and native types over a snake_case database
  (any Prisma-style schema). Seven defects that made the introspected diff
  *source* disagree with an unchanged target are fixed: enum columns
  (reported as `USER-DEFINED`) skipped whole tables; `map_indexes` dropped
  real foreign-key-column indexes (Postgres does not auto-index FK columns);
  fields were keyed by field name rather than mapped column name; a model's
  foreign keys resolved against the target schema for both sides; `@db.Uuid`
  and other `@db.*` native types were ignored (parsed as the dotted
  attribute name `db.Uuid`); enum `@@map` and `CURRENT_TIMESTAMP`/`now()`
  defaults were not normalized; and indexes were matched by name rather than
  by shape (columns + uniqueness). An individual unmappable column
  (`tsvector`/`vector`) is now skipped instead of failing the whole table.
  Verified: after applying a generated migration against a 69-table
  snake_case database, a second `migrate dev` reports "No changes".


## [0.12.2] - 2026-09-14

### Added

- **cli**: `prax migrate dev` and `prax migrate diff` now generate true
  incremental migrations by introspecting the live database and diffing the
  desired schema against it, instead of emitting the entire schema as
  `CREATE TABLE IF NOT EXISTS`. Introspection covers PostgreSQL, MySQL,
  SQLite, and MSSQL (each behind its feature); a new `schema_from_db` mapper
  turns the introspection result into a schema AST so the differ compares
  against real structure — including databases migrated by a foreign runner
  with no prax history. Generation is additive-only by default (no `DROP`);
  `--allow-destructive` opts back in. When no database is reachable the CLI
  falls back to full-creation DDL, preserving the greenfield
  `init` → first `migrate dev` flow. Covers `ALTER … ADD COLUMN`, foreign
  keys, composite primary keys, and unique/named indexes.


## [0.12.1] - 2026-09-14

### Fixed

- **postgres**: recover in place from `0A000 "cached plan must not change
  result type"`. When DDL alters the result columns of a table referenced by
  a cached prepared statement (e.g. `ALTER TABLE … ADD COLUMN`), a long-lived
  pooled connection's next execute of that plan raised `0A000`, which the
  driver reported as a terminal generic `DatabaseError` — a hard failure that
  previously only a full process restart cleared. The non-transactional
  connection methods now detect this, evict the SQL from the statement cache,
  re-prepare it uncached (deadpool's `prepare_cached` would return the same
  invalidated statement), and re-execute once against the current schema.
  Detection reads the `DbError` message, since tokio-postgres renders a DB
  error's `Display` as just `"db error"`. In a transaction the error aborts
  the transaction, so it cannot be retried in place; there it is classified
  retryable (`SerializationFailure`) so a caller retrying the whole
  transaction recovers. Both paths are gated on the specific cached-plan
  message, so genuine `FEATURE_NOT_SUPPORTED` errors stay terminal.
- **query**: `HAVING` thresholds on count aggregates (`COUNT(*)`,
  `COUNT(col)`, `COUNT(DISTINCT col)`) now bind as integers. They were bound
  as `f64`, which Postgres rejected against the `BIGINT`/`Int8` count
  expression with "error serializing parameter" (`Int8` vs `f64`). `SUM`/
  `AVG`/`MIN`/`MAX` thresholds keep float binding.
- **postgres/sqlx**: map SQLSTATE `23514` (check-constraint violation) to a
  constraint-violation error rather than a generic database error.

### Changed

- **deps**: bump `lru` to 0.18 and `crossbeam-epoch` to 0.9.21, clearing
  RUSTSEC-2026-0253 (use-after-free in `LruCache::pop()`, which the new
  stale-plan recovery exercises) and RUSTSEC-2026-0204.

## [0.12.0] - 2026-08-22

### Breaking

- **workspace**: MSRV raised from 1.89 to 1.93.1, which is why this release is
  0.12.0 rather than the 0.11.2 it was prepared as. `postgres_rustls` 0.1.5
  raised its own `rust-version` to 1.93.1 in a patch release, and the `tls`
  feature pins it exactly, so cargo's resolver rejects the workspace under
  rustc 1.89. Raising the floor keeps the crate on a supported TLS stack; the
  alternative was freezing `postgres_rustls` at 0.1.4 (MSRV 1.86). The floor is
  1.93.1 and not 1.93 because cargo reads `1.93` as 1.93.0, which
  `postgres_rustls` still rejects.

  0.11.2 was tagged and merged but never published, so no released version ever
  carried the inconsistent `rust-version = "1.89"` against a `=0.1.5` pin.

### Added

- **postgres**: `sslrootcert` support, as a URL parameter
  (`?sslrootcert=/path/to/ca.pem`), a `PgConfig::ssl_root_cert` field and a
  `PgConfigBuilder::ssl_root_cert` setter. The certificates in the bundle
  *replace* the Mozilla root store rather than adding to it, matching libpq: a
  pool addresses one server, so "trust exactly this bundle" is the stricter and
  more predictable reading, and a mistyped path cannot silently fall back to
  public trust. `prax_postgres::tls::make_tls_connector_with_root_cert` exposes
  the same behaviour to downstream tooling; `make_tls_connector` is unchanged.

  This closes a gap that made some managed databases unreachable. Verification
  has always been against `webpki-roots`, so a server whose CA is deliberately
  not publicly trusted could not be verified at all — and with no
  encrypt-without-verify mode there was no working configuration. Amazon RDS is
  the common case: its `rds-ca-*` authorities are Amazon-operated and absent
  from the Mozilla store, so with `rds.force_ssl` enabled every `sslmode` value
  failed, the TLS-requiring ones on chain verification and the plaintext ones by
  server refusal.

  A bad bundle now fails when the pool is built, naming the file, rather than
  surfacing later as an opaque handshake error.

### Fixed

- `Cargo.lock` still pinned the workspace crates at 0.11.0 after the 0.11.1
  release bumped `Cargo.toml`.

## [0.11.1] - 2026-07-26

## [0.11.0] - 2026-07-24

This release is the result of a full-project conformance audit against the
documented contracts (README, rustdoc, CLAUDE.md conventions) followed by a
multi-dimensional code review. Roughly 230 audit findings and ~65 review
findings were reconciled. **It contains breaking changes and security fixes
— read the Breaking and Security sections before upgrading.**

### Breaking

- **MongoDB collection resolution uses `Model::TABLE_NAME`.** Collections were
  previously resolved by naively pluralizing the Rust type name
  (`Category` → `categorys`), ignoring `#[prax(table = "…")]`. Existing
  deployments whose collections were named by the old heuristic must rename
  collections or pin the table name.
- **MongoDB `filter_value_to_bson` no longer coerces 24-hex strings to
  `ObjectId`.** Coercion is now explicit via
  `filter_value_to_bson_with_object_id` (used by the engine for `_id` only).
- **prax-sqlx `with_transaction_{pg,mysql,sqlite}` signature changed.** The
  closure now receives `&mut sqlx::Transaction` and returns
  `BoxFuture<'c, SqlxResult<T>>`, enabling real commit-on-Ok/rollback-on-Err
  (the previous by-value closure could never commit). The `transaction`
  module itself is newly public (it was never wired into `lib.rs` before).
- **prax-migrate `SqlDialect` is no longer a unit struct** (carries a
  `SqlBackend`); `SqlBackend` is re-exported at the crate root.
- **prax-duckdb `DatabasePath::as_str` / `DuckDbConfig::path_str` return
  `&OsStr`** (non-UTF-8 paths no longer silently open a fresh `:memory:` DB).
  `ThreadMode` removed (was inert).
- **prax-codegen: legacy generated `Query`/`Actions` builders removed** from
  `prax_schema!` model modules (unfiltered `to_select_sql` was a footgun);
  generated view `Query` no longer accepts raw-string `where_conditions`;
  unknown `#[prax(...)]` attribute keys are now compile errors (typo'd keys
  like `unqiue` were silently ignored); `#[prax(schema = "…")]` and nested
  `include:` blocks are explicit "not yet supported" errors instead of
  silent no-ops.
- **`MongoEngine` no longer declares `SupportsNestedWrites`** (the capability
  could never succeed — nested writes reject the `NotSql` dialect).
- **Fake-success paths now fail loudly** (previously silent no-ops reporting
  success): `MigrationEngine::migrate/rollback` (never executed SQL but
  recorded applied/rolled-back; now `ExecutionUnavailable`), `dev()`/
  `rollback_with_event()` (`NotImplemented`), the Redis cache backend
  (constructs and errors with `CacheError::Backend` until a real client
  lands), CLI `migrate dev/deploy/reset/resolve/rollback/history`,
  `db push/execute` (now non-zero "not implemented"), and
  `ShadowDatabase`'s lifecycle.
- **Emitted SQL changed on many paths** (placeholder numbering fixes,
  dialect-correct identifier quoting, parameterized `HAVING`, `ESCAPE` on
  LIKE filters, MySQL `INSERT IGNORE`, `DISTINCT ON` gated per dialect).
  SQL snapshot tests will need updates.
- **prax-orm root features are real now.** `postgres`/`mysql`/`sqlite`/
  `mssql`/`mongodb`/`duckdb`/`scylladb`/`cassandra`/`sqlx`/`pgvector` map to
  optional dependencies with gated re-exports; the default build now
  actually compiles `prax-postgres` (and the rustls stack below).
- **`TlsConfig::default().verify_hostname` (prax-cassandra) is now `true`**
  (docs always claimed so; derived default was `false`).
- **Connect-time hard errors replace silent downgrades**: `ssl_enabled` on
  prax-scylladb without the `ssl` feature, TLS on prax-cassandra config
  (now supported — see Added), invalid keyspace identifiers, `min > max`
  pool constraints, and invalid savepoint names all error instead of
  proceeding insecurely.

### Security

- **Tenant middleware rewritten against a real SQL scanner.** The tenant
  value is validated per column type (UUID/`i64` parsed, strings restricted
  to `^[A-Za-z0-9_\-\:.@]+$`), the existing predicate is parenthesized
  (a `WHERE a OR b` can no longer bypass the tenant filter), clause
  placement handles `GROUP BY`/`HAVING`, unrecognized statement shapes
  (CTEs, comments, `MERGE`, `REPLACE`) are rejected, and INSERT/UPDATE/
  DELETE writes are validated against the tenant column. Task-local tenant
  resolution now takes precedence over the shared middleware slot.
- **TLS landed for Postgres**: `sslmode=require`/`verify-ca`/`verify-full`
  now establish rustls-encrypted connections verified against the Mozilla
  root store (new default `tls` feature on prax-postgres; `prefer` keeps
  tokio-postgres's plaintext fallback). Without the feature, TLS-requiring
  modes fail at pool build — never a silent downgrade. MySQL `SslMode`s are
  now wired to real `SslOpts` (`Required`/`VerifyCa`/`VerifyIdentity` were
  plaintext no-ops). ScyllaDB TLS via openssl behind the `ssl` feature.
  Cassandra TLS via cdrs-tokio `rust-tls` (CA cert, mTLS,
  `verify_hostname=false` is encrypt-only with a loud warning). The `prax
  db pull` introspector uses TLS for non-`disable` modes.
- **Cassandra SASL authentication works** (previously silently connected
  with no auth): async `SaslMechanism`s are bridged to cdrs-tokio via an
  eagerly-prepared authenticator (`PreparedSaslAuthenticatorProvider`).
- **Injection hardening across the workspace**: savepoint names validated
  (pg/mssql/duckdb), `sp_set_session_context` getter escaped, hybrid-search
  `language` whitelisted, pgvector index names validated/escaped, MongoDB
  filter parser rejects `$`-prefixed/dot field names and match-all
  accidents, LIKE patterns escape `%`/`_` with a dialect-aware `ESCAPE`
  clause, GUC `options` packing validates keys/values, seed/introspection/
  raw-builder identifiers escaped per dialect, `SET search_path` input
  validated.
- **`JwtClaimExtractor` renamed to `UnverifiedJwtClaimExtractor`** (with a
  deprecated alias): it decodes without verifying signatures and must sit
  behind a verifying middleware.

### Added

- **prax-postgres TLS** (above) with `SslMode::{Require, VerifyCa,
  VerifyFull}` and URL parsing.
- **Real transactions for prax-sqlx** (engine override with commit/
  rollback/nested-refusal/finalize-guard), `aggregate_query`, and
  type-dispatched row decoding (timestamps, UUID, JSON, numerics no longer
  decode to `Null`; nullable non-text fields decode correctly).
- **DuckDB transactions and aggregate queries** via the engine (was
  `SupportsNestedWrites` with non-atomic fall-through); pool acquire
  timeouts; panic-safe rollback guards on the sqlite/duckdb/mssql/postgres
  transaction paths.
- **Cursor-based pagination** in `find_many` (was stored but never emitted);
  `DISTINCT ON` gated on dialect support; `create_many` bulk insert is now
  linear-time; query-cache LRU actually tracks access.
- **Migration differ coverage**: enum variant diffs, index add/drop on
  existing models, default-value changes, vector column info, top-level
  `@@sql` view definitions, deterministic ordering; SQLite native
  `ADD`/`DROP COLUMN`; MySQL/MSSQL nullability/default alter support;
  per-backend generator routing via `SqlBackend`; introspection emits
  `@@index`, FK relations, `@map`, and views; drift detection compares
  indexes; `@@sql` names parse unquoted (parser fix).
- **SeaORM import**: `belongs_to` relations (list-form attributes),
  `has_many`/`has_one` back-relations, model naming from table names,
  `i64` → `BigInt`, dedicated error variant. **Prisma import**: composite
  `@@id`, `env("VAR")` → `url_env`, enum variant attributes, doc comments.
  **Diesel import**: custom types to sensible mappings, implicit `id` PKs,
  parent-PK-aware `joinable!` references.
- **`aggregate!`/`group_by!` support in schema-path (`prax_schema!`)
  codegen** (was derive-only); `#[prax(default = …)]` marks `CreateInput`
  fields optional; macro e2e tests for the aggregate chain.

### Fixed

- Placeholder off-by-one in nested writes, aggregates, group-bys, and
  legacy builders (emitted `$N` skipping a slot on Postgres; invalid on
  MySQL); identifiers now quoted through the dialect instead of PG-style
  everywhere.
- `PgEngine::query_one` zero-row → `NotFound` mapping was dead code
  (string-matched the wrong error text); SQLSTATE categorization now
  applies on the engine hot path; `Decimal` fields readable via `RowRef`.
- CQL `date` encode/decode used the wrong epoch (corrupt writes, failed
  reads for modern dates); Cassandra engine binds parameters (was sending
  placeholders with no values) and `count` returns the real count (was
  always `0`); ScyllaDB config options (consistency, timeouts, pool size)
  are applied; LWT `[applied]` checks fail loudly.
- MySQL `execute_update` WHERE-splitting broke on subqueries; raw-engine
  inserts fabricated result rows; SQLite pool honors `connection_timeout`;
  MySQL pool honors lifetime/idle/acquire timeouts.
- MySQL/MSSQL `alter_column` preserves `NOT NULL` on type-only changes;
  CQL alters emit reversible `down` statements with irreversibility
  warnings; expired resolutions no longer skip/baseline/force-apply;
  bootstrap V1→V2 event casing matches the V2 constraint.
- MSSQL RLS policies bind block predicates to functions built from their
  own `CHECK` expressions (was a silent RLS no-op); error classification
  uses structured error numbers.
- `db seed --reset` works for JSON/TOML seeds; `prax format` preserves the
  schema's actual provider; publish.sh no longer races crates.io's index
  within a tier (pgvector moved to Tier 3); CLI version/docs metadata
  corrected.

### Deprecated

- `ColumnType::format_value` (use `try_format_value`),
  `current_tenant_id_str`, `POSTGRES_INIT_SQL` (V1 migration schema).

### Deferred (loud failures, no silent pretending)

Migration SQL execution in `MigrationEngine`/`prax migrate` (needs an
executor), Redis cache backend, shadow databases, `prax db push`,
`prax db execute`, `generate --watch`, MongoDB introspection,
`#[prax(schema = "…")]`, nested `include:` filters, ScyllaDB
`application_name` (driver lacks the API), MySQL `connect_timeout`
(driver lacks the API), Cassandra per-query consistency/request timeouts
(driver lacks the API). Each errors or warns explicitly; follow
https://github.com/quinnjr/prax/issues for tracking.

## [0.10.0] - 2026-05-26

### Fixed

- **Postgres `String`↔non-TEXT column round-tripping.** `FilterValue::String`
  was bound straight through as a Rust `String`, which tokio-postgres rejects
  against `UUID`/`TIMESTAMPTZ`/`TIMESTAMP`/`DATE`/`TIME`/`ENUM` columns with
  `WrongType`. Binding now goes through a `PgString` `ToSql` shim that inspects
  the target column type and re-parses to the correct Rust type (e.g. `uuid::Uuid`,
  `chrono::DateTime<Utc>`). On the read side, `PgRow::get_string`/`get_string_opt`
  decode `UUID` and user-defined `ENUM` columns that codegen emits as `String`,
  and `PgRow::is_null` uses a type-agnostic null probe so `Option<T>` works on
  any column type, not just TEXT. Adds an `#[ignore]`/`PRAX_E2E`-gated
  `uuid_binding` regression test. (Recovered from the never-merged
  `fix/postgres-uuid-string-binding` branch; the placeholder commit it also
  carried is superseded by the `Filter::to_sql` fix below.)

- **`Filter::to_sql` emitted mis-numbered bind placeholders.** Every leaf
  arm advanced the parameter index with `param_idx += params.len()`, which
  accumulates as the shared `params` vector grows instead of stepping by
  one. Any filter binding more than one parameter produced non-sequential,
  out-of-range placeholders — e.g. `IN ($1, $3, $6)` for three values and
  `($1) AND ($3)` for two ANDed conditions — which fail at execution on
  Postgres/positional dialects (`there is no parameter $N`). Leaf arms now
  emit `param_idx + 1` (and `param_idx + i + 1` for `IN`/`NOT IN` lists),
  matching the contract the `ScalarSubquery` arm already documented. A
  related latent bug in the `And`/`Or` arms was also fixed: they forwarded
  `param_idx + params.len()` to children, which double-counts once the
  `And`/`Or` is itself nested (e.g. an `Or` inside an `And` emitted
  `("a" = $1 AND ("b" = $3 OR "c" = $4))` instead of `$2, $3`). They now
  forward `base + params.len()` where `base = param_idx - params.len()` is
  the original offset. Single-condition and single-level filters were
  unaffected, which is why existing unit tests (asserting only column
  quoting) and the feature-gated live DB tests never caught it. Added
  regression tests asserting exact sequential numbering across nested
  boolean groups, the `NotIn`/`Or`/`LIKE` arms, non-zero offsets, and the
  SQLite/MySQL dialects.

- **`prax_schema!` now compiles for schemas with relations.** The
  schema-path model generator nests each model's struct inside
  `pub mod <model>`, but its relation-referencing codegen emitted
  paths calibrated for the flat `#[derive(Model)]` layout, producing
  E0433 ("too many leading `super`") and a cascade (E0425/E0063/E0599/
  E0277) on any relation. Fixed: relation field types are qualified
  (`super::<target>::<Target>`), `FromRow` defaults relation fields,
  `IncludeParam` variants are unit and module-correct, per-relation
  field modules expose `include()` instead of invalid scalar
  `select()`/filters, and relations are excluded from the legacy
  `WhereParam`. This unblocks the macro DSL end-to-end against
  schema-defined models with relations (previously every macro-DSL
  e2e test had to fall back to derive-style models + `RecordingEngine`,
  and the workspace fixture schema was kept relation-free).
- **`prax_schema!` relation follow-up hardening.** Code-review fixes
  on top of the above: single relations now generate
  `Option<Box<Target>>` (was `Option<Target>`) so required relations
  default cleanly via `FromRow` and self-/mutually-recursive relations
  stay finitely sized (previously E0072/E0391); each schema-path model
  emits a `ModelRelationLoader<E>` impl so `.exec()` compiles (the bound
  is required unconditionally — without it the macro DSL could not
  execute at all), with includes erroring loudly until functional
  relation loading lands; relation field modules expose `fetch()`
  returning an `IncludeSpec` (aligning with the derive path) instead of
  an `include()` returning the divergent `IncludeParam`, and no longer
  emit misleading `COLUMN`/`IS_OPTIONAL`/`IS_LIST` consts; the
  `IncludeParam` default sentinel was renamed `__None` to avoid
  colliding with a relation field named `none`; and a self-relation
  whose field name collides with the model's own module name is now
  rejected with a clear diagnostic. New fixtures cover a multi-word
  model name (`BlogPost`) and a self-relation (`Category`).

### Added

- **Aggregate macros (phase 6).** Three new macros over the existing
  `AggregateOperation` / `GroupByOperation` runtime:
  - `count!` gains a `select:` block for Prisma-style per-column
    non-null counts (`count!(c.user, { select: { _all: true, email:
    true } })`). Without `select:`, behavior is unchanged (returns
    `i64`).
  - `aggregate!` — returns a per-model `<Model>AggregateResult` with
    `_sum` / `_avg` / `_min` / `_max` / `_count` substructs populated
    only when their `_<agg>:` block is supplied. Requires at least one
    aggregate block.
  - `group_by!` — `by:`, `where:`, the five aggregate blocks, and
    `having:`. Returns `Vec<<Model>GroupByResult>`.
- Per-model codegen surface: `<Model>{Count,Sum,Avg,Min,Max}Select`
  inputs, matching `*Result` outputs, `<Model>AggregateResult`,
  `<Model>GroupByResult`, `<Model>GroupByColumn` enum,
  `<Model>AggregateArgs`, `<Model>GroupByArgs`, plus `aggregate()` /
  `group_by_columns()` accessors and `with_aggregate_args` /
  `with_group_by_args` extension methods.
- `HavingCondition` gained `{count,sum,avg,min,max}_{gt,gte,lt,lte,eq,ne}`
  constructors (previously only a partial `count_*` set).
- Macro-time diagnostics: `_sum`/`_avg` on a non-numeric column,
  aggregate on a relation or another aggregate field, unknown column
  (did-you-mean), empty `by:`, unknown by-column, empty aggregate
  block, `aggregate!` with no aggregate blocks, unsupported `having`
  operator. Locked via trybuild fixtures.
- **Aggregate macro follow-ups.** `count!` / `aggregate!` `_count`
  blocks accept `{ col: { distinct: true } }` for `COUNT(DISTINCT col)`
  (new `prax_query::CountSelectMode` enum; `<Model>CountSelect` columns
  are `Option<CountSelectMode>`; `GroupByOperation` gains
  `count_column` / `count_distinct` builders). `group_by!` now supports
  `order_by: { _sum: { views: desc }, <by_col>: asc }`, ordering by
  aggregate SELECT-list aliases or group-by columns (removes the
  phase-6 deferral). New diagnostics (distinct on `_all`, distinct in a
  non-count block, order-by of an unselected aggregate, order-by of a
  non-`by:` bare column) locked via trybuild.

### Fixed

- `AggregateResult::from_row` now hydrates per-column non-null counts
  (`count_columns`) and distinct counts (`count_distinct`) from the
  `_count_<col>` / `_count_distinct_<col>` aliases that
  `AggregateField::alias` emits (previously dropped). New
  `count_of(col)` / `count_distinct_of(col)` accessors. `GroupByResult`
  grouped per-column counts hydrate via the same path.

### Known limitations

- The aggregate macros lower into per-model `AggregateArgs` /
  `GroupByArgs` structs emitted by the schema-path codegen
  (`prax_schema!`). The schema-path `relation_helpers` bug (documented
  since phase 5b) prevents exercising the macro DSL end-to-end against
  models defined in a workspace test crate, so the e2e and live-PG
  tests drive the runtime `AggregateOperation` / `GroupByOperation`
  directly. The macro front-end is covered by trybuild fixtures and
  codegen unit tests.
- The runtime `AggregateResult` now exposes per-column counts, but
  mapping them into the typed `<Model>CountSelectResult` struct is
  still gated on the schema-path `relation_helpers` fix.
- `having:` thresholds are inlined as numeric literals (SQL-safe — they
  are `f64`, never user strings), not bound parameters.
- MongoDB (`$group`) and CQL (`GROUP BY`) engines are out of scope —
  separate follow-ups.
- `_min`/`_max` against multiple columns in one call, and ordering a
  `group_by!` by a column that is neither in `by:` nor aggregated, are
  deferred follow-ups.

### Changed

- **`NestedWriteOp::Upsert` now emits a single statement on dialects
  that support it** (Postgres `ON CONFLICT (pk) DO UPDATE SET ...`,
  SQLite, DuckDB, MySQL `ON DUPLICATE KEY UPDATE ...`). Halves the
  round-trips for nested upserts on those engines. MSSQL and CQL keep
  the existing two-statement fallback since neither has a clean
  single-statement upsert (MSSQL would need `MERGE`, CQL is
  last-write-wins by default and doesn't surface ON CONFLICT).
  Behavior unchanged on the fallback path.
- `NestedWriteOp::ConnectOrCreate` continues to use the two-statement
  form regardless of dialect — its conflict-column extraction from
  arbitrary `where:` filters is more nuanced and deferred to a
  follow-up.

### Added

- **Computed and virtual fields (phase 5.5).** Three new schema-level
  field classes:
  - `@generated("expr") @stored|@virtual` — DB-side computed columns,
    with per-dialect DDL emit: `GENERATED ALWAYS AS (...) STORED|VIRTUAL`
    on Postgres / SQLite / DuckDB, `AS (...) [STORED|VIRTUAL]` on MySQL,
    `AS (...) [PERSISTED]` on MSSQL. CQL engines reject `@generated`
    at migrate time. New `SupportsGeneratedColumns` capability marker
    implemented by all five SQL generators. Postgres `@virtual` falls
    back to `STORED` with a warning (PG ≥ 17 native virtual columns are
    a deferred follow-up).
  - `@count(rel)` and `@sum`/`@avg`/`@min`/`@max(rel.field)` — relation
    aggregate virtuals. Result-struct types: Count → `i64`,
    Avg → `Option<f64>`, others → `Option<T>` matching the underlying
    column. WHERE / ORDER BY lower via the existing
    `Filter::ScalarSubquery` IR variant; SELECT lowers via a new
    `ScalarProjection` runtime type in `prax-query`. New
    `SupportsScalarSubqueryInSelect` capability marker — implemented by
    all five SQL engines plus the SQLx-routed engine, not by MongoDB or
    CQL engines.
  - `select: { _count: { rel: true } }` ad-hoc accessor — emits one
    `ScalarProjection` per listed relation with alias `_count_<rel>`.
    Compile-time error against models with zero outgoing to-many
    relations.
- Synthetic `<Model>Count` struct emitted for every model with one or
  more outgoing relations (`pub <rel>: Option<i64>` per relation).
- `Model` trait: defaulted associated constants `GENERATED_FIELDS` and
  `AGGREGATE_FIELDS` carrying per-model metadata for downstream consumers.
- `#[prax(generated = "expr", stored)]` / `#[prax(generated = "expr",
  r#virtual)]` and `#[prax(count(rel))]` / `#[prax(sum(rel.field))]`
  / `#[prax(avg/min/max(...))]` derive-attribute syntax mirroring the
  `.prax` directives.
- All `@generated` and aggregate fields are excluded from
  `<Model>CreateInput` and `<Model>UpdateInput`; included in
  `<Model>WhereInput`, `<Model>SelectInput`, `<Model>OrderByInput`.

### Known limitations

- Postgres rejects `@virtual` and emits `STORED` instead with a warning
  (PG ≥ 17 support deferred).
- The `_count` ad-hoc accessor only supports counts; sum/avg/min/max
  require a schema-level `@sum/@avg/...` attribute.
- The `_count` macro accessor and schema-level aggregate macro lowering
  target schema-defined (`.prax`) models. Derive-style models can
  declare aggregates and have them appear on the result struct, but
  must use the runtime `.with_scalar_projection(...)` builder API
  rather than the macro DSL.
- MongoDB engines fail to compile against scalar-projection operations
  until the `$lookup` follow-up ships.
- Aggregate fields filtered in `where:` support only comparison
  operators (`equals`, `not_equals`, `lt`, `lte`, `gt`, `gte`, `in`,
  `not_in`). String filter operators are rejected at compile time.
- `include: { _count: … }` is not wired; use `select: { _count: … }`.

- **Nested writes inside `update!` and `upsert!` macros.** `update!`'s
  `data:` block and `upsert!`'s `create:`/`update:` branches now accept
  the full Prisma nested-write operator set (`create`, `connect`,
  `disconnect`, `delete`, `delete_many`, `update`, `update_many`,
  `upsert`, `connect_or_create`, `set`).
- `UpdateOperation::with(NestedWriteOp)` and
  `UpsertOperation::with_create_nested(NestedWriteOp)` /
  `with_update_nested(NestedWriteOp)` runtime builders, gated on
  `SupportsNestedWrites`.
- `UpsertOperation` dispatches nested ops by branch: `update_nested`
  fires when the existing-row UPDATE matched; `create_nested` fires
  when the row was newly inserted. The slow path runs a two-statement
  engine-agnostic upsert (UPDATE, then INSERT if zero rows affected),
  re-fetching the post-update row via SELECT so the caller still sees
  the merged columns.

### Known limitations

- Nested writes inside `update!` / `upsert!` currently require the
  `where:` clause to equal-match the primary-key column. Non-PK unique
  columns (e.g. `where: { email: "..." }`) error with a clear
  diagnostic. Lifting this restriction is a separate follow-up — it
  needs a SELECT-then-update pattern to capture the row's PK.

- **Nested `set:` full-relation replacement inside `create!`'s `data:`
  (phase 5e).** New `NestedWriteOp::Set` variant with two-statement
  engine-agnostic executor: disconnect (`UPDATE child SET fk = NULL
  WHERE fk = $parent AND pk NOT IN (...)`) followed by connect
  (`UPDATE child SET fk = $parent WHERE pk IN (...)`). Empty
  `set: []` special-cases to a plain disconnect-all (no invalid
  `NOT IN ()` clause). Pre-existing FK values on listed rows are
  overwritten — `set:` claims rows for this parent regardless of prior
  ownership, matching Prisma's relation-replacement semantics.

### Changed

- **The nested-write operator surface inside `create!`'s `data:` is
  now complete.** Every Prisma-style operator ships: `create`,
  `connect`, `disconnect`, `delete`, `delete_many`, `update`,
  `update_many`, `upsert`, `connect_or_create`, `set`. Single-statement
  vendor-specific upsert/connect_or_create (Postgres `ON CONFLICT`,
  MySQL `ON DUPLICATE KEY`, MSSQL `MERGE`) remains a separate
  optimization phase. The unknown-operator did-you-mean candidate list
  grows to include `set`. The `nested_set_phase_5e` trybuild fixture is
  removed — the operator it tested now ships.

- **Nested `connect_or_create` inside `create!`'s `data:` (phase 5d).**
  New `NestedWriteOp::ConnectOrCreate` variant with two-statement
  engine-agnostic executor: `UPDATE child SET fk WHERE <filter>`
  (connect path); if zero affected rows, `INSERT INTO child (... + fk)
  VALUES (...)` (create path). Behaves correctly even when the where
  matches multiple rows — every match gets its FK pointed at the
  parent. Defensively rejects an empty (`Filter::None`) where to avoid
  the UPDATE matching every row in the child table. Single-statement
  vendor-specific upsert (Postgres `ON CONFLICT`, MySQL
  `ON DUPLICATE KEY`, MSSQL `MERGE`) remains a separate optimization
  phase.
- **Nested `update` / `update_many` / `upsert` inside `create!`'s
  `data:` (phase 5c-mutations).** Three new `NestedWriteOp` variants
  with executors. Update + UpdateMany emit standard `UPDATE SET ...
  WHERE ...` with `WriteOp` fragments (`set`, `increment`, `decrement`,
  `multiply`, `divide`, `unset` are all supported). Upsert uses a
  two-statement engine-agnostic path: UPDATE first, INSERT (with FK
  spliced in) when affected_rows == 0. Single-statement upsert via
  vendor-specific syntax (Postgres `ON CONFLICT` etc.) ships alongside
  `connect_or_create` in phase 5d.
- **Nested `disconnect` / `delete` / `delete_many` inside `create!`'s
  `data:` (phase 5c).** Three new `NestedWriteOp` variants —
  `Disconnect` (`UPDATE child SET fk = NULL WHERE pk = $1`), `Delete`
  (`DELETE FROM child WHERE pk = $1`), and `DeleteMany`
  (`DELETE FROM child WHERE fk = $parent_pk AND <filter>`). DeleteMany's
  AND-with-parent-FK clause is a safety bound enforced at SQL emit time
  — user filters cannot remove rows belonging to other parents. The
  `Delete` variant returns `QueryError::not_found` when affected_rows
  != 1, matching the Connect-batch affected-rows contract.

### Changed

- Inside `create!`'s `data:` block, only `set:` (phase 5e) remains a
  deferred nested operator. The unknown-operator did-you-mean
  candidate list grows to include `connect_or_create`.
- The `nested_connect_or_create_phase_5d` trybuild fixture is removed
  — the operator it tested now ships.
- The phase-5c deferral arm for mutation operators is gone; `update`,
  `update_many`, `upsert` are now first-class. Only `set:` (phase 5e)
  and `connect_or_create` (phase 5d) remain deferred. The
  unknown-operator did-you-mean candidate list grows to include
  `update`, `update_many`, `upsert`.
- The `nested_unknown_op_phase_5c` trybuild fixture is removed — the
  operator it tested (`update:`) now ships.
- The phase-5b "phase 5c deferral" arm narrows to mutation operators
  only: `update`, `update_many`, `upsert` now hit a renamed
  `phase_5c_mutations_deferral` with clearer wording. `set:` gets its
  own `phase_5e_deferral` pointing at `disconnect`/`delete` as
  available alternatives. The unknown-operator did-you-mean candidate
  list grows to include `disconnect`, `delete`, `delete_many`.

- **Nested create/connect inside `create!` (phase 5b).** The `data:`
  block of `prax::create!` now accepts relation keys with
  `{ create: [...], connect: [...] }`, building a single transaction
  that inserts the parent row, inserts the nested children with the
  parent's returned PK spliced into their FK column, and updates the
  FK of any existing child rows targeted by `connect`. The lowering
  recognises `create:` and `connect:` operators; everything else
  (`update`/`upsert`/`delete`/`delete_many`/`disconnect`/`set`)
  returns a "phase 5c" deferral diagnostic, and `connect_or_create`
  returns "phase 5d". Unknown operators get a did-you-mean against
  `[create, connect]`.
- **`NestedWriteOp::Connect` executor is now functional.** Extended
  the variant with `target_table`, `foreign_key`, and `target_pk`
  metadata so the executor can emit
  `UPDATE <target_table> SET <fk> = $1 WHERE <target_pk> = $2`.
  Identifier components flow from codegen-emitted `&'static str`
  constants on the per-relation `RelationMeta` / `Model` types;
  only the PK values are parameterized. The codegen-emitted
  `<relation>::connect()` helper fills the new fields from the target
  model's `TABLE_NAME` / `PRIMARY_KEY[0]` constants.
- **`CreateOperation::with(...)` is type-gated on
  `SupportsNestedWrites`.** SQL engines and MongoDB already impl the
  marker trait; CQL engines (ScyllaDB, Cassandra) intentionally do
  not, so nested writes against CQL fail to compile with the
  `#[diagnostic::on_unimplemented]` message on the trait.

### Deferred to phase 5c+

- `update`, `update_many`, `upsert`, `delete`, `delete_many`,
  `disconnect`, `set` operators inside relation blocks — phase 5c.
- `connect_or_create` (engine-specific lowerings) — phase 5d.
- Diff-based full-relation replacement via `set:` — phase 5e.
- Nested writes inside `update!` / `upsert!` `data:` blocks — phase 5c.
- Typed `<RelatedModel>CreateWithout<Owner>Input` /
  `<Model><Relation>CreateNestedInput` wrapper structs — phase 5b
  lowers the DSL inline; the typed wrappers land in phase 5c
  alongside the update/upsert nested-write surface if still useful.

- **Flat write macros (phase 5a).** Five new schema-aware proc-macros
  that lower a Prisma-style brace-block DSL into chained
  `with_*_input(...)` calls on the existing write operations:
  `prax::create!`, `prax::update!`, `prax::upsert!`,
  `prax::create_many!`, `prax::update_many!`. Each accepts a `data:`
  block of scalar fields and supports atomic update operators on the
  update path (`{ increment: N }`, `{ decrement: N }`, `{ multiply: N }`,
  `{ divide: N }`, `{ set: V }`, `{ unset: true }`). `create!` /
  `update!` / `upsert!` also accept `include` xor `select` for the
  return shape, matching the read-macro contract.
- **Runtime builder methods**: `with_create_input` on `CreateOperation`
  and `UpsertOperation`; `with_create_inputs` on `CreateManyOperation`;
  `with_update_input` on `UpdateOperation`, `UpdateManyOperation`, and
  `UpsertOperation`. New `prax_query::inputs::WriteOp` enum carries
  `Set` / `Increment` / `Decrement` / `Multiply` / `Divide` / `Unset`
  variants; the SQL emitter renders the arithmetic variants as
  `col = col <op> $n` and `Unset` as `col = NULL`. New `CreatePayload`
  and `UpdatePayload` type aliases pin the `Data` associated type for
  the codegen-emitted `<Model>CreateInput` / `<Model>UpdateInput`
  trait impls.
- **Accessor methods**: `create_many` / `update_many` on the
  `ModelAccessor` trait return fresh batch-write operations from a
  clone of the engine. Codegen-emitted `Client<E>` accessors already
  expose these methods directly.
- **Codegen**: `<Model>CreateInput` / `<Model>UpdateInput` now ship
  with `impl CreateInput` / `impl UpdateInput` trait impls that lower
  the struct to the matching runtime payload. Optional fields
  (`Option<T>` slots) are skipped when unset; required scalars always
  emit a row in the payload. Update wrappers (`IntFieldUpdate`,
  `StringNullableFieldUpdate`, etc.) project each set field to the
  matching `WriteOp` variant.

### Deferred to phase 5b

- Relation operators inside `data:` blocks (nested writes:
  `create` / `connect` / `disconnect` / `set` / `update` /
  `update_many` / `upsert` / `delete` / `delete_many` /
  `connect_or_create`). Codegen emits a clear "phase 5b" diagnostic
  pointing at the relation key with the deferred operator list.
- `NestedWritePlan` IR + executor in `prax-query`.
- `SupportsNestedWrites` per-engine declarations and CQL
  capability-gap diagnostics.
- `set: [...]` full-relation-replacement semantics.
- Generated `<Model><Relation>CreateNestedInput` /
  `<Model><Relation>UpdateNestedInput` and `WithoutXxx` variants.

- **Shape macros (phase 4).** Five new schema-aware proc-macros
  that return the corresponding phase-2 typed input struct **as a
  value**: `prax::r#where!`, `prax::include!`, `prax::select!`,
  `prax::order_by!`, `prax::cursor!`. Each takes `(Model, { ... })`
  (or `[ ... ]` for `order_by!`'s multi-key form) and emits a
  reusable filter / include / select / order / cursor value that
  composes with the phase-3 read macros via `..spread` inside the
  DSL block or via the builder methods (`with_where_input`,
  `with_include_input`, `with_select_input`, `order_by`). The
  shape macros inherit the full phase-3 DSL surface — spread,
  conditional, bare-ident enum resolution, "did you mean"
  suggestions, schema-aware validation. `r#where` is exported as
  a raw identifier because `where` is a Rust keyword; callers
  invoke it as `prax::r#where!(...)`.
- **Read-operation macros (phase 3).** Six new schema-aware
  proc-macros expand a Prisma-style brace-block DSL into chained
  `with_*_input(...)` calls on the existing fluent-builder
  operations: `prax::find_unique!`, `prax::find_first!`,
  `prax::find_many!`, `prax::count!`, `prax::delete!`,
  `prax::delete_many!`. The DSL grammar supports nested scalar
  filters, logical `and` / `or` / `not`, relation operators (`some`
  / `every` / `none` / `is` / `is_not` / `is_null`), `..spread`
  and `..move spread` for struct-update composition, `#[if(cond)]`
  / `#[else_if]` / `#[else]` conditional fields, bare-ident enum
  resolution, and `@(expr)` Rust-expression escapes. Unknown
  fields produce a "did you mean" diagnostic computed via
  Jaro-Winkler against the actual model. Schema discovery walks
  up from `CARGO_MANIFEST_DIR` looking for `prax.toml`, with a
  `PRAX_SCHEMA` env override; parsed schemas are cached per
  process so repeat macro invocations within a single crate
  compile in microseconds.
- **Typed input codegen (phase 2).** `#[derive(Model)]` and the
  `prax_schema!` macro now emit seven new types per model:
  `<Model>WhereInput`, `<Model>WhereUniqueInput`, `<Model>Include`,
  `<Model>Select`, `<Model>OrderBy`, `<Model>CreateInput`, and
  `<Model>UpdateInput`. Each implements the corresponding trait from
  `prax_query::inputs` (where applicable) and lowers to the existing
  runtime IR. Per-relation `<Model><Relation>FilterMeta` marker
  structs are emitted alongside, supplying the table/column constants
  for EXISTS / NOT EXISTS subquery lowering.
- **Engine capability declarations.** Six SQL/NoSQL engine crates
  (`prax-postgres`, `prax-mysql`, `prax-sqlite`, `prax-mssql`,
  `prax-duckdb`, `prax-mongodb`) declare which
  `prax_query::capabilities::Supports*` marker traits they
  implement. CQL engines (`prax-scylladb`, `prax-cassandra`)
  intentionally implement none; trybuild compile-fail tests pin the
  gap so a future regression is caught at test time.
- **`#[prax(relation(child_table = "..."))]` override** on the derive
  macro, required when a relation target uses `#[prax(table = "...")]`
  to remap the SQL table name.
- **Schema-attribute identifier validation.** `@map` / `@@map` values
  are now validated as ASCII-safe SQL identifiers
  (`[A-Za-z0-9_.]`) at schema-validation time, per the
  `.cursor/rules/sql-safety.mdc` trust-boundary contract.
- **Multi-file schemas.** Point `[schema].path` in `prax.toml` at a directory
  instead of a single file and prax recursively loads every `*.prax` under
  it, merging them into one cohesive schema. Discovery is sorted
  lexicographically by relative path for deterministic codegen output; hidden
  entries, symlinks, and `target/` directories are skipped. The new
  `prax_schema::load(path)` entry point auto-detects file vs. directory and
  returns `LoadedSchema { schema, sources }` (or `LoadError { error, sources }`
  on failure, with the partial source map preserved). Wired through
  `prax generate`, `prax validate`, `prax migrate`, `prax db`, `prax format`
  (per-file walk) and `prax-codegen`'s schema reader, so the `prax::client!`
  macro also picks up directory inputs.
- **Cross-file collision detection.** `Schema::try_merge` reports every
  duplicate model/enum/type/view/serverGroup/policy/generator/raw_sql plus
  multiple-datasource as a `SchemaError::DuplicateAcrossFiles` /
  `MultipleDatasource` with both `SourceLoc`s, collected without
  short-circuiting so users see every conflict in one run.
- **`SchemaError::ParseInFile` and `EmptySchemaDirectory`** variants for
  multi-file diagnostics. Every top-level AST item gains an additive
  `source_id: Option<SourceId>` so the renderer can resolve errors back to
  file paths.
- **Multi-file Prisma import.** `prax import --from prisma --input <dir>`
  now mirrors Prisma's `prismaSchemaFolder` layouts into a Prax directory
  tree: each `.prisma` becomes a `.prax` at the matching relative path, the
  merged AST resolves cross-file relations cleanly, and duplicate models /
  multiple datasource blocks across files are hard errors. Default output
  directory is `./prax/schema`; `--force` is required to overwrite an
  existing non-empty output directory. Single-file `prax import` behavior
  is unchanged.

### Changed

- `prax_query::base64` re-export so generated code emitted by
  `prax-codegen` for `Bytes`-typed `@unique` columns resolves
  without requiring downstream users to add `base64` to their own
  `Cargo.toml`.
- **Nested-create error diagnostics are now batch-level.** With the
  multi-VALUES INSERT batching for `NestedWriteOp::Create`, a failing
  child row surfaces as a single error for the whole batch rather than
  pointing at the specific offending row. A failing batch still rolls
  back the parent transaction; only the per-row attribution is lost.

### Deprecated

- `Schema::merge` (silent overwrite). Use `Schema::try_merge` for
  collision-aware merging. The old method stays one release for compatibility.

## [0.9.7] - 2026-05-01

### Changed

- **`prax-cli generate` — emit prettyplease-formatted Rust.** Every
  `.rs` the generator writes now round-trips through
  `syn::parse_file` → `prettyplease::unparse`, so consumer repos can
  run `cargo fmt --check` in CI without excluding the generated
  tree via `rustfmt.toml`. `prettyplease` (the same library rustc's
  codegen uses) produces byte-identical output across rustfmt
  versions — exactly the determinism codegen needs.

### Fixed

- **`prax-cli` tests no longer hard-code a workspace version.**
  `test_version_command` and `test_global_options` used to pin
  `"0.9.0"` and went red on every workspace bump. They now read
  `env!("CARGO_PKG_VERSION")` so the assertion always reflects
  the version the CLI actually reports.

## [0.9.6] - 2026-04-30

### Fixed

- **`prax-cli generate` — lint-clean generated code.** The generator
  emits a superset of each schema's shape — every consumer only
  touches a fraction of the per-model accessors. Added a module-level
  `#![allow(...)]` preamble on the generated `mod.rs` covering the
  four lint categories the current codegen consistently trips
  (`dead_code`, `clippy::derivable_impls`, `clippy::needless_update`,
  `clippy::too_many_arguments`) so consumers running
  `cargo clippy -- -D warnings` don't drown in noise from code they
  never call.

## [0.9.5] - 2026-04-30

### Added

- **`prax-cli generate` — emit `transaction()` on the generated
  `PraxClient<E>`.** Mirrors `prax_orm::PraxClient::transaction(|tx|
  async { ... })`: commits on `Ok`, rolls back on `Err`, dispatches
  through `QueryEngine::transaction`. Services ported from raw
  tokio-postgres that did `BEGIN ... SELECT ... FOR UPDATE ...
  UPDATE ... COMMIT` against the schema-generated client had no way
  to express the transactional scope before.
- **`prax-cli generate` — emit `impl ModelRelationLoader<E>` on every
  schema-generated model.** `FindManyOperation::exec` /
  `FindUniqueOperation::exec_optional` / `FindFirstOperation` each
  require `M: ModelRelationLoader<E>`, so every schema-generated
  model failed the bound without this. Shipping an always-errors
  impl keeps the uniform requirement satisfied while leaving real
  relation loading on the schema-gen path for a follow-up.

### Motivation

Surfaced by the LX-33 port of `services/core` in
lexmata-admin-backend: `Inspectable::inspect` needs
`find_unique().exec_optional()` (pulls in `ModelRelationLoader`);
`Configurable::set` needs `transaction()` for the
`SELECT … FOR UPDATE` + `UPDATE` sequence on `users.page_credits`.
Both now compile end to end on the schema-generated client.

## [0.9.4] - 2026-04-30

### Added

- **`prax-cli generate` — emit `query_raw` / `execute_raw` / `engine()`
  on the generated `PraxClient<E>`.** The schema-generated top-level
  client previously exposed only per-model accessors, so consumers that
  needed to reach beyond the fluent builder (JOINs, subqueries, CTEs,
  multi-table aggregates, pgvector operators, window functions, vendor
  extensions) had to reach around the generated client entirely. The
  derive-path `prax_orm::PraxClient` already had these three methods;
  now the generated version matches. `query_raw<T>` routes rows
  through the same `FromRow` bridge the per-model `find_many` uses so
  raw queries still return typed records.

### Motivation

Surfaced porting lexmata-admin-backend's user_view service under
LX-33: queries like "user profile with firm summary + aggregate
document/demand-letter counts per case" use JOINs and subqueries
the fluent builder doesn't model, and the generated client was a
dead end. With this release they compile through
`client.query_raw::<Case>(Sql::new("SELECT …"))` — the same shape
the derive-path client already supported.

## [0.9.3] - 2026-04-30

### Added

- **`prax-query` — blanket `FromColumn` / `ToFilterValue` for
  `Option<T>`.** Every `T: FromColumn` now satisfies
  `Option<T>: FromColumn` via a single blanket impl that probes
  nullability with the new `RowRef::is_null` method. Unblocks
  schema-generated clients from hitting the orphan rule when a
  Prisma column is an `Enum?`: `Option<MyEnum>: FromColumn` now
  works out of the box without the consumer crate having to write
  its own (which orphan rules would reject). Replaced the dozen
  concrete `Option<primitive>` impls — behavior-preserving since
  every driver backend either honored the existing `_opt` path or
  falls back to the new `is_null` + inner decode.
- **`prax-query` — `FromColumn` / `ToFilterValue` for `Vec<f32>`.**
  Pgvector-typed columns in the schema emit `Vec<f32>` on the
  generated struct; those now decode via `RowRef::get_vector` (new
  base method, drivers implement) and encode as
  `FilterValue::List(Float, Float, …)`.
- **`prax-cli generate` — enum round-trip impls.** Every enum
  emitted by `prax generate` now carries `FromStr`, `FromColumn`,
  and `ToFilterValue` impls alongside the existing `Display` /
  `Default`. Schema-generated structs with enum fields
  now compile without needing handwritten decoder code per enum.

### Fixed

- **`prax-cli generate` — escape Rust reserved keywords.** Columns
  named `type`, `match`, `use`, `loop`, `move`, etc. (common —
  `documents.type`, `notifications.type`, `email_verification.type`
  all exist in Prisma schemas) were emitted as plain field
  identifiers, producing output that fails to parse with
  `expected identifier, found keyword \`type\``. Snake-cased field
  names whose result is a Rust keyword are now prefixed with `r#`.
  The four keywords Rust refuses as raw identifiers (`crate`,
  `self`, `Self`, `super`) stay un-escaped — a column literally
  named `self` still fails to compile, which is correct behavior.
  SQL column-name strings (serde rename values,
  `FromColumn::from_column(row, "col")` literals) use plain
  snake_case because they're opaque text, not identifiers.
- **`prax-cli generate` — qualify `VectorFilter` path; replace
  unshipped filter types with `ScalarFilter<T>`.** The bare
  `VectorFilter` reference only compiled if the consumer's
  `filters.rs` happened to have the right import, and
  `SparseVectorFilter` / `BitFilter` were invented names that don't
  exist anywhere in `prax-pgvector`. Fully qualified the vector
  filter as `prax_pgvector::filter::VectorFilter`, and swapped
  sparse + bit to `ScalarFilter<Vec<(u32, f32)>>` /
  `ScalarFilter<Vec<u8>>` until dedicated filters ship.

### Motivation

Ports the `prax generate` runtime-client output from "compiles on
toy examples" to "compiles on real Prisma schemas." Surfaced by the
LX-33 migration of lexmata-admin-backend's 71-model shared schema
(33 enums, 1149 fields, pgvector + nullable-enum + reserved-keyword
columns all represented). Every fix is covered by a regression test.

## [0.9.2] - 2026-04-30

### Fixed

- **`prax-codegen` — `snake_ident` escapes Rust reserved keywords.**
  Columns named `type`, `match`, `use`, `loop`, `move`, `where`, and
  similar (common in Prisma schemas) previously emitted verbatim as
  field and variable identifiers, producing output that fails to parse
  with `expected identifier, found keyword \`type\``. `snake_ident`
  now prefixes matches with `r#` so `pub r#type: …` round-trips
  through `rustc`. Four keywords Rust forbids as raw identifiers
  (`crate`, `self`, `Self`, `super`) are intentionally not escaped;
  a column literally named `self` would still fail to compile, which
  is the correct behavior (the schema should be fixed).
- **`prax-cli generate` — qualify `VectorFilter` path and drop
  references to unshipped filter types.** `field_to_filter_type`
  emitted bare `"VectorFilter"` (only compiled if the consumer's
  `filters.rs` happened to have the right import) and referenced
  `SparseVectorFilter` / `BitFilter` types that do not exist in
  `prax-pgvector`. Fully qualified the vector filter path as
  `prax_pgvector::filter::VectorFilter`, and fell back to
  `ScalarFilter<Vec<(u32, f32)>>` / `ScalarFilter<Vec<u8>>` for
  sparse and bit vectors until dedicated filter types ship.

Both fixes surfaced porting lexmata-admin-backend's 71-model shared
schema to the generated Prax client under LX-33. Each is covered by
regression tests.

## [0.9.1] - 2026-04-30

Forward-ports three correctness fixes that shipped in 0.8.2 on the
`release/0.8.1` branch but never landed on `develop` before 0.9.0
cut. All three were required to import the Lexmata application schema
(71 models, 33 enums) round-trippably through `prax import --from
prisma`; each is covered by a regression test.

### Fixed

- **`prax-import` (Prisma) — `@default` value round-trip.** String
  literal defaults no longer double-quote
  (`@default("standard")` ↛ `@default(""standard"")`); bare-identifier
  defaults on enum-typed fields map to `AttributeValue::Ident`
  rather than `AttributeValue::String` so the emitter doesn't
  render them as quoted strings; `dbgenerated("…")` arguments unwrap
  their Prisma source quotes uniformly.
- **`prax-import` (Prisma) — pgvector `Unsupported(…)`.** Prisma's
  `Unsupported("vector(N)")` / `halfvec(N)` / `sparsevec(N)` / `bit(N)`
  escape hatch now maps to the matching `ScalarType::Vector(…)` /
  `HalfVector(…)` / `SparseVector(…)` / `Bit(…)` variants. The CLI
  emitter prints the dimension via the `@dim(N)` attribute that the
  schema parser already accepts.
- **`prax validate` — diagnostic rendering.** Schema errors now render
  via `miette::Report` with the source attached, so the
  `prax::schema::invalid_field` / `unknown_type` / etc. diagnostic
  text and location are visible. Previously every parse or validation
  failure surfaced as a bare "syntax error in schema" string, hiding
  the actionable detail.
- **`prax-schema` validator — `Json` default values.** Accept
  `String`, `Array`, `Boolean`, `Int`, and `Float` payloads as the
  `@default` of a `Json`-typed field. Prisma encodes JSON defaults as
  quoted text literals (`@default("[]")`, `@default("{}")`), which
  are valid because Postgres parses the text into `jsonb` at insert
  time — the old validator only accepted `String` defaults on
  `String`-typed fields, rejecting every JSON default outright.

### Housekeeping

- `.gitignore` excludes `docs/superpowers/` and
  `tests/qualified_test.rs` (local scratch test, broken compile) so
  `cargo publish` doesn't require `--allow-dirty` for these
  pre-existing artifacts.

## [0.9.0] - 2026-04-30

### Added

- **`prax generate` now emits a runtime-ready client.** Generated
  model modules carry the trait impls the runtime needs to actually
  run queries, matching the surface produced by `#[derive(Model)]`:
  - `impl prax_query::row::FromRow` decodes scalar columns via
    `FromColumn` and default-initializes relation fields, so
    `find_many` and friends round-trip rows back into the generated
    structs at runtime.
  - `impl prax_query::traits::ModelWithPk` exposes `pk_value()` and
    `get_column_value()` for nested writes, upsert, and composite
    primary keys.
  - The per-model operations struct is named `Client<E>` (was
    `{Name}Operations<E>`), so `prax_orm::client!(User, Post, ...)`
    can resolve `<snake_name>::Client<E>` by path the same way it
    does for the derive path. The full CRUD surface — `find_many`,
    `find_unique`, `find_first`, `create`, `create_many`, `update`,
    `update_many`, `upsert`, `delete`, `delete_many`, `count` — is
    emitted on `Client<E>`.
  - Non-list relation fields are emitted as `Option<T>` (or
    `Option<Box<T>>` when boxing is needed to break a cycle)
    regardless of the schema modifier, so the FromRow default-init
    has a `None` to write into. The relation executor populates
    `Some(T)` on the `.include` path.

### Fixed

- **`prax-migrate` — CREATE TABLE emission respects FK dependencies.**
  Before, `SchemaDiffer` populated `create_models` by iterating a
  HashMap, leaving the resulting CREATE TABLE order
  non-deterministic. A schema where `tracks` and `playlists`
  reference `sync_sources` could emit `sync_sources` last; SQLite
  tolerated it because FK targets are resolved at row-write time,
  but strict engines (Postgres, MySQL with FK enforcement, MSSQL)
  and any deferred-constraint bootstrap would fail to apply the
  migration. `SchemaDiff::ordered_create_models` now does Kahn's
  algorithm topo sort over the FK graph: referenced tables emit
  before their dependents, self-references and FKs that point at
  out-of-batch tables don't constrain ordering, and cycles fall
  back to original order. All five SQL generators (Postgres,
  MySQL, SQLite, MSSQL, DuckDB) route through it and emit drops
  in the reverse direction so rollbacks drop dependents before
  parents.

### Changed

- **Workspace clippy gate is back online.** The husky pre-commit
  hook had silently been bypassed in environments that override
  `core.hookspath` with no project-local `pre-commit`; develop had
  accumulated 200+ clippy errors under `-D warnings`. Cleared every
  diagnostic so
  `cargo clippy --workspace --all-targets --all-features -- -D warnings`
  passes again. API-shape lints (`result_large_err`,
  `new_ret_no_self`, `should_implement_trait`, pedantic noise in
  `prax-scylladb`) are suppressed at crate level with rationale;
  bug-shaped lints (`manual_checked_ops`, `manual_strip`,
  `manual_clamp`, `manual_sort_by_key`, `&PathBuf` → `&Path`,
  `mixed_attributes_style`, `unnecessary_unwrap`) are fixed in
  place.
- **`prax-sqlite` — vector tests skip cleanly when the loader is
  unconfigured.** The two unit tests in `vector/register.rs` and
  the three integration tests in `tests/vector_integration.rs` no
  longer fail under `cargo test -- --include-ignored` (used by CI)
  in environments that haven't provisioned the sqlite-vector-rs
  cdylib. They detect the missing library at runtime via
  `SQLITE_VECTOR_RS_LIB` and bail out with a "skipping" message
  instead of panicking on the loader error.

## [0.8.0] - 2026-04-30

The headline of this release is the new executable **client API** —
Prisma-style `PraxClient<E>` with per-model accessors that run
(`client.user().find_many()...`) through a typed `QueryEngine`
instead of returning inert SQL strings. The driver layer was rewritten
from scratch to back it: typed row decoding via `FromRow`/`RowRef`
bridges on all four SQL drivers, a `SqlDialect` abstraction so filter
SQL emits the right placeholder/quoting/upsert syntax per backend,
real transactions, aggregate/group_by execution, cross-dialect
upsert, and a typed `query_raw`/`execute_raw` escape hatch on
`PraxClient`.

### Added

- **`PraxClient<E>` and `prax::client!(Model, ...)` macro** — top-level
  client grouping per-model accessors. The macro emits a sealed
  `PraxClientExt` trait and implements it for `PraxClient<E>` so
  callers write `client.user()` / `client.post()` without inherent
  `impl` blocks on a foreign type.
- **Per-model `Client<E>` emitted by `#[derive(Model)]` and by
  `prax_schema!`** — exposes `find_many`, `find_unique`, `find_first`,
  `create`, `create_many`, `update`, `update_many`, `upsert`, `delete`,
  `delete_many`, `count`, `aggregate`, `group_by`. Each accessor clones
  the engine and hands it to the matching operation builder.
- **`prax-query::dialect::SqlDialect` trait** — new module with
  `Postgres` / `Sqlite` / `Mysql` / `Mssql` / `NotSql` implementations.
  Attached to `QueryEngine::dialect()`. Each dialect drives placeholder
  syntax (`$1` / `?` / `?N` / `@P1`), `RETURNING` vs `OUTPUT INSERTED`,
  upsert clause shape, transaction statements, and identifier quoting.
  Marked `#[non_exhaustive]` so additional dialects can be added
  without a breaking release.
- **`ToFilterValue` trait + `ModelWithPk`** — reverse of `FromColumn`
  used by the relation executor and by upsert to extract PK/FK values.
- **`RelationMeta` + per-relation codegen modules**
  (`user::posts::fetch()`, `user::posts::Relation`) — declarative
  relation metadata emitted from
  `#[prax(relation(target = ..., foreign_key = ...))]`.
- **`.include(spec)` on `find_many` / `find_unique` / `find_first`** —
  eager-loads BelongsTo / HasOne / HasMany relations with one
  follow-up `IN (…)` query per relation.
- **Real transactions on all four SQL drivers**:
  `PraxClient::transaction(|tx| async { ... }).await` commits on `Ok`
  and rolls back on `Err`. Nested `transaction()` on the same engine
  currently returns `QueryError::internal(...)` until dialect-aware
  SAVEPOINT support lands.
- **Cross-dialect upsert**: `ON CONFLICT ... DO UPDATE`
  (Postgres / SQLite) / `ON DUPLICATE KEY UPDATE` (MySQL). Routed
  through the engine with the dialect's conflict clause spliced in
  by the builder.
- **Cross-dialect aggregate + group_by execution** via
  `QueryEngine::aggregate_query`.
- **Nested writes**: `.create().with(user::posts::create(vec![...]))`
  issues child inserts inside an implicit transaction.
- **Typed raw SQL escape hatch**: `PraxClient::query_raw<T>(Sql)` and
  `PraxClient::execute_raw(Sql)`. Rows route through the same
  `FromRow` bridge the derived models use, so the result stays typed.
- **`prax-query::row::FromRow` + `RowRef`** — expanded with
  default-erroring getters for `chrono::DateTime<Utc>`,
  `chrono::NaiveDateTime`, `chrono::NaiveDate`, `chrono::NaiveTime`,
  `uuid::Uuid`, `rust_decimal::Decimal`, `serde_json::Value` and their
  `Option<T>` variants. Drivers override the ones they support
  natively.
- **`prax-query::row::into_row_error`** — helper for driver `RowRef`
  bridges that maps any `Display` error into a
  `RowError::TypeConversion`.
- **`prax-{postgres,sqlite,mysql,mssql}` row_ref modules** — typed row
  bridges (`PgRow`, `SqliteRowRef`, `MysqlRowRef`, `MssqlRowRef`).
- **`prax-{postgres,sqlite,mysql,mssql}::*Engine`** — implement
  `QueryEngine` trait with typed row decoding via `FromRow`.
- **`#[derive(Model)]`** — emits `impl prax_query::traits::Model` and
  `impl prax_query::row::FromRow` alongside the legacy `PraxModel`
  marker. Also emits per-field filter operator constructors
  (`user::age::gt(18)`, etc.) that classify field types into
  Numeric / String / Boolean / Other buckets.
- **`FilterValue` `From` impls** — signed and unsigned integer widths,
  `f32`, `chrono::DateTime<Utc>`, `chrono::NaiveDateTime`,
  `chrono::NaiveDate`, `chrono::NaiveTime`, `uuid::Uuid`,
  `rust_decimal::Decimal`, `serde_json::Value`.
- **Integration tests against live Postgres, MySQL, SQLite, and MSSQL
  containers**, gated on `PRAX_E2E=1` + `#[ignore]` so the default
  `cargo test` run stays fast. Covers CRUD, upsert, aggregate,
  transaction commit/rollback, and select projection.
- **`examples/client_crud_postgres.rs`** — runnable end-to-end demo
  that walks the full CRUD cycle against docker-compose Postgres.
- **TypeScript Generator** (`prax-typegen` v0.1.0) — standalone crate
  for generating TypeScript from Prax schemas.
  - TypeScript interface generation for models, enums, composite
    types, and views.
  - Zod schema generation with runtime validation and inferred types.
  - `CreateInput` and `UpdateInput` variants for each model.
  - Lazy `z.lazy()` references for relation fields.
  - CLI binary installable via `cargo install prax-typegen`.
- **Schema Generator Blocks** (`prax-schema`) — first-class `generator`
  block support in `.prax` files.
  - `generate = env("VAR")` toggle: enable/disable generators via
    environment variables.
  - `generate = true/false` literal toggle.
  - Parsed into `Generator` AST with `provider`, `output`, `generate`,
    and arbitrary properties.
  - `Schema::enabled_generators()` for runtime filtering.

### Changed (BREAKING)

- **`prax-query::traits::QueryEngine`** — row-returning methods now
  require `T: FromRow`. Add `#[derive(Model)]` (which emits `FromRow`)
  or a hand-written `impl FromRow for MyModel`. Every operation
  builder propagates the bound. Driver impls route rows through the
  `RowRef` bridge instead of JSON.
- **`prax-query::traits::QueryEngine`** — new `dialect()` method on the
  trait. Has a default returning the inert `NotSql` dialect, so
  existing implementors continue to compile — but every SQL-backed
  engine must override it or SQL building will panic at runtime.
- **`prax-query::filter::Filter::to_sql`** — signature gained a
  `dialect: &dyn SqlDialect` parameter. Callers must pass their
  engine's dialect (or a literal `&prax_query::dialect::Postgres` if
  wedded to that backend).
- **`prax-query::filter::Filter::to_sql`** — column names are now
  quoted through `dialect.quote_ident` before being interpolated into
  SQL (SQL-injection fix). Generated SQL now reads `"col" = $1` on
  Postgres (was `col = $1`), `` `col` = ? `` on MySQL, `[col] = @P1`
  on MSSQL. Tests that matched the unquoted form need updating.
- **`prax-mysql` / `prax-sqlite` engines** — rewritten to return typed
  rows (`T: FromRow`) instead of JSON blobs. The legacy JSON surface
  moved to `prax_mysql::raw::MysqlRawEngine` +
  `prax_mysql::raw::MysqlJsonRow` (and the equivalent for SQLite).
  Callers that wanted JSON: `use prax_{mysql,sqlite}::raw::{MysqlRawEngine, MysqlJsonRow}`.
- **`prax-mysql::MysqlEngine` inherent methods removed** — the old
  `query(sql, params) -> Vec<RowData>`,
  `query_one(sql, params) -> RowData`,
  `query_opt(sql, params) -> Option<RowData>` no longer exist. They
  are replaced by the `QueryEngine` trait methods `query_many::<T>`,
  `query_one::<T>`, `query_optional::<T>`, each of which requires
  `T: Model + FromRow`. Callers consuming raw `RowData` /
  `serde_json::Value` must either migrate to a typed model via
  `#[derive(Model)]`, bridge through `prax_mysql::row_ref::MysqlRowRef`
  in a hand-written `FromRow`, or switch to
  `prax_mysql::raw::MysqlRawEngine` for the legacy JSON API.
  Side-effecting SQL that returns no rows should call
  `QueryEngine::execute_raw`.
- **`prax-sqlite::SqliteEngine` inherent methods removed** — same
  breakage as `MysqlEngine`. The old `query` / `query_one` /
  `query_opt` are gone; use `query_many::<T>` / `query_one::<T>` /
  `query_optional::<T>` with `T: Model + FromRow`, bridge via
  `prax_sqlite::row_ref::SqliteRowRef::from_rusqlite` for ad-hoc typed
  rows, or fall back to `prax_sqlite::raw::SqliteRawEngine` for the
  JSON API.
- **`prax-mysql::MysqlQueryResult` / `prax-sqlite::SqliteQueryResult`**
  — types removed from public re-exports. Renamed to
  `prax_{mysql,sqlite}::raw::{MysqlJsonRow, SqliteJsonRow}`.
- **`#[derive(Model)]` now emits `FromRow` in addition to `Model`** —
  the derive expands to *both* `impl prax_query::traits::Model for …`
  and `impl prax_query::row::FromRow for …`. If you had a
  hand-written `impl Model for …` or `impl FromRow for …` for a type
  that also carries the derive, the two impls will conflict (`E0119`).
  Delete the hand-written impl and rely on the derive, or drop the
  derive and keep the hand-written impls.
- **`#[derive(Model)]` now emits a lowercase-struct module** —
  alongside the per-field filter constructors, the derive emits
  `mod <lowercase_struct_name> { pub mod <field> { fn equals, gt, lt, … } }`.
  Crates that already define a module named the same as the lowercase
  form of a derived struct (e.g., a struct `User` plus a local
  `mod user { … }`) will see an `E0428` duplicate-definition error.
  Rename one of them.
- **`FilterValue::from::<u64>`** — values greater than `i64::MAX` now
  panic instead of silently clamping (previously an auth-bypass
  footgun). Callers that pass untrusted `u64` inputs must validate
  the range before conversion, or switch to
  `FilterValue::Int(value as i64)` with their own clamp policy.
- **Postgres driver integer width narrowing** — `FilterValue::Int` is
  narrowed to the target column width at bind time (INT2 / INT4 /
  INT8). Eliminates `WrongType { postgres: Int4, rust: "i64" }`
  errors when filtering on integer PKs.
- **MSSQL `OUTPUT INSERTED.*` clause order** — rearranged into the
  correct T-SQL position (between `(cols)` and `VALUES` on
  `INSERT`; between `SET` and `WHERE` on `UPDATE`).
- **MySQL stopped emitting `RETURNING`** — MySQL 8.0 doesn't support
  it (that's a MariaDB extension). The engine now re-`SELECT`s after
  `INSERT` via `LAST_INSERT_ID()`.

### Removed

- **Legacy `Actions` / `Query` inert helpers** emitted by the codegen
  — they returned SQL strings without an attached engine and are
  fully subsumed by the new executable `Client<E>`.
- **`#[derive(Model)]` phantom `increment` / `decrement` helpers** —
  the derive no longer emits helpers that called a non-existent
  `super::<field>::get_current_value()` function.

### Migration Guide

If you implement `QueryEngine` for a custom SQL backend:
1. Add `fn dialect(&self) -> &dyn SqlDialect { &prax_query::dialect::Postgres }` (or the dialect you target).
2. Ensure every type passed to `query_many::<T>`, `query_one::<T>`, etc. implements `FromRow`. Use `#[derive(Model)]`.

If you use `prax-mysql` or `prax-sqlite`:
- For typed rows (new default): no change — your `find_many::<User>()` etc. now return typed models.
- For JSON blobs (legacy): import `MysqlRawEngine` / `SqliteRawEngine` from the `raw` module.

If you call `Filter::to_sql` directly:
- Update to `filter.to_sql(offset, &prax_query::dialect::Postgres)` (or your dialect).

If you called `MysqlEngine`/`SqliteEngine` inherent methods directly:

```rust
// BEFORE (0.6)
let rows: Vec<RowData> = engine.query("SELECT * FROM users", vec![]).await?;

// AFTER (0.7) — with #[derive(Model)]
#[derive(prax_orm::Model)]
#[prax(table = "users")]
struct User {
    #[prax(id)]
    id: i32,
    email: String,
}

let rows: Vec<User> = engine
    .query_many::<User>("SELECT id, email FROM users", vec![])
    .await?;

// AFTER (0.7) — ad-hoc typed row without the Model derive
use prax_mysql::row_ref::MysqlRowRef;
use prax_query::row::{FromRow, RowError, RowRef};
use prax_query::traits::Model;

struct UserSummary { id: i32, email: String }

impl Model for UserSummary {
    const MODEL_NAME: &'static str = "UserSummary";
    const TABLE_NAME: &'static str = "users";
    // … fill in the remaining associated items per the trait …
}

impl FromRow for UserSummary {
    fn from_row(row: &dyn RowRef) -> Result<Self, RowError> {
        Ok(Self {
            id: row.get_i32("id")?,
            email: row.get_string("email")?,
        })
    }
}

let rows: Vec<UserSummary> = engine
    .query_many::<UserSummary>("SELECT id, email FROM users", vec![])
    .await?;
```

The SQLite bridge is identical apart from the row-ref import:
`use prax_sqlite::row_ref::SqliteRowRef;` and, inside a raw-row
callback, build the ref via `SqliteRowRef::from_rusqlite(&row)`.

If you need the old untyped JSON-blob behavior, switch to
`prax_mysql::raw::MysqlRawEngine` / `prax_sqlite::raw::SqliteRawEngine`;
those retain the legacy API.

`QueryEngine::query_one` behavior when the SQL returns 2+ rows is driver-dependent: Postgres errors (strict), while MySQL/SQLite/MSSQL silently return the first row. Callers that require "exactly one row or error" should add `LIMIT 2` (or `TOP 2` on MSSQL) and check the row count themselves, or use `count`/`query_many` + assert `len() == 1`.

`find_many().select([...])` (and `find_first` / `find_unique`) now narrows
the emitted SQL column list instead of always sending `SELECT *`. The
returned rows are still decoded as whole `T` structs, so every
non-`Option` field on `T` must appear in the SELECT list — otherwise
you'll see `RowError::ColumnNotFound` (or a driver-level "column does not
exist" surfaced through `RowError::TypeConversion`) when `FromRow` tries
to read the missing column. Proper partial hydration (per-field
`Option<T>` decoding that treats absent columns as `None`) is a
follow-up; this change gets the easy 50% (narrower bandwidth) with no
partial-struct complexity. Leave `.select(...)` unset to keep the old
`SELECT *` behavior.

## [0.6.0] - 2026-02-13

### Added

- **pgvector Support** (`prax-pgvector`) - New crate for vector similarity search
  - Dense vector embeddings via `Embedding` type wrapping `pgvector::Vector`
  - Sparse vector support via `SparseEmbedding` wrapping `pgvector::SparseVector`
  - Binary vector support via `BinaryVector` wrapping `pgvector::Bit`
  - Half-precision vectors via `HalfEmbedding` (feature-gated `halfvec`)
  - Distance metrics: L2, inner product, cosine, L1, Hamming, Jaccard
  - IVFFlat and HNSW index management with tuning parameters
  - Fluent `VectorSearchBuilder` for nearest-neighbor queries
  - `HybridSearchBuilder` for combined vector + full-text search (RRF scoring)
  - Vector filter integration for prax-query WHERE/ORDER BY clauses
  - Extension management SQL helpers (CREATE/DROP/CHECK pgvector)
  - Client-side vector math: L2 norm, normalization, dot product, cosine similarity
  - 99 unit tests + 10 doc tests + 36 integration tests

## [0.5.0] - 2026-01-07

### Added

- **Schema Import from Prisma, Diesel, and SeaORM** (`prax-import`)
  - Parse Prisma schema files (`.prisma`) and convert to Prax
  - Parse Diesel schema files (`table!` macros) and convert to Prax
  - Parse SeaORM entity files (`DeriveEntityModel`) and convert to Prax
  - Automatic type mapping between ORM schemas
  - Relation preservation and foreign key conversion
  - Model attribute conversion (@@map, @@index, @@unique)
  - Field attribute conversion (@id, @unique, @default, @relation)
  - Enum definition conversion
  - CLI integration via `prax import --from <prisma|diesel|sea-orm>`
  - Comprehensive test coverage for all import paths (13 tests)
  - Performance benchmarks with Criterion.rs

### Performance

- **Import Performance Optimization** (`prax-import`)
  - Regex compilation caching using `once_cell::sync::Lazy`
  - 42-57% faster Prisma imports (2.31x speedup on small schemas)
  - 15-45% faster Diesel imports (1.80x speedup on small schemas)
  - Throughput: ~7,675 Prisma schemas/sec, ~8,135 Diesel schemas/sec, ~7,799 SeaORM schemas/sec
  - Comprehensive benchmark suite with small/medium/large test cases

## [0.4.0] - 2025-12-28

### Added

- **ScyllaDB Support** (`prax-scylladb`)
  - High-performance Cassandra-compatible database driver
  - Built on the official `scylla` async driver
  - Connection pooling with automatic reconnection
  - Prepared statement caching
  - Lightweight Transactions (LWT) support for conditional updates
  - Batch operations (logged, unlogged, counter)
  - Full CQL type mapping to Rust types
  - URL-based configuration parsing

- **DuckDB Support** (`prax-duckdb`)
  - Analytical database driver optimized for OLAP workloads
  - In-process database with no server required
  - Parquet, CSV, JSON file reading/writing
  - Window functions, aggregations, analytical queries
  - Connection pooling with semaphore-based limiting

- **Multi-Tenancy Support** (`prax-query/src/tenant/`)
  - Zero-allocation task-local tenant context
  - PostgreSQL Row-Level Security (RLS) integration
  - LRU tenant cache with TTL and sharded cache for high concurrency
  - Per-tenant connection pools and statement caching

- **Data Caching Layer** (`prax-query/src/data_cache/`)
  - In-memory LRU cache with TTL
  - Redis distributed cache with connection pooling
  - Tiered L1 (memory) + L2 (Redis) caching
  - Pattern-based and tag-based cache invalidation

- **Async Optimizations** (`prax-query/src/async_optimize/`)
  - `ConcurrentExecutor` for parallel task execution
  - `ConcurrentIntrospector` for parallel database schema introspection
  - Bulk insert/update pipelines for batched operations

- **Memory Optimizations** (`prax-query/src/mem_optimize/`)
  - Global and scoped string interning
  - Arena allocation for query builders
  - Lazy schema parsing for on-demand introspection

- **Memory Profiling** (`prax-query/src/profiling/`)
  - Allocation tracking with size histograms
  - Memory snapshots and diff analysis
  - Leak detection with severity classification

- **New Benchmarks**
  - `async_bench`, `mem_optimize_bench`, `database_bench`
  - `throughput_bench`, `memory_profile_bench`
  - `duckdb_operations`, `scylladb_operations`

- **CI Workflows**
  - `.github/workflows/benchmarks.yml` - Regression detection
  - `.github/workflows/memory-check.yml` - Valgrind leak detection

- **Cursor Development Rules**
  - SQL safety, benchmarking, error handling, performance
  - Multi-tenancy, caching, profiling guidelines

### Changed

- Renamed project from `prax` to `prax-orm`
- Renamed CLI from `prax-cli` to `prax-orm-cli`
- Cleaned up TODO.md to concise feature reference (~200 lines)
- Updated all documentation URLs to `prax-orm`

### Fixed

- **ScyllaDB** - Resolved API compatibility issues with scylla driver v0.14
  - Fixed `Compression` enum usage (use `Option<Compression>`)
  - Fixed `ErrorCode` mapping to actual prax-query variants
  - Fixed `FilterValue` conversion for `Json` and `List` types
  - Fixed `Decimal` conversion using `mantissa()` and `scale()`
  - Added `BatchValues` trait bound for batch execution
  - Imported chrono `Datelike` and `Timelike` traits

## [0.3.3] - 2025-12-28

### Added

- **DuckDB Support** (`prax-duckdb`)
  - New analytical database driver optimized for OLAP workloads
  - In-process database with no server required
  - Parquet, CSV, JSON file reading/writing
  - Window functions, aggregations, analytical queries
  - Connection pooling with semaphore-based limiting
  - Async interface via `spawn_blocking`

- **Multi-Tenancy Support** (`prax-query/src/tenant/`)
  - Zero-allocation task-local tenant context (`task_local.rs`)
  - PostgreSQL Row-Level Security (RLS) integration (`rls.rs`)
  - LRU tenant cache with TTL and sharded cache for high concurrency (`cache.rs`)
  - Per-tenant connection pools (`pool.rs`)
  - Prepared statement caching (global and per-tenant) (`prepared.rs`)

- **Data Caching Layer** (`prax-query/src/data_cache/`)
  - In-memory LRU cache with TTL (`memory.rs`)
  - Redis distributed cache with connection pooling (`redis.rs`)
  - Tiered L1 (memory) + L2 (Redis) caching (`tiered.rs`)
  - Pattern-based and tag-based cache invalidation (`invalidation.rs`)
  - Cache metrics and hit rate tracking (`stats.rs`)

- **Async Optimizations** (`prax-query/src/async_optimize/`)
  - `ConcurrentExecutor` for parallel task execution with configurable limits
  - `ConcurrentIntrospector` for parallel database schema introspection
  - `QueryPipeline`, `BulkInsertPipeline`, `BulkUpdatePipeline` for batched operations

- **Memory Optimizations** (`prax-query/src/mem_optimize/`)
  - Global and scoped string interning (`GlobalInterner`, `ScopedInterner`)
  - Arena allocation for query builders (`QueryArena`, `ArenaScope`)
  - Lazy schema parsing for on-demand introspection (`LazySchema`, `LazyTable`)

- **Memory Profiling** (`prax-query/src/profiling/`)
  - Allocation tracking with size histograms
  - Memory snapshots and diff analysis
  - Leak detection with severity classification
  - Heap profiling integration
  - CI workflow for Valgrind and AddressSanitizer checks

- **New Benchmarks**
  - `async_bench` - Concurrent execution and pipeline performance
  - `mem_optimize_bench` - Interning, arena, lazy parsing benchmarks
  - `database_bench` - Database-specific SQL generation
  - `throughput_bench` - Queries-per-second measurements
  - `memory_profile_bench` - Memory profiling benchmarks
  - `duckdb_operations` - DuckDB analytical query benchmarks

- **CI Workflows**
  - `.github/workflows/benchmarks.yml` - Regression detection with baseline comparison
  - `.github/workflows/memory-check.yml` - Memory leak detection via Valgrind

- **Cursor Rules**
  - `sql-safety.mdc` - SQL injection prevention guidelines
  - `benchmarking.mdc` - Criterion.rs benchmarking standards
  - `error-handling.mdc` - Error handling best practices
  - `performance.mdc` - Performance optimization guidelines
  - `api-design.mdc` - API design principles
  - `multi-tenancy.mdc` - Multi-tenant application patterns
  - `caching.mdc` - Cache layer usage guidelines
  - `profiling.mdc` - Memory profiling documentation

### Changed

- Cleaned up TODO.md from 869 lines to ~150 lines (concise feature reference)
- Updated architecture to include `prax-duckdb`

## [0.3.2] - 2025-12-24

### Added

- **GraphQL Model Style Configuration** (`prax-codegen`, `prax-schema`)
  - New `model_style` option in `prax.toml`: `"standard"` (default) or `"graphql"`
  - When set to `"graphql"`, model structs generate with `#[derive(async_graphql::SimpleObject)]`
  - `CreateInput` and `UpdateInput` types generate with `#[derive(async_graphql::InputObject)]`
  - Auto-enables GraphQL plugins when `graphql` style is selected
  - Configuration example:
    ```toml
    [generator.client]
    model_style = "graphql"
    ```

## [0.3.1] - 2025-12-21

### Added

- **MySQL Execution Benchmarks** (`benches/database_execution.rs`)
  - Prax MySQL benchmarks with connection pooling
  - SQLx MySQL benchmarks for comparison
  - SELECT by ID, filtered SELECT, and COUNT operations

- **SQLite Execution Benchmarks** (`benches/database_execution.rs`)
  - Prax SQLite benchmarks with in-memory database seeding
  - SQLx SQLite benchmarks for comparison
  - Complete benchmark coverage across all three databases

### Fixed

- Resolved all clippy warnings across the codebase
- Renamed `from_str` methods to `parse` to avoid trait confusion
- Fixed `Include::add` → `Include::with` naming
- Fixed `PooledBuffer::as_mut` → `PooledBuffer::as_mut_str` naming
- Added proper allow attributes for API modules with intentionally unused code

### Changed

- Enabled sqlx `mysql` and `sqlite` features for benchmarks
- Added `prax-mysql`, `prax-sqlite`, `rusqlite` as dev-dependencies

## [0.3.0] - 2025-12-21

### Added

- **Zero-Copy Row Deserialization** (`prax-query`)
  - `RowRef` trait for borrowing string data directly from database rows
  - `FromRowRef<'a>` trait for zero-allocation struct deserialization
  - `FromRow` trait for traditional owning deserialization
  - `FromColumn` trait for type-specific column extraction
  - `RowData` enum for borrowed/owned string data (like `Cow`)
  - `impl_from_row!` macro for easy struct implementation

- **Batch & Pipeline Execution** (`prax-query`)
  - `Pipeline` and `PipelineBuilder` for grouping multiple queries
  - Execute multiple queries with minimal round-trips
  - `PipelineResult` with per-query status tracking
  - Enhanced `Batch::to_combined_sql()` for multi-row INSERT optimization

- **Query Plan Caching** (`prax-query`)
  - `ExecutionPlanCache` for caching query plans with metrics
  - `ExecutionPlan` with SQL, hints, and execution time tracking
  - `PlanHint` enum: `IndexScan`, `SeqScan`, `Parallel`, `Timeout`, etc.
  - `record_execution()` for automatic timing collection
  - `slowest_queries()` and `most_used()` for performance analysis

- **Type-Level Filter Optimizations** (`prax-query`)
  - `InI64Slice`, `InStrSlice` for zero-allocation IN filters
  - `NotInI64Slice`, `NotInStrSlice` for NOT IN filters
  - `And5` struct with `DirectSql` implementation
  - Pre-computed PostgreSQL IN patterns (`POSTGRES_IN_FROM_1`) for 1-32 elements

- **Documentation Website**
  - New "Advanced Performance" page with comprehensive examples
  - Updated Performance page with latest benchmark results
  - Added batch execution, zero-copy, and plan caching documentation

### Changed

- Optimized `write_postgres_in_pattern` for faster IN clause generation
- Updated benchmark results showing Prax matching Diesel for type-level filters
- Improved performance page with database execution benchmarks

### Performance

- Type-level `And5` filter: **~5.1ns** (matches Diesel!)
- `IN(10)` SQL generation: **~3.8ns** (5.8x faster with pre-computed patterns)
- `IN(32)` SQL generation: **~5.0ns** (uses pre-computed pattern lookup)
- Database SELECT by ID: **193µs** (30% faster than SQLx)

## [0.2.0] - 2025-12-20

### Added

- Initial project structure and configuration
- Dual MIT/Apache-2.0 licensing
- Project README with API examples and documentation
- Implementation roadmap (TODO.md)
- Git hooks via cargo-husky:
  - Pre-commit hook for formatting and linting
  - Pre-push hook for test suite validation
  - Commit-msg hook for Conventional Commits enforcement
- Contributing guidelines (CONTRIBUTING.md)
- Schema definition language (SDL) parser (`prax-schema`)
  - Custom `.prax` schema files with Prisma-like syntax
  - AST types for models, fields, relations, enums, views
  - Schema validation and semantic analysis
  - Documentation comments with validation directives (`@validate`)
  - Field metadata and visibility controls (`@hidden`, `@deprecated`, etc.)
  - GraphQL and async-graphql support with federation
- Proc-macro code generation (`prax-codegen`)
  - `#[derive(Model)]` and `prax_schema!` macros
  - Plugin system for extensible code generation
  - Built-in plugins: debug, JSON Schema, GraphQL, serde, validator
- Type-safe query builder (`prax-query`)
  - Fluent API: `findMany`, `findUnique`, `findFirst`, `create`, `update`, `delete`, `upsert`, `count`
  - Filtering system with WHERE clauses, AND/OR/NOT combinators
  - Scalar filters: equals, in, contains, startsWith, endsWith, lt, gt, etc.
  - Sorting with `orderBy`, pagination with `skip`/`take` and cursor-based
  - Aggregation queries: `count`, `sum`, `avg`, `min`, `max`, `groupBy` with `HAVING`
  - Raw SQL escape hatch with type interpolation via `Sql` builder
  - Ergonomic create API with `data!` macro and builder pattern
  - Middleware/hooks system for query interception (logging, metrics, timing, retry)
  - Connection string parsing and multi-database configuration
  - Comprehensive error types with error codes, suggestions, and colored output
  - Multi-tenant support (row-level, schema-based, database-based isolation)
- Async query engines
  - PostgreSQL via `tokio-postgres` with `deadpool-postgres` connection pool (`prax-postgres`)
  - MySQL via `mysql_async` driver (`prax-mysql`)
  - SQLite via `tokio-rusqlite` (`prax-sqlite`)
  - SQLx alternative backend with compile-time checked queries (`prax-sqlx`)
- Relation loading (eager/lazy)
  - `include` and `select` operations for related data
  - Nested writes: create/connect/disconnect/set relations
- Transaction API with async closures, savepoints, isolation levels
- Migration engine (`prax-migrate`)
  - Schema diffing and SQL generation
  - Migration history tracking
  - Database introspection (reverse engineer existing databases)
  - Shadow database support for safe migration testing
  - View migration support (CREATE/DROP/ALTER VIEW, materialized views)
  - Migration resolution system (checksum handling, skip, baseline)
- CLI tool (`prax-cli`)
  - Commands: `init`, `generate`, `migrate`, `db`, `validate`, `format`
  - User-friendly colored output and error handling
- Documentation website with Angular
- Docker setup for testing with real databases
- Benchmarking suite with Criterion
- Profiling support (CPU, memory, tracing)
- Fuzzing infrastructure

### Planned

- Framework integrations (Armature, Axum, Actix-web)
- Integration test suite expansion

---

## Release History

<!--
## [0.1.0] - YYYY-MM-DD

### Added
- Initial release
- Core query builder functionality
- PostgreSQL support via tokio-postgres

### Changed
- N/A

### Deprecated
- N/A

### Removed
- N/A

### Fixed
- N/A

### Security
- N/A
-->

[Unreleased]: https://github.com/quinnjr/prax/compare/v0.20.0...HEAD
[0.20.0]: https://github.com/quinnjr/prax/compare/v0.19.0...v0.20.0
[0.19.0]: https://github.com/quinnjr/prax/compare/v0.18.1...v0.19.0
[0.18.1]: https://github.com/quinnjr/prax/compare/v0.18.0...v0.18.1
[0.18.0]: https://github.com/quinnjr/prax/compare/v0.17.0...v0.18.0
[0.17.0]: https://github.com/quinnjr/prax/compare/v0.16.0...v0.17.0
[0.16.0]: https://github.com/quinnjr/prax/compare/v0.15.0...v0.16.0
[0.15.0]: https://github.com/quinnjr/prax/compare/v0.14.0...v0.15.0
[0.14.0]: https://github.com/quinnjr/prax/compare/v0.13.3...v0.14.0
[0.11.0]: https://github.com/quinnjr/prax/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/quinnjr/prax/compare/v0.6.0...v0.10.0
[0.6.0]: https://github.com/quinnjr/prax/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/quinnjr/prax/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/quinnjr/prax/compare/v0.3.3...v0.4.0
[0.3.3]: https://github.com/quinnjr/prax/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/quinnjr/prax/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/quinnjr/prax/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/quinnjr/prax/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/quinnjr/prax/releases/tag/v0.2.0

