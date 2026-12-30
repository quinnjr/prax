//! CLI argument definitions using clap.

use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

/// Prax CLI - A modern ORM for Rust
#[derive(Parser, Debug)]
#[command(name = "prax")]
#[command(author = "Joseph R. Quinn")]
#[command(version)]
#[command(about = "Prax CLI - A modern ORM for Rust", long_about = None)]
#[command(propagate_version = true)]
pub struct Cli {
    /// Subcommand to execute
    #[command(subcommand)]
    pub command: Command,
}

/// Available CLI commands
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Initialize a new Prax project
    Init(InitArgs),

    /// Generate Rust client code from schema
    Generate(GenerateArgs),

    /// Schema validation and formatting
    Validate(ValidateArgs),

    /// Format schema file
    Format(FormatArgs),

    /// Database migration commands
    Migrate(MigrateArgs),

    /// Direct database operations
    Db(DbArgs),

    /// Import schema from Prisma or Diesel
    Import(ImportArgs),

    /// Display version information
    Version,
}

// =============================================================================
// Init Command
// =============================================================================

/// Arguments for the `init` command
#[derive(Args, Debug)]
pub struct InitArgs {
    /// Path to initialize the project (defaults to current directory)
    #[arg(default_value = ".")]
    pub path: PathBuf,

    /// Database provider to use
    #[arg(short, long, default_value = "postgresql")]
    pub provider: DatabaseProvider,

    /// Database connection URL
    #[arg(short, long)]
    pub url: Option<String>,

    /// Skip generating example schema
    #[arg(long)]
    pub no_example: bool,

    /// Accept all defaults without prompting
    #[arg(short, long)]
    pub yes: bool,
}

/// Supported database providers
#[derive(ValueEnum, Debug, Clone, Copy, Default)]
pub enum DatabaseProvider {
    #[default]
    Postgresql,
    Mysql,
    Sqlite,
}

impl std::fmt::Display for DatabaseProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DatabaseProvider::Postgresql => write!(f, "postgresql"),
            DatabaseProvider::Mysql => write!(f, "mysql"),
            DatabaseProvider::Sqlite => write!(f, "sqlite"),
        }
    }
}

// =============================================================================
// Generate Command
// =============================================================================

/// Arguments for the `generate` command
#[derive(Args, Debug)]
pub struct GenerateArgs {
    /// Path to the schema: a .prax file, or a directory of them (default:
    /// prax/schema.prax or, when it does not exist, prax/schema/)
    #[arg(short, long)]
    pub schema: Option<PathBuf>,

    /// Output directory for generated code
    #[arg(short, long)]
    pub output: Option<PathBuf>,

    /// Features to generate (e.g., serde, graphql)
    #[arg(short, long, value_delimiter = ',')]
    pub features: Vec<String>,

    /// Watch for schema changes and regenerate (not yet implemented — runs once)
    #[arg(short, long)]
    pub watch: bool,
}

// =============================================================================
// Validate Command
// =============================================================================

/// Arguments for the `validate` command
#[derive(Args, Debug)]
pub struct ValidateArgs {
    /// Path to the schema: a .prax file, or a directory of them (default:
    /// prax/schema.prax or, when it does not exist, prax/schema/)
    #[arg(short, long)]
    pub schema: Option<PathBuf>,
}

// =============================================================================
// Format Command
// =============================================================================

/// Arguments for the `format` command.
///
/// Formatting is syntactic-only and per-file: it does not validate
/// relations or types. Use `prax validate` to type-check.
#[derive(Args, Debug)]
pub struct FormatArgs {
    /// Path to the schema: a .prax file, or a directory of them (default:
    /// prax/schema.prax or, when it does not exist, prax/schema/)
    #[arg(short, long)]
    pub schema: Option<PathBuf>,

    /// Check formatting without writing changes (does not validate)
    #[arg(short, long)]
    pub check: bool,
}

// =============================================================================
// Migrate Command
// =============================================================================

/// Arguments for the `migrate` command
#[derive(Args, Debug)]
pub struct MigrateArgs {
    #[command(subcommand)]
    pub command: MigrateSubcommand,
}

/// Migrate subcommands
#[derive(Subcommand, Debug)]
pub enum MigrateSubcommand {
    /// Create and apply migrations during development. Pending migrations
    /// are applied first, then the schema is diffed against
    /// `[migrate].schema` (PostgreSQL)
    Dev(MigrateDevArgs),

    /// Deploy pending migrations to production
    Deploy(MigrateDeployArgs),

    /// Drop and recreate the `[migrate].schema` schema, then re-apply all
    /// migrations
    ///
    /// `[migrate].schema` is the schema holding the `_prax_migrations` event
    /// log; it is dropped with CASCADE, with everything in it. Migration SQL
    /// runs under the connection's search_path, so objects migrations
    /// created in other schemas are not dropped.
    Reset(MigrateResetArgs),

    /// Show migration status
    Status,

