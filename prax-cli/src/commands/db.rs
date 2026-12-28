//! `prax db` commands - Direct database operations.

use std::path::{Path, PathBuf};

use crate::cli::{DbArgs, OutputFormat};
use crate::commands::introspect::{
    IntrospectionOptions, format_as_json, format_as_prax_with, format_as_sql,
    format_postgres_as_prax_with, get_database_type, introspect_database,
    introspect_database_with_catalog,
};
use crate::commands::seed::{SeedRunner, find_seed_file, get_database_url};
use crate::config::{CONFIG_FILE_NAME, Config, SCHEMA_FILE_PATH};
use crate::error::{CliError, CliResult};
use crate::output::{self, success, warn};
use prax_query::introspection::RenderExtras;

/// Run the db command
pub async fn run(args: DbArgs) -> CliResult<()> {
    match args.command {
        crate::cli::DbSubcommand::Push(push_args) => run_push(push_args).await,
        crate::cli::DbSubcommand::Pull(pull_args) => run_pull(pull_args).await,
        crate::cli::DbSubcommand::Seed(seed_args) => run_seed(seed_args).await,
        crate::cli::DbSubcommand::Execute(exec_args) => run_execute(exec_args).await,
    }
}

/// Run `prax db push`: not yet available; points at `prax migrate dev`.
async fn run_push(args: crate::cli::DbPushArgs) -> CliResult<()> {
    output::header("Database Push");

    let cwd = std::env::current_dir()?;
    let config = load_config(&cwd)?;

    let schema_path = crate::schema_loader::resolve_schema_path(args.schema.as_deref())?;
    output::kv("Schema", &schema_path.display().to_string());
    output::kv(
        "Database",
        config
            .database
            .url
            .as_deref()
            .unwrap_or("env(DATABASE_URL)"),
    );
    output::newline();

    // Parse schema (still validates the schema file before failing)
    output::step(1, 1, "Parsing schema...");
    crate::schema_loader::load_schema(Some(&schema_path))?;

    // Not built yet: a push without a migration would bypass the event
    // log. `migrate dev` diffs against the database and applies the result
    // as a recorded migration.
    Err(CliError::Command(
        "`prax db push` is not yet available. Use `prax migrate dev` to generate a migration \
         from the schema and apply it (PostgreSQL), or `prax migrate dev --create-only` and \
         then `prax migrate deploy`."
            .to_string(),
    ))
}

