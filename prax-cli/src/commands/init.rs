//! `prax init` command - Initialize a new Prax project.

use std::path::Path;

use crate::cli::{DatabaseProvider, InitArgs};
use crate::config::{
    CONFIG_FILE_NAME, Config, MIGRATIONS_DIR, PRAX_DIR, SCHEMA_FILE_NAME, SCHEMA_FILE_PATH,
    SEEDS_DIR,
};
use crate::error::CliResult;
use crate::output::{self, confirm, input, select, success};

/// Run the init command
pub async fn run(args: InitArgs) -> CliResult<()> {
    output::header("Initialize Prax Project");

    let project_path = args
        .path
        .canonicalize()
        .unwrap_or_else(|_| args.path.clone());

    // Check if already initialized
    let config_path = project_path.join(CONFIG_FILE_NAME);
    if config_path.exists() {
        output::warn(&format!(
            "Project already initialized. {} exists.",
            CONFIG_FILE_NAME
        ));

        if !args.yes && !confirm("Reinitialize project?") {
            return Ok(());
        }
    }

    // Get database provider
    let provider = if args.yes {
        args.provider
    } else {
        let providers = ["PostgreSQL", "MySQL", "SQLite"];
        let selection = select("Select database provider:", &providers);
        match selection {
            Some(0) => DatabaseProvider::Postgresql,
            Some(1) => DatabaseProvider::Mysql,
            Some(2) => DatabaseProvider::Sqlite,
            _ => args.provider,
        }
    };

    // Get database URL
    let db_url = if args.yes {
        args.url
    } else {
        let default_url = match provider {
            DatabaseProvider::Postgresql => "postgresql://user:password@localhost:5432/mydb",
            DatabaseProvider::Mysql => "mysql://user:password@localhost:3306/mydb",
            DatabaseProvider::Sqlite => "file:./dev.db",
        };
        let prompt = format!("Database URL [{}] (or leave empty to use env)", default_url);
        let url = input(&prompt);
        if url.as_ref().map(|s| s.is_empty()).unwrap_or(true) {
            None
        } else {
            url
        }
    };

    output::newline();
    output::step(1, 4, "Creating project structure...");

    // Create directories
    create_project_structure(&project_path)?;

    output::step(2, 4, "Creating configuration file...");

    // Create config
    // The URL (and its password) goes in .env, never in prax.toml, which
    // only references it.
    let mut config = Config::default_for_provider(&provider.to_string());
    config.database.url = Some(DATABASE_URL_REFERENCE.to_string());
    std::fs::write(&config_path, config_file(&config)?)?;

    output::step(3, 4, "Creating schema file...");

    // Create schema file in prax/ directory
    let schema_path = project_path.join(SCHEMA_FILE_PATH);
    if !args.no_example {
        create_example_schema(&schema_path, provider)?;
    } else {
        create_minimal_schema(&schema_path, provider)?;
    }

    output::step(4, 4, "Creating .env file...");

    // Create or update .env, and keep it out of git.
    let env_path = project_path.join(".env");
    if !env_path.exists() {
        create_env_file(&env_path, provider, &db_url)?;
    } else if let Some(url) = &db_url {
        add_database_url(&env_path, url)?;
    }
    ignore_env_file(&project_path.join(".gitignore"))?;

    output::newline();
    success("Project initialized successfully!");
    output::newline();

    // Print next steps
    output::section("Next steps");
    output::list_item(&format!("Edit {} to define your schema", SCHEMA_FILE_PATH));
    output::list_item("Set your DATABASE_URL in .env");
    output::list_item("Run `prax generate` to generate Rust code");
    output::list_item("Run `prax migrate dev` to create your first migration");
    output::newline();

    // Show file structure
    output::section("Created files");
    output::kv(CONFIG_FILE_NAME, "Prax configuration (project root)");
    output::kv(&format!("{}/", PRAX_DIR), "Prax directory");
    output::kv(
        &format!("  {}", SCHEMA_FILE_NAME),
        "Database schema definition",
    );
    output::kv("  migrations/", "Migration files");
    output::kv("  seeds/", "Seed files");
    output::kv(".env", "Environment variables");

    Ok(())
}

/// The commented `[migrate]` table `prax init` writes: every key is
/// optional, so each is shown commented out with its default.
const MIGRATE_TEMPLATE: &str = r#"# Migration runtime (`prax migrate dev`, `deploy`, `status`, `rollback`, ...).
# Every key is optional; uncomment one to change its default. The event log
# table is always `_prax_migrations`, in `schema`.
[migrate]
# schema = "public"          # schema holding the event log (default:
#                            # [migrations].schema, then "public")
# lock_key = 42424242        # advisory lock key (i64) serialising deploys
# lock_timeout_ms = 5000     # per-statement lock_timeout, 1..=2147483647
#                            # (env PRAX_MIGRATE_LOCK_TIMEOUT_MS overrides)
# lock_retries = 9           # retries after a lock timeout
#                            # (env PRAX_MIGRATE_LOCK_RETRIES overrides)
# lock_backoff_ms = 4000     # pause between retries, in milliseconds