    /// Resolve migration issues: mark a migration applied or rolled back,
    /// or accept a changed migration's checksum
    Resolve(MigrateResolveArgs),

    /// Generate migration diff without applying
    Diff(MigrateDiffArgs),

    /// Rollback the last applied migration
    Rollback(MigrateRollbackArgs),

    /// View migration history
    History(MigrateHistoryArgs),

    /// Write the baseline's catalog.txt: what it builds, which a database
    /// must match before `[migrate.adopt]` takes it over
    ///
    /// The baseline runs in a temporary database, created on the server of
    /// `[database].shadow_url` (default: `url`) and dropped after.
    Snapshot,
}

/// Arguments for `migrate dev`
#[derive(Args, Debug)]
pub struct MigrateDevArgs {
    /// Name for the migration
    #[arg(short, long)]
    pub name: Option<String>,

    /// Create migration without applying. Refused while migrations are
    /// pending: apply them first (`prax migrate deploy`)
    #[arg(long)]
    pub create_only: bool,

    /// Skip seed after migration
    #[arg(long)]
    pub skip_seed: bool,

    /// Path to the schema: a .prax file, or a directory of them (default:
    /// prax/schema.prax or, when it does not exist, prax/schema/)
    #[arg(short, long)]
    pub schema: Option<PathBuf>,

    /// Emit destructive statements (DROP TABLE/COLUMN/TYPE). Default is
    /// additive-only: drops are omitted so a stale schema never silently
    /// destroys data.
    #[arg(long)]
    pub allow_destructive: bool,
}

/// Arguments for `migrate deploy`
#[derive(Args, Debug)]
pub struct MigrateDeployArgs {
    /// Show what would be applied without changing the database
    #[arg(long)]
    pub dry_run: bool,
}

/// Arguments for `migrate reset`
#[derive(Args, Debug)]
pub struct MigrateResetArgs {
    /// Skip confirmation prompt
    #[arg(short, long)]
    pub force: bool,

    /// Run seed after reset
    #[arg(long)]
    pub seed: bool,

    /// Skip applying migrations (just reset)
    #[arg(long)]
    pub skip_migrations: bool,

    /// Allow resetting a database that is not on localhost
    #[arg(long)]
    pub force_remote: bool,
}

/// Arguments for `migrate resolve`
#[derive(Args, Debug)]
pub struct MigrateResolveArgs {
    /// Migration to resolve: its id (timestamp) or directory name
    pub migration: String,

    /// Mark migration as applied
    #[arg(long)]
    pub applied: bool,

    /// Mark migration as rolled back
    #[arg(long)]
    pub rolled_back: bool,

    /// Accept the current content of an applied migration whose file
    /// changed (deploy fails with a checksum mismatch until then)
    #[arg(long)]
    pub checksum: bool,

    /// Acknowledge that an applied migration's directory was removed on
    /// purpose (squashed into a baseline): adds a `removed` entry to the
    /// migrations directory's resolutions.toml, so status and deploy stop
    /// reporting it as missing
    #[arg(long)]
    pub removed: bool,

    /// Why, recorded in the migration's history (or, with --removed, in
    /// resolutions.toml)
    #[arg(long)]
    pub reason: Option<String>,
}

/// Arguments for `migrate diff`
#[derive(Args, Debug)]
pub struct MigrateDiffArgs {
    /// Path to the schema: a .prax file, or a directory of them (default:
    /// prax/schema.prax or, when it does not exist, prax/schema/)
    #[arg(short, long)]
    pub schema: Option<PathBuf>,

    /// Output path for generated SQL
    #[arg(short, long)]
    pub output: Option<PathBuf>,

    /// Compare against a specific migration
    #[arg(long, conflicts_with = "from_empty")]
    pub from_migration: Option<String>,

    /// Compare against an empty database: print the full DDL of the schema
    /// without connecting to the configured one (e.g. to squash migrations)
    #[arg(long)]
    pub from_empty: bool,

    /// Emit destructive statements (DROP TABLE/COLUMN/TYPE). Default is
    /// additive-only: drops are omitted.
    #[arg(long)]
    pub allow_destructive: bool,
}

/// Arguments for `migrate rollback`
#[derive(Args, Debug)]
pub struct MigrateRollbackArgs {
    /// Reason for rollback
    #[arg(long)]
    pub reason: Option<String>,

    /// User performing the rollback
    #[arg(long)]
    pub user: Option<String>,

    /// Roll back until this migration (id (timestamp) or directory name) is
    /// the last applied one; it stays applied
    #[arg(long)]
    pub to: Option<String>,
}

/// Arguments for `migrate history`
#[derive(Args, Debug)]
pub struct MigrateHistoryArgs {
    /// Show history for one migration: its id (timestamp) or directory name
    #[arg(long)]
    pub migration: Option<String>,
}

// =============================================================================
// Db Command
// =============================================================================

/// Arguments for the `db` command
#[derive(Args, Debug)]
pub struct DbArgs {
    #[command(subcommand)]
    pub command: DbSubcommand,
}

