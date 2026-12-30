# Prax ORM CLI

The official command-line interface for the Prax ORM.

## Installation

```bash
cargo install prax-orm-cli
```

Or build from source:

```bash
cargo build --release -p prax-cli
```

## Usage

### Initialize a New Project

```bash
# Initialize with interactive prompts
prax init my-project

# Initialize with defaults (no prompts)
prax init my-project --yes --provider postgresql
```

### Generate Client Code

```bash
# Generate from default schema location
prax generate

# Generate from specific schema file
prax generate --schema ./path/to/schema.prax

# Generate with output directory
prax generate --output ./src/generated
```

### Validate Schema

```bash
# Validate the schema
prax validate

# Validate a specific schema file
prax validate --schema ./path/to/schema.prax
```

### Format Schema

```bash
# Format and display the schema
prax format

# Format and write back to file
prax format --write
```

### Database Migrations

```bash
# Development workflow (create and apply migrations)
prax migrate dev

# Apply pending migrations
prax migrate deploy

# Show migration status
prax migrate status

# Reset database (WARNING: destructive)
prax migrate reset
```

### Direct Database Operations

```bash
# Push schema to database without migrations: not yet available
# (use `prax migrate dev`)
prax db push

# Pull schema from existing database
prax db pull

# Seed database
prax db seed
```

### Version Information

```bash
prax version
```

## Project Structure

Prax uses a dedicated `prax/` directory for schema and migrations:

```
my-project/
├── prax.toml              # Configuration (project root)
├── prax/                  # Prax directory
│   ├── schema.prax        # Database schema definition
│   └── migrations/        # Migration files
│       └── .gitkeep
├── src/
│   └── generated/         # Generated Rust code
└── .env                   # Environment variables
```

The schema can be split into several files: `--schema` takes a file or a directory, whose `.prax` files (at any depth) are read as one schema. Without `--schema`, commands read `prax/schema.prax` or, when that file does not exist, the directory `prax/schema/`.

## Configuration

The CLI uses a `prax.toml` configuration file in your project root:

```toml
[database]
provider = "postgresql"
url = "${DATABASE_URL}"

[schema]
# Schema file or directory (default: prax/schema.prax, else prax/schema/)
path = "prax/schema.prax"

[generator]
# Generated code output directory
output = "./src/generated"

[migrations]
# Migrations directory (default: prax/migrations)
directory = "./prax/migrations"

# Enabled plugins for code generation
plugins = ["serde", "graphql"]
```

## Environment Variables

- `DATABASE_URL`: Database connection URL. `prax init` writes
  `url = "${DATABASE_URL}"` in `prax.toml` and the URL given with
  `prax init -u <url>` in `.env` (adding `.env` to `.gitignore`), so the URL
  and its password never land in `prax.toml`.

Which URL the CLI uses:

1. `[database] url` in `prax.toml`, when set. Each `${VAR}` in it (also
   written `${env('VAR')}`) is replaced from the environment, else from
   `.env` in the project root; a variable set in neither is an error naming
   it. A literal URL here beats `DATABASE_URL`.
2. Otherwise `DATABASE_URL`, from the environment, else from `.env`.

The CLI reads `.env` without changing its environment, so a variable the
environment already sets always wins over `.env`. A `[database] url` that
references a variable set nowhere is a configuration error; only a project
with no `url` and no `DATABASE_URL` has no database (`migrate dev` then
writes a migration for a new database).

`.env` follows the usual dotenv rules: a value in single quotes is taken
literally, while an unquoted or double-quoted value expands `$VAR` and
`${VAR}` (an unset one becomes empty) and treats `\` as an escape. Quote a
URL whose password holds `$`, `\`, `'`, `"`, `#` or a space:

```dotenv
DATABASE_URL='postgres://app:pa$$w0rd@localhost:5432/app'
# A password with a single quote: double quotes, escaping \ " and $
DATABASE_URL="postgres://app:it's\$ecret@localhost:5432/app"
```

`prax init -u <url>` writes the URL quoted this way. A `.env` line that does
not parse is reported with its file and line (and not read).
- `PRAX_SCHEMA`: Path to schema file (overrides config file)
- `PRAX_OUTPUT`: Output directory for generated code

## Exit Codes

| Code | Meaning |
|------|---------|
| 0    | Success |
| 1    | General error, including a read of the database that gave up behind another session's lock on a table (`migrate dev`/`diff` and `db pull` name the table; nothing was written, run the command again once the lock is released) |
| 2    | Configuration error (`prax.toml`, `.env`, an unset `${VAR}`) |
| 3    | Schema validation error (the schema does not parse or validate) |
| 4    | Database connection error (no server answered, or it refused the connection: wrong password, missing database, too many connections) |
| 5    | Migration error (a failed or refused migration, a modified applied migration, a connection lost part-way, `migrate dev` finding only changes that need `--allow-destructive`; `migrate status` also exits 5 for an applied migration whose directory is missing and for a partly applied migration) |

A migration is **partly applied** when a run failed at a step after its first: the steps before the failed one stay committed. `prax migrate deploy` (and `prax migrate dev`, which applies pending migrations first) fails with exit code 5 and says how to recover (when its directory is gone too: deploy cannot finish it, so it applies nothing until the directory is restored or the migration is resolved); `prax migrate status` lists it as `◐ Partly applied (step N of M failed)` (on a row of its own when its directory is gone) and exits 5; `prax migrate rollback` refuses to run, because it would undo an earlier migration underneath it. Recover it either way:

- fix the failing step and run `prax migrate deploy`, which resumes at that step and finishes the migration; or
- revert the steps it applied by hand and run `prax migrate resolve <migration> --rolled-back`.

An applied migration whose directory is missing (and not acknowledged with `prax migrate resolve <id> --removed`) fails `prax migrate status` with exit code 5, but `prax migrate deploy` and `prax migrate dev` only warn about it: they apply what is pending and exit 0. Gate a pipeline on `prax migrate status`, not on deploy's exit code, to catch it.

## License

Licensed under either of Apache License, Version 2.0 or MIT license at your option.