# Take over a legacy migration tracking table on the first deploy:
# [migrate.adopt]
# legacy_table = "schema_migrations"                  # the legacy table
# key_column = "version"                              # one row per applied migration
# rename_to = "_prax_migrations_legacy"               # its name after adoption
# expected_entries_file = "prax/legacy_migrations.txt" # expected keys, one per line
# baseline = "20260101000000_baseline"                # migration recorded as adopted
# legacy_objects = [{ trigger = "t", table = "users" }] # tolerated until drop_legacy
#
# The baseline migration (the first one, describing the schema the legacy
# tool built; it is recorded as adopted, never run) must say so in its
# manifest, e.g. prax/migrations/20260101000000_baseline/migration.toml:
#
#     baseline = true
#
#     [[steps]]
#     sql = "up.sql"
"#;

/// The prax.toml `prax init` writes: `config`, with the `[migrate]` table
/// documented in comments.
fn config_file(config: &Config) -> CliResult<String> {
    let body = toml::to_string_pretty(config)?;
    // `[migrate]` serializes last, empty: replace it with the documented one.
    let body = body.trim_end();
    let body = body.strip_suffix("[migrate]").unwrap_or(body).trim_end();
    Ok(format!("{body}\n\n{MIGRATE_TEMPLATE}"))
}

/// Create the project directory structure
fn create_project_structure(path: &Path) -> CliResult<()> {
    // Create prax directory
    let prax_path = path.join(PRAX_DIR);
    std::fs::create_dir_all(&prax_path)?;

    // Create migrations directory inside prax/
    let migrations_path = path.join(MIGRATIONS_DIR);
    std::fs::create_dir_all(&migrations_path)?;

    // Create .gitkeep in migrations
    let gitkeep_path = migrations_path.join(".gitkeep");
    std::fs::write(gitkeep_path, "")?;

    // Create seeds directory inside prax/
    let seeds_path = path.join(SEEDS_DIR);
    std::fs::create_dir_all(&seeds_path)?;

    // Create .gitkeep in seeds
    let seeds_gitkeep_path = seeds_path.join(".gitkeep");
    std::fs::write(seeds_gitkeep_path, "")?;

    Ok(())
}

/// Create an example schema file
fn create_example_schema(path: &Path, provider: DatabaseProvider) -> CliResult<()> {
    let schema = match provider {
        DatabaseProvider::Postgresql => {
            r#"// Prax Schema File
// Learn more at https://prax.dev/docs/schema

// Database connection
datasource db {
    provider = "postgresql"
    url      = env("DATABASE_URL")
}

// Client generator
generator client {
    provider = "prax-client-rust"
    output   = "./src/generated"
}

// =============================================================================
// Example Models
// =============================================================================

/// A user in the system
model User {
    id        Int      @id @auto
    email     String   @unique
    name      String?
    password  String   @writeonly
    role      Role     @default(USER)
    posts     Post[]
    profile   Profile?
    createdAt DateTime @default(now()) @map("created_at")
    updatedAt DateTime @updatedAt @map("updated_at")

    @@map("users")
    @@index([email])
}

/// User profile with additional information
model Profile {
    id     Int     @id @auto
    bio    String?
    avatar String?
    user   User    @relation(fields: [userId], references: [id], onDelete: Cascade)
    userId Int     @unique @map("user_id")

    @@map("profiles")
}

/// A blog post
model Post {
    id        Int        @id @auto
    title     String
    content   String?
    published Boolean    @default(false)
    author    User       @relation(fields: [authorId], references: [id])
    authorId  Int        @map("author_id")
    tags      PostTag[]
    createdAt DateTime   @default(now()) @map("created_at")
    updatedAt DateTime   @updatedAt @map("updated_at")

    @@map("posts")
    @@index([authorId])
    @@index([published])
}

/// Tags for posts
model Tag {
    id    Int       @id @auto
    name  String    @unique
    posts PostTag[]

    @@map("tags")
}

/// Which tags a post has: an explicit join model for the many-to-many
/// relation between Post and Tag
model PostTag {
    post   Post @relation(fields: [postId], references: [id], onDelete: Cascade)
    postId Int  @map("post_id")
    tag    Tag  @relation(fields: [tagId], references: [id], onDelete: Cascade)
    tagId  Int  @map("tag_id")

    @@id([postId, tagId])
    @@map("post_tags")
    @@index([tagId])
}

/// User roles
enum Role {
    USER
    ADMIN
    MODERATOR
}
"#
        }
        DatabaseProvider::Mysql => {
            r#"// Prax Schema File
// Learn more at https://prax.dev/docs/schema

datasource db {
    provider = "mysql"
    url      = env("DATABASE_URL")
}

generator client {
    provider = "prax-client-rust"
    output   = "./src/generated"
}

/// A user in the system
model User {
    id        Int      @id @auto
    email     String   @unique @db.VarChar(255)
    name      String?  @db.VarChar(100)
    createdAt DateTime @default(now()) @map("created_at")
    updatedAt DateTime @updatedAt @map("updated_at")

    @@map("users")
}
"#
        }
        DatabaseProvider::Sqlite => {
            r#"// Prax Schema File
// Learn more at https://prax.dev/docs/schema

datasource db {
    provider = "sqlite"
    url      = env("DATABASE_URL")
}

generator client {
    provider = "prax-client-rust"
    output   = "./src/generated"
}

/// A user in the system
model User {
    id        Int      @id @auto
    email     String   @unique
    name      String?
    createdAt DateTime @default(now()) @map("created_at")
    updatedAt DateTime @updatedAt @map("updated_at")

    @@map("users")
}
"#
        }
    };

    std::fs::write(path, schema)?;
    Ok(())
}