/// Run `prax db pull` - Introspect database and generate schema
async fn run_pull(args: crate::cli::DbPullArgs) -> CliResult<()> {
    // Printing the schema (`--print`, `--output -`): stdout is the schema
    // (or JSON, or SQL) alone, every message goes to stderr.
    let print = args.print || args.output.as_deref() == Some(Path::new("-"));
    if print {
        output::chrome_to_stderr();
    }
    output::header("Database Pull (Introspection)");

    let cwd = std::env::current_dir()?;
    let config = load_config(&cwd)?;

    // Get database URL
    let database_url = get_database_url(&config)?;
    let db_type = get_database_type(&config.database.provider)?;

    output::kv("Provider", &config.database.provider);
    output::kv("Database", &mask_database_url(&database_url));
    if let Some(ref schema) = args.schema {
        output::kv("Schema", schema);
    }
    output::newline();

    let default_prax =
        if !print && args.output.is_none() && matches!(args.format, OutputFormat::Prax) {
            crate::schema_loader::default_output(args.force)?
        } else {
            PathBuf::from(SCHEMA_FILE_PATH)
        };
    // Where the schema goes: printed (`--print`, `--output -`), the
    // `--output` path, or by default the project's schema file (`[schema]
    // path`, else `prax/schema.prax`, which every other command reads; `schema.json`
    // or `schema.sql` for the other formats). An existing file is
    // overwritten only with `--force`, checked before the database is
    // read.
    let output_path = (!print).then(|| {
        args.output.clone().map_or_else(
            || match args.format {
                OutputFormat::Prax => cwd.join(&default_prax),
                OutputFormat::Json => cwd.join("schema.json"),
                OutputFormat::Sql => cwd.join("schema.sql"),
            },
            |path| cwd.join(path),
        )
    });
    // The schema `prax init` wrote, unchanged, holds nothing of the user's:
    // it is replaced without `--force`.
    let untouched_template = |path: &Path| {
        std::fs::read_to_string(path)
            .is_ok_and(|content| crate::commands::init::is_untouched_init_schema(&content))
    };
    if let Some(path) = &output_path
        && path.exists()
        && !args.force
        && !untouched_template(path)
    {
        let shown = path.strip_prefix(&cwd).unwrap_or(path);
        return Err(CliError::Command(format!(
            "{} already exists. Pass --force to overwrite it, --output <path> to write \
             elsewhere, or --output - to print the schema. Nothing was written.",
            shown.display()
        )));
    }

    // Build introspection options
    let options = IntrospectionOptions {
        schema: args.schema.clone(),
        include_views: args.include_views,
        include_materialized_views: args.include_materialized_views,
        table_filter: args.tables.clone(),
        exclude_pattern: args.exclude.clone(),
        include_comments: args.comments,
        sample_size: args.sample_size,
        ..Default::default()
    };

    // Introspect database. Dispatch matches the provider against the canonical
    // allow-list in `get_database_type` (postgres/postgresql/pg, mysql/mariadb,
    // sqlite/sqlite3, mssql/sqlserver/sql_server). This is stricter than the
    // previous `provider.contains("postgres")` substring check: a non-canonical
    // provider string that used to match loosely now errors as unsupported.
    output::step(1, 3, "Introspecting database...");

    let (mut db_schema, catalog) = introspect_for_pull(
        &config,
        &database_url,
        &options,
        matches!(args.format, OutputFormat::Prax),
    )
    .await?;

    // Migration tracking tables (`_prax_migrations`, the legacy and backup
    // ones) are prax's bookkeeping, not the project's: never pulled, nor
    // listed.
    let tracking = crate::commands::migrate::dev_introspection_config(&config);
    db_schema
        .tables
        .retain(|t| tracking.should_include_table(&t.name));

    // Generate output
    output::step(2, 3, "Generating schema...");
    let schema_content = match args.format {
        OutputFormat::Prax => {
            // The extensions the pulled objects need (a vector column, a
            // trigram index), so the schema builds a fresh database.
            let used = catalog
                .as_ref()
                .map(|c| c.used_extensions.clone())
                .unwrap_or_default();
            let (mut extensions, extras) = match supported_timescale(catalog) {
                Some(timescale) => (
                    vec!["timescaledb".to_string()],
                    crate::commands::timescale_pull::render_extras(&timescale),
                ),
                None => (Vec::new(), RenderExtras::default()),
            };
            for name in used {
                match extension_identifier(&name) {
                    Some(declared) if !extensions.contains(&declared) => extensions.push(declared),
                    Some(_) => {}
                    None => warn(&format!(
                        "The pulled schema uses extension \"{name}\", whose name a schema's \
                         `extensions` cannot write; install it by hand before building a \
                         database from the pulled schema."
                    )),
                }
            }
            let extensions: Vec<&str> = extensions.iter().map(String::as_str).collect();
            // PostgreSQL's is the schema `migrate dev` diffs against, so it
            // round-trips; the other providers' is `prax_query`'s.
            if db_type == prax_query::sql::DatabaseType::PostgreSQL {
                let (content, warnings) =
                    format_postgres_as_prax_with(&db_schema, &config, &extensions, &extras)?;
                for warning in &warnings {
                    warn(warning);
                }
                content
            } else {
                format_as_prax_with(&db_schema, &config, &extensions, &extras)
            }
        }
        OutputFormat::Json => format_as_json(&db_schema)?,
        OutputFormat::Sql => format_as_sql(&db_schema, db_type),
    };

    // Output schema
    output::step(3, 3, "Writing output...");

    if let Some(output_path) = output_path {
        if let Some(parent) = output_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&output_path, &schema_content)?;

        output::newline();
        success(&format!("Schema written to {}", output_path.display()));
    } else {
        // The schema alone on stdout, ending in one newline.
        print!("{schema_content}");
        if !schema_content.ends_with('\n') {
            println!();
        }
    }

    // A PostgreSQL `.prax` pull writes a table with an unsupported name, or
    // without a primary key, commented out: listed on its own, not as
    // pulled.
    let commented = matches!(args.format, OutputFormat::Prax)
        && db_type == prax_query::sql::DatabaseType::PostgreSQL;
    let (pulled, commented_out) = summary_tables(&db_schema, commented);
    output::newline();
    output::section("Summary");
    output::kv("Tables", &pulled.len().to_string());
    if !commented_out.is_empty() {
        output::kv("Tables commented out", &commented_out.len().to_string());
    }
    output::kv("Enums", &db_schema.enums.len().to_string());
    output::kv("Views", &db_schema.views.len().to_string());

    // Show table names
    if !pulled.is_empty() {
        output::newline();
        output::section("Tables Introspected");
        for table in &pulled {
            output::list_item(&pulled_table_line(&table.name, table.columns.len()));
        }
    }
    if !commented_out.is_empty() {
        output::newline();
        output::section(
            "Tables Commented Out (unsupported names or no primary key; migrations leave them \
             alone)",
        );
        for name in &commented_out {
            output::list_item(name);
        }
    }

    Ok(())
}

/// `db pull`'s summary line for a pulled table of `columns` columns.
fn pulled_table_line(name: &str, columns: usize) -> String {
    format!("{name} ({})", output::count(columns, "column", "columns"))
}