/// Db subcommands
#[derive(Subcommand, Debug)]
pub enum DbSubcommand {
    /// Push schema to database without migrations (not yet available; use
    /// `prax migrate dev`)
    Push(DbPushArgs),

    /// Introspect database and generate schema
    Pull(DbPullArgs),

    /// Seed database with initial data
    Seed(DbSeedArgs),

    /// Execute raw SQL
    Execute(DbExecuteArgs),
}

/// Arguments for `db push`
#[derive(Args, Debug)]
pub struct DbPushArgs {
    /// Path to the schema: a .prax file, or a directory of them (default:
    /// prax/schema.prax or, when it does not exist, prax/schema/)
    #[arg(short, long)]
    pub schema: Option<PathBuf>,

    /// Accept data loss from destructive changes
    #[arg(long)]
    pub accept_data_loss: bool,

    /// Skip confirmation prompts
    #[arg(short, long)]
    pub force: bool,

    /// Reset database before push
    #[arg(long)]
    pub reset: bool,
}

/// Arguments for `db pull`
#[derive(Args, Debug)]
pub struct DbPullArgs {
    /// Output path for the generated schema (default: the project's
    /// prax/schema.prax; schema.json or schema.sql for those formats);
    /// `-` prints it
    #[arg(short, long)]
    pub output: Option<PathBuf>,

    /// Overwrite the output file if it exists (otherwise pull refuses)
    #[arg(short, long)]
    pub force: bool,

    /// Include views in introspection
    #[arg(long)]
    pub include_views: bool,

    /// Include materialized views in introspection
    #[arg(long)]
    pub include_materialized_views: bool,

    /// Schema/namespace to introspect (default: public for PostgreSQL, dbo for MSSQL)
    #[arg(long)]
    pub schema: Option<String>,

    /// Filter tables by pattern (glob-style, e.g., "user*")
    #[arg(long)]
    pub tables: Option<String>,

    /// Exclude tables by pattern (glob-style, e.g., "_prisma*")
    #[arg(long)]
    pub exclude: Option<String>,

    /// Print schema to stdout instead of writing to file
    #[arg(long)]
    pub print: bool,

    /// Output format
    #[arg(long, default_value = "prax")]
    pub format: OutputFormat,

    /// Number of documents to sample for MongoDB schema inference
    #[arg(long, default_value = "100")]
    pub sample_size: usize,

    /// Include the comments of tables and columns (on PostgreSQL as
    /// `@@comment` and `@comment`)
    #[arg(long)]
    pub comments: bool,
}

/// Output format for schema introspection
#[derive(ValueEnum, Debug, Clone, Copy, Default)]
pub enum OutputFormat {
    /// Prax schema format (.prax)
    #[default]
    Prax,
    /// JSON format
    Json,
    /// SQL DDL format
    Sql,
}

/// Arguments for `db seed`
#[derive(Args, Debug)]
pub struct DbSeedArgs {
    /// Path to seed file
    #[arg(short, long)]
    pub seed_file: Option<PathBuf>,

    /// Reset database before seeding
    #[arg(long)]
    pub reset: bool,

    /// Environment to run seed for (development, staging, production)
    #[arg(short, long, default_value = "development")]
    pub environment: String,

    /// Force seeding even if environment config says not to
    #[arg(short, long)]
    pub force: bool,
}

/// Arguments for `db execute`
#[derive(Args, Debug)]
pub struct DbExecuteArgs {
    /// SQL to execute
    #[arg(short, long)]
    pub sql: Option<String>,

    /// Path to SQL file
    #[arg(short, long)]
    pub file: Option<PathBuf>,

    /// Read SQL from stdin
    #[arg(long)]
    pub stdin: bool,

    /// Skip confirmation prompt
    #[arg(short = 'y', long)]
    pub force: bool,
}

// =============================================================================
// Import Command
// =============================================================================

/// Arguments for the `import` command
#[derive(Args, Debug)]
pub struct ImportArgs {
    /// Source ORM to import from
    #[arg(long, value_enum)]
    pub from: ImportSource,

    /// Input schema file path
    #[arg(short, long)]
    pub input: PathBuf,

    /// Output Prax schema file path
    #[arg(short, long)]
    pub output: Option<PathBuf>,

    /// Database provider for the imported schema
    #[arg(short = 'P', long)]
    pub provider: Option<DatabaseProvider>,

    /// Database connection URL for the imported schema
    #[arg(short, long)]
    pub url: Option<String>,

    /// Print to stdout instead of writing to file
    #[arg(long)]
    pub print: bool,

    /// Overwrite existing output file without prompting
    #[arg(short, long)]
    pub force: bool,
}

/// Source ORM for import
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportSource {
    /// Prisma schema (.prisma files)
    Prisma,
    /// Diesel schema (schema.rs files with table! macros)
    Diesel,
    /// SeaORM entity (entity files with DeriveEntityModel)
    SeaOrm,
}
