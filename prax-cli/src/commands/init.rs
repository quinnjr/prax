//! `prax init` command - Initialize a new Prax project.

use std::path::Path;

use crate::cli::{DatabaseProvider, InitArgs};
use crate::config::{
    CONFIG_FILE_NAME, Config, MIGRATIONS_DIR, PRAX_DIR, SCHEMA_DIR_PATH, SCHEMA_FILE_NAME,
    SCHEMA_FILE_PATH, SEEDS_DIR,
};
use crate::error::{CliError, CliResult};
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

    // Where the project's schema goes: `[schema] path` in the prax.toml
    // being replaced, prax/schema.prax, or the directory prax/schema/. One
    // that has a schema is kept (beside another, a new prax/schema.prax
    // would never be read, or be read in its place); else it is created.
    let configured_schema = Config::load(&config_path)
        .ok()
        .and_then(|config| config.schema.path);
    let (schema_file, existing_schema) =
        project_schema(&project_path, configured_schema.as_deref());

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
    config.schema.path = configured_schema;
    std::fs::write(&config_path, config_file(&config)?)?;

    output::step(3, 4, "Creating schema file...");

    let schema_path = project_path.join(&schema_file);
    if let Some(existing) = &existing_schema {
        if existing == SCHEMA_FILE_PATH {
            output::list_item(&format!("{SCHEMA_FILE_PATH} already exists: it is kept"));
        } else {
            output::list_item(&format!(
                "The project's schema is {existing}: {SCHEMA_FILE_PATH} is not created"
            ));
        }
    } else {
        if let Some(parent) = schema_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if args.no_example {
            create_minimal_schema(&schema_path, provider)?;
        } else {
            create_example_schema(&schema_path, provider)?;
        }
    }

    output::step(4, 4, "Creating .env file...");

    // Create or update .env, and keep it out of git.
    let env_path = project_path.join(".env");
    if !env_path.exists() {
        create_env_file(&env_path, provider, &db_url)?;
    } else if let Some(url) = &db_url {
        let update = add_database_url(&env_path, url)?;
        report_env_update(&env_path, &update);
    }
    ignore_env_file(&project_path.join(".gitignore"))?;

    output::newline();
    success("Project initialized successfully!");
    output::newline();

    // Print next steps
    output::section("Next steps");
    output::list_item(&format!(
        "Edit {} to define your schema",
        existing_schema.as_deref().unwrap_or(&schema_file)
    ));
    output::list_item("Set your DATABASE_URL in .env");
    output::list_item("Run `prax generate` to generate Rust code");
    output::list_item("Run `prax migrate dev` to create your first migration");
    output::newline();

    // Show file structure
    output::section("Created files");
    output::kv(CONFIG_FILE_NAME, "Prax configuration (project root)");
    output::kv(&format!("{}/", PRAX_DIR), "Prax directory");
    if existing_schema.is_none() {
        let shown = if schema_file == SCHEMA_FILE_PATH {
            format!("  {SCHEMA_FILE_NAME}")
        } else {
            schema_file.clone()
        };
        output::kv(&shown, "Database schema definition");
    }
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

/// The schema file `prax init` writes in `project`, and the schema the
/// project already has (then nothing is written). A directory without a
/// `.prax` file is no schema: a configured one gets a `schema.prax`.
fn project_schema(project: &Path, configured: Option<&Path>) -> (String, Option<String>) {
    // One that cannot be read may hold a schema.
    let has_schema = |dir: &Path| {
        dir.is_dir() && prax_schema::loader::discover(dir).map_or(true, |files| !files.is_empty())
    };
    let shown = |path: &Path| path.display().to_string();
    match configured {
        Some(path) => {
            let absolute = project.join(path);
            if absolute.is_file() || has_schema(&absolute) {
                (shown(path), Some(shown(path)))
            } else if !absolute.is_dir() && crate::schema_loader::is_prax_file_name(path) {
                (shown(path), None)
            } else {
                (shown(&path.join(SCHEMA_FILE_NAME)), None)
            }
        }
        None => {
            let file = SCHEMA_FILE_PATH.to_string();
            let existing = if project.join(SCHEMA_FILE_PATH).exists() {
                Some(file.clone())
            } else {
                has_schema(&project.join(SCHEMA_DIR_PATH)).then(|| format!("{SCHEMA_DIR_PATH}/"))
            };
            (file, existing)
        }
    }
}