/// The tables `db pull`'s summary lists as pulled, and, when the output
/// writes tables with unsupported names or without a primary key commented
/// out (`commented`), the names of those, which are not pulled.
fn summary_tables(
    db: &prax_query::introspection::DatabaseSchema,
    commented: bool,
) -> (Vec<&prax_query::introspection::TableInfo>, Vec<&str>) {
    if !commented {
        return (db.tables.iter().collect(), Vec::new());
    }
    let (supported, _) = crate::commands::schema_from_db::split_unsupported_names(db);
    let (pulled, out): (Vec<_>, Vec<_>) = db
        .tables
        .iter()
        .partition(|t| supported.tables.iter().any(|s| s.name == t.name));
    (pulled, out.into_iter().map(|t| t.name.as_str()).collect())
}

/// How a datasource's `extensions` writes installed extension `name`: as
/// is when it is an identifier, else with `-` as `_` when that is an alias
/// of it (`uuid-ossp` is `uuid_ossp`); `None` when it cannot be written.
fn extension_identifier(name: &str) -> Option<String> {
    let identifier = |s: &str| {
        let mut chars = s.chars();
        chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    if identifier(name) {
        return Some(name.to_string());
    }
    let alias = name.replace('-', "_");
    (identifier(&alias) && prax_schema::ast::canonical_extension_name(&alias) == name)
        .then_some(alias)
}

/// Introspect the database for `db pull`, reading the TimescaleDB catalog on
/// the same connection when `with_timescale` is set.
///
/// When the catalog cannot be read, warns and falls back to a plain
/// introspection: the tables and views are still pulled, only their TimescaleDB
/// state is not. A read that gave up behind a locked table
/// ([`CliError::Locked`]) is not retried: it would wait on the lock again.
async fn introspect_for_pull(
    config: &Config,
    database_url: &str,
    options: &IntrospectionOptions,
    with_timescale: bool,
) -> CliResult<(
    prax_query::introspection::DatabaseSchema,
    Option<crate::commands::introspect::PostgresCatalog>,
)> {
    let provider = &config.database.provider;
    if !with_timescale {
        return Ok((
            introspect_database(provider, database_url, options).await?,
            None,
        ));
    }
    match introspect_database_with_catalog(provider, database_url, options, true).await {
        Ok(pulled) => Ok(pulled),
        // A table stays locked: reading again would only wait again.
        Err(e @ CliError::Locked(_)) => Err(e),
        Err(e) => {
            let schema = introspect_database(provider, database_url, options).await?;
            warn(&format!(
                "Could not read the extension and TimescaleDB catalog ({e}); TimescaleDB \
                 hypertables and continuous aggregates, if any, were not pulled."
            ));
            Ok((schema, None))
        }
    }
}

/// The TimescaleDB catalog to render, or `None` (rendering without TimescaleDB
/// attributes or views) when the extension is not installed or its version is
/// older than Prax supports, which is reported with a warning.
fn supported_timescale(
    catalog: Option<crate::commands::introspect::PostgresCatalog>,
) -> Option<prax_migrate::TimescaleCatalog> {
    let timescale = catalog?.timescale?;
    match timescale.version_error() {
        Some(message) => {
            warn(&format!(
                "{message}; hypertables and continuous aggregates were not pulled."
            ));
            None
        }
        None => Some(timescale),
    }
}

/// Run `prax db seed` - Seed database with initial data
async fn run_seed(args: crate::cli::DbSeedArgs) -> CliResult<()> {
    output::header("Database Seed");

    let cwd = std::env::current_dir()?;
    let config = load_config(&cwd)?;

    // Check if seeding is allowed for this environment
    if !args.force && !config.seed.should_seed(&args.environment) {
        warn(&format!(
            "Seeding is disabled for environment '{}'. Use --force to override.",
            args.environment
        ));
        return Ok(());
    }

    // Find seed file - check config.seed.script first
    let seed_path = args
        .seed_file
        .or_else(|| config.seed.script.clone())
        .or_else(|| find_seed_file(&cwd, &config))
        .ok_or_else(|| {
            CliError::Config(
                "Seed file not found. Create a seed file (seed.rs, seed.sql, seed.json, or seed.toml) \
                 or specify with --seed-file".to_string()
            )
        })?;

    if !seed_path.exists() {
        return Err(CliError::Config(format!(
            "Seed file not found: {}. Create a seed file or specify with --seed-file",
            seed_path.display()
        )));
    }

    // Get database URL
    let database_url = get_database_url(&config)?;

    output::kv("Seed file", &seed_path.display().to_string());
    output::kv("Database", &mask_database_url(&database_url));
    output::kv("Provider", &config.database.provider);
    output::kv("Environment", &args.environment);
    output::newline();

    // Create and run seed
    let runner = SeedRunner::new(
        seed_path,
        database_url,
        config.database.provider.clone(),
        cwd,
    )?
    .with_environment(&args.environment)
    .with_reset(args.reset);

    let result = runner.run().await?;

    output::newline();
    success("Database seeded successfully!");

    // Show summary
    output::newline();
    output::section("Summary");
    output::kv("Records affected", &result.records_affected.to_string());
    if !result.tables_seeded.is_empty() {
        output::kv("Tables seeded", &result.tables_seeded.join(", "));
    }

    Ok(())
}

/// Mask sensitive parts of database URL for display
fn mask_database_url(url: &str) -> String {
    if let Ok(parsed) = url::Url::parse(url) {
        let mut masked = parsed.clone();
        if parsed.password().is_some() {
            let _ = masked.set_password(Some("****"));
        }
        masked.to_string()
    } else {
        // Not a URL format, just show first part
        if url.len() > 30 {
            format!("{}...", &url[..30])
        } else {
            url.to_string()
        }
    }
}

/// Run `prax db execute` - Execute raw SQL
async fn run_execute(args: crate::cli::DbExecuteArgs) -> CliResult<()> {
    output::header("Execute SQL");

    let cwd = std::env::current_dir()?;
    let config = load_config(&cwd)?;

    // Get SQL to execute
    let sql = if let Some(sql) = args.sql {
        sql
    } else if let Some(file) = args.file {
        std::fs::read_to_string(&file)?
    } else if args.stdin {
        let mut sql = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut sql)?;
        sql
    } else {
        return Err(CliError::Command(
            "Must provide SQL via --sql, --file, or --stdin".to_string(),
        ));
    };

    output::kv(
        "Database",
        config
            .database
            .url
            .as_deref()
            .unwrap_or("env(DATABASE_URL)"),
    );
    output::newline();

    output::section("SQL");
    output::code(&sql, "sql");
    output::newline();

    // The SQL shell-out helpers in seed.rs (execute_postgres_sql /
    // execute_mysql_sql / execute_sqlite_sql) are private to that module, so
    // there is no execution path available here. Fail honestly instead of
    // printing a success message for SQL that never ran.
    Err(CliError::Command(
        "`prax db execute` is not yet implemented: the CLI has no SQL execution path wired \
         up yet. Run this SQL with your database's native client (psql, mysql, sqlite3)."
            .to_string(),
    ))
}