/// Create a minimal schema file (without examples)
fn create_minimal_schema(path: &Path, provider: DatabaseProvider) -> CliResult<()> {
    let schema = format!(
        r#"// Prax Schema File
// Learn more at https://prax.dev/docs/schema

datasource db {{
    provider = "{}"
    url      = env("DATABASE_URL")
}}

generator client {{
    provider = "prax-client-rust"
    output   = "./src/generated"
}}

// Add your models here
"#,
        provider
    );

    std::fs::write(path, schema)?;
    Ok(())
}

/// What `prax init` writes as prax.toml's `[database] url`: the URL itself
/// lives in `.env` (or the environment).
const DATABASE_URL_REFERENCE: &str = "${DATABASE_URL}";

/// Create .env file. Without a URL, DATABASE_URL is left commented out (an
/// example), so commands say it is not set instead of trying the example.
fn create_env_file(path: &Path, provider: DatabaseProvider, url: &Option<String>) -> CliResult<()> {
    let default_url = match provider {
        DatabaseProvider::Postgresql => "postgresql://user:password@localhost:5432/mydb",
        DatabaseProvider::Mysql => "mysql://user:password@localhost:3306/mydb",
        DatabaseProvider::Sqlite => "file:./dev.db",
    };

    let line = match url.as_deref() {
        Some(url) => format!("DATABASE_URL={url}"),
        None => format!("# DATABASE_URL={default_url}"),
    };

    let content = format!(
        r#"# Database connection URL (prax.toml's url = "${{DATABASE_URL}}" reads it;
# a DATABASE_URL set in the environment wins). Keep this file out of git.
{}

# Shadow database for migrations (optional, PostgreSQL/MySQL only)
# SHADOW_DATABASE_URL=

# Direct database URL (bypasses connection pooling)
# DIRECT_URL=
"#,
        line
    );

    std::fs::write(path, content)?;
    Ok(())
}

/// Add `DATABASE_URL=<url>` to an existing `.env`, unless it already sets
/// DATABASE_URL: then it is left alone, with a warning if it differs.
fn add_database_url(path: &Path, url: &str) -> CliResult<()> {
    if let Some(existing) = crate::env::dotenv_var(path, "DATABASE_URL") {
        if existing != url {
            output::warn(&format!(
                "{} already sets DATABASE_URL; left unchanged (the URL given with -u was \
                 not written). Edit it there to use the new URL.",
                path.display()
            ));
        }
        return Ok(());
    }
    let mut content = std::fs::read_to_string(path)?;
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(&format!("DATABASE_URL={url}\n"));
    std::fs::write(path, content)?;
    Ok(())
}

/// Make sure the `.gitignore` at `path` ignores `.env` (it holds the
/// database password), creating the file if needed.
fn ignore_env_file(path: &Path) -> CliResult<()> {
    let mut content = if path.exists() {
        std::fs::read_to_string(path)?
    } else {
        String::new()
    };
    if content
        .lines()
        .any(|l| matches!(l.trim(), ".env" | "/.env" | ".env*" | "*.env"))
    {
        return Ok(());
    }
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str(".env\n");
    std::fs::write(path, content)?;
    Ok(())
}