/// Create an example schema file
fn create_example_schema(path: &Path, provider: DatabaseProvider) -> CliResult<()> {
    std::fs::write(path, example_schema(provider))?;
    Ok(())
}

/// Whether `content` is a schema `prax init` writes, unchanged (the
/// example or the minimal one, for any provider): `db pull` may replace
/// it without `--force`, as it holds nothing of the user's.
pub(crate) fn is_untouched_init_schema(content: &str) -> bool {
    [
        DatabaseProvider::Postgresql,
        DatabaseProvider::Mysql,
        DatabaseProvider::Sqlite,
    ]
    .into_iter()
    .any(|provider| content == example_schema(provider) || content == minimal_schema(provider))
}

/// The example schema `prax init` writes.
fn example_schema(provider: DatabaseProvider) -> &'static str {
    match provider {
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
    }
}

/// Create a minimal schema file (without examples)
fn create_minimal_schema(path: &Path, provider: DatabaseProvider) -> CliResult<()> {
    std::fs::write(path, minimal_schema(provider))?;
    Ok(())
}

/// The minimal schema (`prax init --no-example`).
fn minimal_schema(provider: DatabaseProvider) -> String {
    format!(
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
    )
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
        Some(url) => database_url_line(url)?,
        None => format!("# DATABASE_URL={default_url}"),
    };

    let content = format!(
        r#"# Database connection URL (prax.toml's url = "${{DATABASE_URL}}" reads it;
# a DATABASE_URL set in the environment wins). Keep this file out of git.
# A value in single quotes is taken literally. Unquoted and double-quoted
# values expand $VAR and ${{VAR}} (an unset one becomes empty) and treat \ as
# an escape, so quote a URL whose password has $, \, ', ", # or a space.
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

/// `value` written as a `.env` value that reads back exactly: in single
/// quotes (taken literally) when it allows, otherwise in double quotes with
/// `\`, `"` and `$` escaped. Single quotes cannot hold a `'`, and a `\`
/// right before the closing quote would escape it.
fn dotenv_quote(value: &str) -> CliResult<String> {
    if value.contains(['\n', '\r']) {
        return Err(CliError::Config(
            "the database URL contains a line break, which .env cannot hold".to_string(),
        ));
    }
    if !value.contains('\'') && !value.ends_with('\\') {
        return Ok(format!("'{value}'"));
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for c in value.chars() {
        if matches!(c, '\\' | '"' | '$') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    Ok(quoted)
}

/// The `.env` line setting DATABASE_URL to `url`, quoted so it reads back
/// exactly.
fn database_url_line(url: &str) -> CliResult<String> {
    Ok(format!("DATABASE_URL={}", dotenv_quote(url)?))
}

/// What [`add_database_url`] did to an existing `.env`.
#[derive(Debug, PartialEq, Eq)]
enum EnvUpdate {
    /// DATABASE_URL was not set: a line was appended.
    Added,
    /// An empty `DATABASE_URL=` line was replaced.
    Replaced,
    /// DATABASE_URL is already set to the URL.
    Unchanged,
    /// DATABASE_URL is set to another URL (as read): left alone.
    /// `unquoted_same` says the line holds the URL as written but unquoted,
    /// so it reads differently.
    Differs {
        line: Option<usize>,
        unquoted_same: bool,
    },
    /// A DATABASE_URL line does not parse: left alone.
    Unparseable { line: Option<usize> },
}

/// Set DATABASE_URL to `url` in an existing `.env`, unless it already sets
/// it (then it is left alone; see [`EnvUpdate`]). Never adds a second
/// DATABASE_URL line.
fn add_database_url(path: &Path, url: &str) -> CliResult<EnvUpdate> {
    let line = database_url_line(url)?;
    let file = crate::env::read_dotenv(path).unwrap_or_default();
    if let Some(issue) = file
        .issues
        .iter()
        .find(|i| i.key.as_deref() == Some("DATABASE_URL"))
    {
        return Ok(EnvUpdate::Unparseable { line: issue.line });
    }
    let existing = file.entries.iter().rev().find(|e| e.key == "DATABASE_URL");
    let mut content = std::fs::read_to_string(path)?;
    match existing {
        Some(entry) if entry.value == url => Ok(EnvUpdate::Unchanged),
        Some(entry) if entry.value.is_empty() => {
            // Replace the empty assignment in place (a one-line one; a
            // multi-line empty value is left alone).
            let index = entry.line.map(|l| l - 1);
            let mut lines: Vec<&str> = content.split_inclusive('\n').collect();
            match index {
                Some(i) if !entry.raw.contains('\n') && i < lines.len() => {
                    let ending = if lines[i].ends_with("\r\n") {
                        "\r\n"
                    } else if lines[i].ends_with('\n') {
                        "\n"
                    } else {
                        ""
                    };
                    let replacement = format!("{line}{ending}");
                    lines[i] = &replacement;
                    std::fs::write(path, lines.concat())?;
                    Ok(EnvUpdate::Replaced)
                }
                _ => Ok(EnvUpdate::Differs {
                    line: entry.line,
                    unquoted_same: false,
                }),
            }
        }
        Some(entry) => {
            let written = entry
                .raw
                .trim_start()
                .trim_start_matches("export ")
                .trim_start()
                .strip_prefix("DATABASE_URL")
                .map(|rest| rest.trim_start().trim_start_matches('=').trim());
            Ok(EnvUpdate::Differs {
                line: entry.line,
                unquoted_same: written == Some(url),
            })
        }
        None => {
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(&line);
            content.push('\n');
            std::fs::write(path, content)?;
            Ok(EnvUpdate::Added)
        }
    }
}

/// Tell the user what [`add_database_url`] did to `path`, when it did not
/// write the URL as asked.
fn report_env_update(path: &Path, update: &EnvUpdate) {
    let at = |line: &Option<usize>| match line {
        Some(line) => format!("{}:{line}", path.display()),
        None => path.display().to_string(),
    };
    match update {
        EnvUpdate::Added | EnvUpdate::Replaced | EnvUpdate::Unchanged => {}
        EnvUpdate::Differs {
            line,
            unquoted_same: true,
        } => output::warn(&format!(
            "{} already sets DATABASE_URL to this URL, but unquoted, so its $, \\ or quotes \
             are expanded and it reads as a different URL; left unchanged (the URL given \
             with -u was not written). Quote it there: single quotes keep it literal.",
            at(line)
        )),
        EnvUpdate::Differs { line, .. } => output::warn(&format!(
            "{} already sets DATABASE_URL; left unchanged (the URL given with -u was \
             not written). Edit it there to use the new URL.",
            at(line)
        )),
        EnvUpdate::Unparseable { line } => output::warn(&format!(
            "{} sets DATABASE_URL, but the line cannot be parsed; left unchanged (the URL \
             given with -u was not written, and no second DATABASE_URL line was added). \
             Fix that line: single quotes keep a URL literal.",
            at(line)
        )),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// URLs whose password holds characters `.env` would otherwise expand,
    /// escape or choke on.
    const TRICKY_URLS: &[&str] = &[
        "postgres://u:pa$word@h:5432/d",
        "postgres://u:pa${HOME}x@h/d",
        "postgres://u:pa\\ss@h/d",
        "postgres://u:ends-with\\",
        "postgres://u:it's@h/d",
        "postgres://u:say\"hi\"@h/d",
        "postgres://u:hash#tag@h/d",
        "postgres://u:with space@h/d",
        "postgres://u:a'$b\\\"c# d\\@h/d",
        "postgres://u:plain@h/d",
    ];

    /// Every URL `prax init -u` writes to a new `.env` reads back exactly.
    /// Only a schema `prax init` writes, byte for byte, is its untouched
    /// template: any edit makes it the user's.
    #[test]
    fn an_untouched_init_schema_is_recognised_exactly() {
        for provider in [
            DatabaseProvider::Postgresql,
            DatabaseProvider::Mysql,
            DatabaseProvider::Sqlite,
        ] {
            let example = example_schema(provider);
            let minimal = minimal_schema(provider);
            assert!(is_untouched_init_schema(example));
            assert!(is_untouched_init_schema(&minimal));
            assert!(!is_untouched_init_schema(&format!(
                "{example}\nmodel A {{\n  id Int @id\n}}\n"
            )));
            assert!(!is_untouched_init_schema(
                &minimal.replace("// Add your models here\n", "")
            ));
            assert!(!is_untouched_init_schema(&format!("{minimal} ")));
        }
        assert!(!is_untouched_init_schema(""));
    }

    #[test]
    fn a_new_env_file_round_trips_the_url() {
        for url in TRICKY_URLS {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(".env");
            create_env_file(&path, DatabaseProvider::Postgresql, &Some(url.to_string())).unwrap();
            let file = crate::env::read_dotenv(&path).unwrap();
            assert!(file.issues.is_empty(), "{url}: {:?}", file.issues);
            assert_eq!(file.value("DATABASE_URL"), Some(*url), "{url}");
        }
    }

    /// Adding the URL to an existing `.env` round-trips it too, and a second
    /// run leaves the file alone.
    #[test]
    fn an_added_url_round_trips_and_is_not_added_twice() {
        for url in TRICKY_URLS {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(".env");
            std::fs::write(&path, "OTHER=1").unwrap();
            assert_eq!(add_database_url(&path, url).unwrap(), EnvUpdate::Added);
            assert_eq!(add_database_url(&path, url).unwrap(), EnvUpdate::Unchanged);
            let content = std::fs::read_to_string(&path).unwrap();
            assert_eq!(content.matches("DATABASE_URL=").count(), 1, "{content}");
            assert!(content.starts_with("OTHER=1\n"), "{content}");
            assert_eq!(
                crate::env::dotenv_var(&path, "DATABASE_URL").as_deref(),
                Some(*url)
            );
        }
    }

    /// A DATABASE_URL line that does not parse is reported, never shadowed
    /// by a second line.
    #[test]
    fn an_unparseable_database_url_line_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        let original = "A=1\nDATABASE_URL=postgres://u:pa\\ss@h/d\n";
        std::fs::write(&path, original).unwrap();
        assert_eq!(
            add_database_url(&path, "postgres://u:x@h/d").unwrap(),
            EnvUpdate::Unparseable { line: Some(2) }
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    /// The URL as written but unquoted reads as another URL: reported as
    /// such, not rewritten and not duplicated.
    #[test]
    fn an_unquoted_copy_of_the_url_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        let url = "postgres://u:pa$word@h/d";
        let original = format!("DATABASE_URL={url}\n");
        std::fs::write(&path, &original).unwrap();
        assert_eq!(
            add_database_url(&path, url).unwrap(),
            EnvUpdate::Differs {
                line: Some(1),
                unquoted_same: true
            }
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::write(&path, "X=1\nDATABASE_URL='postgres://other@h/d'\n").unwrap();
        assert_eq!(
            add_database_url(&path, url).unwrap(),
            EnvUpdate::Differs {
                line: Some(2),
                unquoted_same: false
            }
        );
    }

    /// An empty `DATABASE_URL=` is replaced in place.
    #[test]
    fn an_empty_database_url_is_replaced_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        std::fs::write(&path, "A=1\nDATABASE_URL=\nB=2\n").unwrap();
        assert_eq!(
            add_database_url(&path, "postgres://u:p$w@h/d").unwrap(),
            EnvUpdate::Replaced
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "A=1\nDATABASE_URL='postgres://u:p$w@h/d'\nB=2\n"
        );
    }

    /// The `.env` header explains quoting and `$VAR` expansion.
    #[test]
    fn the_env_header_documents_quoting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        create_env_file(&path, DatabaseProvider::Postgresql, &None).unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.contains("single quotes is taken literally"),
            "{content}"
        );
        assert!(content.contains("expand $VAR"), "{content}");
    }
}