// =============================================================================
// Helper Types and Functions
// =============================================================================

fn load_config(cwd: &Path) -> CliResult<Config> {
    let config_path = cwd.join(CONFIG_FILE_NAME);
    if config_path.exists() {
        Config::load(&config_path)
    } else {
        Ok(Config::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An installed extension is declared under a name the schema's
    /// `extensions` can write and that names it: `uuid-ossp` as `uuid_ossp`.
    #[test]
    fn extensions_are_declared_as_identifiers() {
        assert_eq!(extension_identifier("vector").as_deref(), Some("vector"));
        assert_eq!(extension_identifier("pg_trgm").as_deref(), Some("pg_trgm"));
        assert_eq!(
            extension_identifier("uuid-ossp").as_deref(),
            Some("uuid_ossp")
        );
        assert_eq!(extension_identifier("some-ext"), None);
        assert_eq!(extension_identifier("_x"), None);
    }

    /// A pulled table's summary line counts its columns in the right
    /// number: `1 column`, `3 columns`.
    #[test]
    fn a_pulled_tables_line_pluralises_its_columns() {
        assert_eq!(pulled_table_line("tag", 1), "tag (1 column)");
        assert_eq!(pulled_table_line("customer", 3), "customer (3 columns)");
        assert_eq!(pulled_table_line("empty", 0), "empty (0 columns)");
    }

    /// A table written commented out (its name is unsupported, or it has
    /// no primary key) is not counted as pulled: the summary lists it on
    /// its own. Without commenting (JSON, SQL, other providers) every table
    /// is pulled.
    #[test]
    fn commented_out_tables_are_not_counted_as_pulled() {
        use prax_query::introspection::{DatabaseSchema, TableInfo};
        let table = |name: &str| TableInfo {
            name: name.to_string(),
            primary_key: vec!["id".to_string()],
            ..Default::default()
        };
        let keyless = TableInfo {
            name: "log".to_string(),
            ..Default::default()
        };
        let db = DatabaseSchema {
            tables: vec![
                table("customer"),
                table("Order Line"),
                table("item"),
                keyless,
            ],
            ..Default::default()
        };
        let (pulled, commented) = summary_tables(&db, true);
        let pulled: Vec<&str> = pulled.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(pulled, ["customer", "item"]);
        assert_eq!(commented, ["Order Line", "log"]);
        let (pulled, commented) = summary_tables(&db, false);
        assert_eq!(pulled.len(), 4);
        assert!(commented.is_empty());
    }
}
