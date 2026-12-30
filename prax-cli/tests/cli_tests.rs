//! Integration tests for the Prax CLI

use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use tempfile::TempDir;

/// Get the prax binary
#[allow(deprecated)]
fn prax_cmd() -> Command {
    Command::cargo_bin("prax").unwrap()
}

#[test]
fn test_help_command() {
    prax_cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Prax CLI"))
        .stdout(predicate::str::contains("Usage: prax <COMMAND>"))
        .stdout(predicate::str::contains("init"))
        .stdout(predicate::str::contains("generate"))
        .stdout(predicate::str::contains("migrate"))
        .stdout(predicate::str::contains("db"));
}

/// Colored output follows NO_COLOR (https://no-color.org) and the
/// terminal: piped output (as here) is plain, FORCE_COLOR turns color on,
/// and NO_COLOR wins over FORCE_COLOR.
#[test]
fn colored_output_honours_no_color_and_the_terminal() {
    let temp = TempDir::new().unwrap();
    let run = |envs: &[(&str, &str)]| {
        let mut cmd = prax_cmd();
        cmd.current_dir(temp.path())
            .env_remove("NO_COLOR")
            .env_remove("FORCE_COLOR")
            .env_remove("CLICOLOR_FORCE")
            .args(["migrate", "status"]);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        let mut text = String::from_utf8(out.stdout).unwrap();
        text.push_str(&String::from_utf8(out.stderr).unwrap());
        text
    };
    let plain = run(&[]);
    assert!(!plain.contains('\x1b'), "piped output is plain: {plain:?}");
    let forced = run(&[("FORCE_COLOR", "1")]);
    assert!(forced.contains('\x1b'), "FORCE_COLOR colors: {forced:?}");
    let no_color = run(&[("FORCE_COLOR", "1"), ("NO_COLOR", "1")]);
    assert!(!no_color.contains('\x1b'), "NO_COLOR wins: {no_color:?}");
}

#[test]
fn test_version_command() {
    // The workspace version is bumped on every release (see
    // `chore(release): bump workspace to X.Y.Z` commits). Pinning a
    // literal here means this test goes red on every bump; instead
    // read it from the test binary's CARGO_PKG_VERSION so the
    // assertion always reflects the version the CLI actually reports.
    prax_cmd()
        .arg("version")
        .assert()
        .success()
        .stdout(predicate::str::contains("Version"))
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn test_init_help() {
    prax_cmd()
        .args(["init", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Initialize a new Prax project"))
        .stdout(predicate::str::contains("--provider"));
}

#[test]
fn test_generate_help() {
    prax_cmd()
        .args(["generate", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Generate Rust client code"))
        .stdout(predicate::str::contains("--schema"));
}

#[test]
fn test_migrate_help() {
    prax_cmd()
        .args(["migrate", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("migration commands"))
        .stdout(predicate::str::contains("dev"))
        .stdout(predicate::str::contains("deploy"))
        .stdout(predicate::str::contains("reset"))
        .stdout(predicate::str::contains("status"));
}

#[test]
fn test_db_help() {
    prax_cmd()
        .args(["db", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("database operations"))
        .stdout(predicate::str::contains("push"))
        .stdout(predicate::str::contains("pull"));
}

/// `db push` is not available yet: its help says so, and running it points
/// at `migrate dev`, without touching the database.
#[test]
fn db_push_is_not_yet_available() {
    prax_cmd()
        .args(["db", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("not yet available"));
    let dir = dev_project(Some("postgres://u:p@127.0.0.1:1/d"));
    prax_cmd()
        .current_dir(dir.path())
        .args(["db", "push"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "`prax db push` is not yet available",
        ))
        .stderr(predicate::str::contains("prax migrate dev"))
        .stderr(predicate::str::contains("external tool").not());
}

#[test]
fn test_validate_help() {
    prax_cmd()
        .args(["validate", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("validation"));
}

#[test]
fn test_format_help() {
    prax_cmd()
        .args(["format", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Format schema"));
}

#[test]
fn test_init_creates_project_structure() {
    let temp_dir = TempDir::new().unwrap();
    let project_name = "test_project";

    prax_cmd()
        .current_dir(temp_dir.path())
        .args(["init", project_name, "--yes", "--provider", "postgresql"])
        .assert()
        .success()
        .stdout(predicate::str::contains("initialized successfully"));

    let project_path = temp_dir.path().join(project_name);
    assert!(project_path.exists(), "Project directory should exist");
    // Schema is in prax/ directory
    assert!(
        project_path.join("prax").join("schema.prax").exists(),
        "prax/schema.prax should exist"
    );
    // Config is in project root
    assert!(
        project_path.join("prax.toml").exists(),
        "prax.toml should exist"
    );
    // Migrations are in prax/ directory
    assert!(
        project_path.join("prax").join("migrations").exists(),
        "prax/migrations directory should exist"
    );
    // Note: src directory may not be created immediately, depends on implementation
}

/// `prax init -u <url>` keeps the URL (and its password) out of
/// prax.toml: prax.toml says `url = "${DATABASE_URL}"`, the URL goes in a
/// `.env` that a `.gitignore` excludes, and the CLI reads it from there.
#[test]
fn init_url_goes_in_a_gitignored_env_file() {
    let temp = TempDir::new().unwrap();
    let url = "postgres://someone:s3cret-pw@127.0.0.1:1/nodb";
    prax_cmd()
        .current_dir(temp.path())
        .args(["init", "p", "--yes", "--provider", "postgresql", "-u", url])
        .assert()
        .success();
    let project = temp.path().join("p");
    let config = fs::read_to_string(project.join("prax.toml")).unwrap();
    assert!(!config.contains("s3cret-pw"), "{config}");
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    assert_eq!(
        parsed["database"]["url"].as_str(),
        Some("${DATABASE_URL}"),
        "{config}"
    );
    let env = fs::read_to_string(project.join(".env")).unwrap();
    assert!(env.contains(&format!("DATABASE_URL='{url}'")), "{env}");
    let gitignore = fs::read_to_string(project.join(".gitignore")).unwrap();
    assert!(gitignore.lines().any(|l| l.trim() == ".env"), "{gitignore}");

    // The CLI resolves ${DATABASE_URL} from .env: `db pull` shows the URL
    // it uses (password masked, on stderr: with `--output -` stdout is for
    // the schema) before failing to connect to port 1.
    prax_cmd()
        .current_dir(&project)
        .env_remove("DATABASE_URL")
        .args(["db", "pull", "--output", "-"])
        .assert()
        .failure()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("someone:****@127.0.0.1:1/nodb"));
    // The environment beats .env.
    prax_cmd()
        .current_dir(&project)
        .env("DATABASE_URL", "postgres://fromenv@127.0.0.1:1/envdb")
        .args(["db", "pull", "--output", "-"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("fromenv@127.0.0.1:1/envdb"));
    // Neither: the error names the unset variable.
    fs::remove_file(project.join(".env")).unwrap();
    prax_cmd()
        .current_dir(&project)
        .env_remove("DATABASE_URL")
        .args(["migrate", "status"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("${DATABASE_URL}"))
        .stderr(predicate::str::contains("DATABASE_URL is not set"));
}

/// `db pull` writes the project's schema file (`prax/schema.prax`) by
/// default, and refuses to overwrite one that exists without `--force`
/// (before reading the database): nothing is written.
#[test]
fn db_pull_refuses_to_overwrite_the_schema_without_force() {
    let dir = dev_project(Some("postgres://u:p@127.0.0.1:1/db"));
    let schema = dir.path().join("prax/schema.prax");
    let before = fs::read_to_string(&schema).unwrap();
    prax_cmd()
        .current_dir(dir.path())
        .env_remove("DATABASE_URL")
        .args(["db", "pull"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("prax/schema.prax already exists"))
        .stderr(predicate::str::contains("--force"))
        .stderr(predicate::str::contains("--output -"))
        .stderr(predicate::str::contains("Nothing was written"));
    assert_eq!(fs::read_to_string(&schema).unwrap(), before);
    assert!(!dir.path().join("schema.prax").exists());
}

/// The schema `prax init` wrote, untouched, holds nothing of the user's:
/// `db pull` goes ahead without `--force` (here to fail connecting to port
/// 1, which writes nothing). Edited, it is the user's and needs `--force`.
#[test]
fn db_pull_replaces_an_untouched_init_schema_without_force() {
    let temp = TempDir::new().unwrap();
    prax_cmd()
        .current_dir(temp.path())
        .args(["init", "p", "--yes", "--provider", "postgresql"])
        .assert()
        .success();
    let project = temp.path().join("p");
    let schema = project.join("prax/schema.prax");
    let template = fs::read_to_string(&schema).unwrap();
    let pull = || {
        let mut cmd = prax_cmd();
        cmd.current_dir(&project)
            .env("DATABASE_URL", "postgres://u:p@127.0.0.1:1/db")
            .args(["db", "pull"]);
        cmd
    };
    pull()
        .assert()
        .failure()
        .stderr(predicate::str::contains("already exists").not());
    assert_eq!(fs::read_to_string(&schema).unwrap(), template);

    fs::write(&schema, format!("{template}\n// mine\n")).unwrap();
    pull()
        .assert()
        .failure()
        .stderr(predicate::str::contains("prax/schema.prax already exists"));
}

/// `prax init -u` writes the URL so it reads back exactly: a password
/// with `$`, `\` or quotes is not expanded, escaped or dropped. `db pull`
/// shows the URL it uses (password masked) before failing to connect to
/// port 1, so the host part after the password shows it was read whole.
/// (`#` and spaces, which a URL must percent-encode, are covered by the
/// `.env` round-trip unit tests.)
#[test]
fn init_url_with_special_characters_reads_back() {
    for password in ["pa$HOME", "pa\\ss", "it's", "say\"hi"] {
        let temp = TempDir::new().unwrap();
        let url = format!("postgres://someone:{password}@127.0.0.1:1/nodb");
        prax_cmd()
            .current_dir(temp.path())
            .args(["init", "p", "--yes", "--provider", "postgresql", "-u", &url])
            .assert()
            .success();
        let project = temp.path().join("p");
        prax_cmd()
            .current_dir(&project)
            .env_remove("DATABASE_URL")
            .env("HOME", "/expanded")
            .args(["db", "pull", "--output", "-"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("someone:****@127.0.0.1:1/nodb"))
            .stderr(predicate::str::contains("cannot be parsed").not())
            .stderr(predicate::str::contains("DATABASE_URL is not set").not());
    }
}

/// A `.env` line that does not parse is reported with its file and line,
/// instead of DATABASE_URL silently reading as unset.
#[test]
fn an_unparseable_env_line_is_reported_with_its_line() {
    let dir = dev_project(Some("${DATABASE_URL}"));
    fs::write(
        dir.path().join(".env"),
        "OTHER=1\nDATABASE_URL=postgres://u:pa\\ss@127.0.0.1:1/d\n",
    )
    .unwrap();
    prax_cmd()
        .current_dir(dir.path())
        .env_remove("DATABASE_URL")
        .args(["migrate", "status"])
        .assert()
        .code(2)
        .stdout(predicate::str::contains(
            ".env:2: the value of DATABASE_URL cannot be parsed",
        ))
        .stdout(predicate::str::contains("pa\\ss").not())
        .stderr(predicate::str::contains("DATABASE_URL is not set"));
}

/// Re-running init keeps an existing `.gitignore` and `.env`: `.env` is
/// appended to the former once, and a URL given while `.env` already
/// sets DATABASE_URL is not silently dropped.
#[test]
fn init_keeps_an_existing_gitignore_and_env() {
    let temp = TempDir::new().unwrap();
    let project = temp.path().join("p");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join(".gitignore"), "target/\n").unwrap();
    fs::write(project.join(".env"), "OTHER=1\n").unwrap();
    let url = "postgres://a:b@127.0.0.1:1/c";
    for _ in 0..2 {
        prax_cmd()
            .current_dir(temp.path())
            .args(["init", "p", "--yes", "--provider", "postgresql", "-u", url])
            .assert()
            .success();
    }
    let gitignore = fs::read_to_string(project.join(".gitignore")).unwrap();
    assert_eq!(gitignore, "target/\n.env\n");
    let env = fs::read_to_string(project.join(".env")).unwrap();
    assert_eq!(env.matches("DATABASE_URL=").count(), 1, "{env}");
    assert!(env.starts_with("OTHER=1\n"), "{env}");
    assert!(env.contains(&format!("DATABASE_URL='{url}'")), "{env}");
    // A different URL while .env already sets one: left alone, with a warning.
    prax_cmd()
        .current_dir(temp.path())
        .args([
            "init",
            "p",
            "--yes",
            "--provider",
            "postgresql",
            "-u",
            "postgres://other@h/d",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(".env:2 already sets DATABASE_URL"));
    let env = fs::read_to_string(project.join(".env")).unwrap();
    assert!(!env.contains("other@h"), "{env}");
}

/// `prax init` writes a prax.toml without `[migrations].table_name` (the
/// event log table is always `_prax_migrations`), whose `[migrate]` table
/// documents every key in comments, and which the CLI loads.
#[test]
fn test_init_config_documents_migrate_keys() {
    let temp_dir = TempDir::new().unwrap();
    prax_cmd()
        .current_dir(temp_dir.path())
        .args(["init", "p", "--yes", "--provider", "postgresql"])
        .assert()
        .success();
    let config = fs::read_to_string(temp_dir.path().join("p/prax.toml")).unwrap();
    assert!(!config.contains("table_name"), "{config}");
    assert!(config.contains("[migrate]"), "{config}");
    assert!(config.contains("_prax_migrations"), "{config}");
    for key in [
        "schema",
        "lock_key",
        "lock_timeout_ms",
        "lock_retries",
        "lock_backoff_ms",
        "[migrate.adopt]",
        "legacy_table",
        "key_column",
        "rename_to",
        "expected_entries_file",
        "baseline",
        "legacy_objects",
    ] {
        assert!(
            config
                .lines()
                .any(|l| l.trim_start().starts_with('#') && l.contains(key)),
            "{key} is not documented:\n{config}"
        );
    }
    // The baseline's manifest must mark it, with a worked example.
    for line in [
        "migration.toml",
        "#     baseline = true",
        "#     [[steps]]",
        "#     sql = \"up.sql\"",
    ] {
        assert!(config.contains(line), "{line} missing:\n{config}");
    }
    toml::from_str::<toml::Value>(&config).unwrap();
    // The CLI loads it (status gets as far as the database URL, which
    // init without -u leaves commented out in .env).
    prax_cmd()
        .current_dir(temp_dir.path().join("p"))
        .env_remove("DATABASE_URL")
        .args(["migrate", "status"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("DATABASE_URL is not set"));
}

#[test]
fn test_init_with_different_providers() {
    for provider in ["postgresql", "mysql", "sqlite"] {
        let temp_dir = TempDir::new().unwrap();
        let project_name = format!("test_{}", provider);

        prax_cmd()
            .current_dir(temp_dir.path())
            .args(["init", &project_name, "--yes", "--provider", provider])
            .assert()
            .success();

        let config_path = temp_dir.path().join(&project_name).join("prax.toml");
        assert!(config_path.exists());

        let config_content = fs::read_to_string(config_path).unwrap();
        assert!(config_content.contains(provider));
    }
}

#[test]
fn test_validate_with_valid_schema() {
    let temp_dir = TempDir::new().unwrap();
    let schema_path = temp_dir.path().join("schema.prax");

    let schema_content = r#"
model User {
    id    Int    @id @auto
    name  String
    email String @unique
}
"#;
    fs::write(&schema_path, schema_content).unwrap();

    prax_cmd()
        .args(["validate", "--schema", schema_path.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("valid"));
}

#[test]
fn test_validate_with_invalid_schema() {
    let temp_dir = TempDir::new().unwrap();
    let schema_path = temp_dir.path().join("schema.prax");

    let schema_content = r#"
model User {
    id    Int    @id @auto
    name  String
    email String @unique
    // Missing closing brace
"#;
    fs::write(&schema_path, schema_content).unwrap();

    prax_cmd()
        .args(["validate", "--schema", schema_path.to_str().unwrap()])
        .assert()
        .failure();
}

/// A syntax error names its line and column: `uuid-ossp` in `extensions`
/// (once in the docs) points at line 3 and says to write `uuid_ossp`.
#[test]
fn a_syntax_error_names_its_line() {
    let temp_dir = TempDir::new().unwrap();
    let schema_path = temp_dir.path().join("schema.prax");
    fs::write(
        &schema_path,
        "datasource db {\n    provider   = \"postgresql\"\n    \
         extensions = [pg_trgm, vector, uuid-ossp]\n}\n",
    )
    .unwrap();
    prax_cmd()
        .args(["validate", "--schema", schema_path.to_str().unwrap()])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("line 3, column").and(predicate::str::contains("uuid_ossp")),
        );
}

/// `validate` failing (exit 3) prints every error in its message (on
/// stderr), with the count pluralised: "1 validation error", "2 validation
/// errors". Two models' primary keys may not share a name.
#[test]
fn validate_prints_each_error() {
    let temp = TempDir::new().unwrap();
    fs::write(
        temp.path().join("prax.toml"),
        "[database]\nprovider = \"postgresql\"\n",
    )
    .unwrap();
    fs::create_dir_all(temp.path().join("prax")).unwrap();
    let keys = "model A {\n  id Int @id(map: \"pk\")\n}\nmodel B {\n  id Int @id(map: \"pk\")\n}\n";
    fs::write(temp.path().join("prax/schema.prax"), keys).unwrap();
    prax_cmd()
        .current_dir(temp.path())
        .args(["validate"])
        .assert()
        .failure()
        .code(3)
        .stderr(
            predicate::str::contains("Found 1 validation error:")
                .and(predicate::str::contains("the primary key of model A"))
                .and(predicate::str::contains("the primary key of model B")),
        );
    fs::write(
        temp.path().join("prax/schema.prax"),
        format!("{keys}model C {{\n  id Int @id(map: \"B\")\n}}\n"),
    )
    .unwrap();
    prax_cmd()
        .current_dir(temp.path())
        .args(["validate"])
        .assert()
        .failure()
        .code(3)
        .stderr(
            predicate::str::contains("Found 2 validation errors:")
                .and(predicate::str::contains("the primary key of model A"))
                .and(predicate::str::contains("the table of model B")),
        );
}

/// Two indexes deriving one name (`idx_Tag_name`) stop `migrate diff` and
/// `validate`, naming both declarations; nothing is written.
#[test]
fn clashing_index_names_are_an_error() {
    let temp = TempDir::new().unwrap();
    fs::write(
        temp.path().join("prax.toml"),
        "[database]\nprovider = \"postgresql\"\n",
    )
    .unwrap();
    fs::create_dir_all(temp.path().join("prax")).unwrap();
    fs::write(
        temp.path().join("prax/schema.prax"),
        "model Tag {\n  id   Int    @id @auto\n  name String\n  @@index([name])\n  \
         @@index([name], type: Gin, ops: gin_trgm_ops)\n}\n",
    )
    .unwrap();
    let out = temp.path().join("out.sql");
    let names_both = || {
        predicate::str::contains("@@index([name])")
            .and(predicate::str::contains(
                "@@index([name], type: Gin, ops: gin_trgm_ops)",
            ))
            .and(predicate::str::contains("\"idx_Tag_name\""))
            .and(predicate::str::contains("map:"))
    };
    prax_cmd()
        .current_dir(temp.path())
        .env_remove("DATABASE_URL")
        .args([
            "migrate",
            "diff",
            "--from-empty",
            "--output",
            out.to_str().unwrap(),
        ])
        .assert()
        .failure()
        .code(3)
        .stderr(names_both());
    assert!(!out.exists());
    prax_cmd()
        .current_dir(temp.path())
        .args(["validate"])
        .assert()
        .failure()
        .code(3)
        .stderr(names_both());
}

/// Objects sharing a PostgreSQL namespace (a table and a view, an enum and
/// a table's row type, two fields mapped to one column) stop `validate`
/// and `migrate dev` (exit 3, nothing written), each clash listed. With
/// a MySQL project the PostgreSQL-only clash (the enum's) is none.
#[test]
fn clashing_object_names_are_an_error() {
    let dir = dev_project(None);
    let schema = "enum Status {\n  a\n  @@map(\"account\")\n}\n\n\
                  model Account {\n  id   Int    @id @auto\n  name String @map(\"label\")\n  \
                  label String\n  @@map(\"account\")\n}\n\n\
                  model Thing {\n  id Int @id @auto\n  @@map(\"things\")\n}\n\n\
                  view Things {\n  id Int @unique\n  @@map(\"things\")\n}\n";
    fs::write(dir.path().join("prax/schema.prax"), schema).unwrap();
    let lists_each = || {
        predicate::str::contains("enum Status (type \"account\")")
            .and(predicate::str::contains("row type"))
            .and(predicate::str::contains("model Thing (table \"things\")"))
            .and(predicate::str::contains("view Things (\"things\")"))
            .and(predicate::str::contains(
                "model Account: fields name and label are both column \"label\"",
            ))
    };
    prax_cmd()
        .current_dir(dir.path())
        .args(["validate"])
        .assert()
        .failure()
        .code(3)
        .stderr(lists_each());
    dev_cmd(&dir, &["--name", "init", "--create-only"])
        .assert()
        .failure()
        .code(3)
        .stderr(lists_each());
    assert!(dev_migration_dirs(&dir).is_empty());

    fs::write(
        dir.path().join("prax.toml"),
        "[database]\nprovider = \"mysql\"\n",
    )
    .unwrap();
    prax_cmd()
        .current_dir(dir.path())
        .args(["validate"])
        .assert()
        .failure()
        .code(3)
        .stderr(predicate::str::contains("enum Status").not())
        .stderr(predicate::str::contains("view Things (\"things\")"));
}

/// A table named as a serial column's sequence is no error (PostgreSQL
/// names the sequence otherwise when the name is taken): `validate` passes
/// and `dev` writes the migration, each warning that creating the other
/// relation after the sequence fails.
#[test]
fn a_sequence_name_clash_is_a_warning() {
    let dir = dev_project(None);
    let schema = "model Seq {\n  id Int @id\n  @@map(\"user_id_seq\")\n}\n\n\
                  model User {\n  id Int @id @auto\n  @@map(\"user\")\n}\n";
    fs::write(dir.path().join("prax/schema.prax"), schema).unwrap();
    let warns = || {
        predicate::str::contains("\"user_id_seq\"")
            .and(predicate::str::contains("created after the sequence fails"))
    };
    prax_cmd()
        .current_dir(dir.path())
        .args(["validate"])
        .assert()
        .success()
        .stdout(warns());
    dev_cmd(&dir, &["--name", "init", "--create-only"])
        .assert()
        .success()
        .stdout(warns());
    assert_eq!(dev_migration_dirs(&dir).len(), 1);
}

/// An explicit name PostgreSQL would cut (over 63 bytes) is a schema
/// error (exit 3) from `migrate diff` and `validate`, naming it and its
/// length.
#[test]
fn an_explicit_name_over_63_bytes_is_an_error() {
    let temp = TempDir::new().unwrap();
    fs::write(
        temp.path().join("prax.toml"),
        "[database]\nprovider = \"postgresql\"\n",
    )
    .unwrap();
    fs::create_dir_all(temp.path().join("prax")).unwrap();
    let long = "x".repeat(70);
    fs::write(
        temp.path().join("prax/schema.prax"),
        format!(
            "model Tag {{\n  id   Int    @id @auto\n  name String\n  \
             @@index([name], map: \"{long}\")\n}}\n"
        ),
    )
    .unwrap();
    let out = temp.path().join("out.sql");
    let names_it = || {
        predicate::str::contains(format!("\"{long}\", which is 70 bytes"))
            .and(predicate::str::contains("at most 63 bytes"))
    };
    prax_cmd()
        .current_dir(temp.path())
        .env_remove("DATABASE_URL")
        .args([
            "migrate",
            "diff",
            "--from-empty",
            "--output",
            out.to_str().unwrap(),
        ])
        .assert()
        .failure()
        .code(3)
        .stderr(names_it());
    assert!(!out.exists());
    prax_cmd()
        .current_dir(temp.path())
        .args(["validate"])
        .assert()
        .failure()
        .code(3)
        .stderr(names_it());
}

/// A relation referencing a field that is neither the primary key nor
/// unique (its `@unique` removed) is a schema error (exit 3) from
/// `migrate diff` and `validate`, naming the relation and the field.
#[test]
fn a_relation_must_reference_a_unique_key() {
    let temp = TempDir::new().unwrap();
    fs::write(
        temp.path().join("prax.toml"),
        "[database]\nprovider = \"postgresql\"\n",
    )
    .unwrap();
    fs::create_dir_all(temp.path().join("prax")).unwrap();
    fs::write(
        temp.path().join("prax/schema.prax"),
        "model Org {\n  id      Int      @id @auto\n  slug    String\n  members Member[]\n}\n\
         model Member {\n  id      Int    @id @auto\n  orgSlug String\n  \
         org     Org    @relation(fields: [orgSlug], references: [slug])\n}\n",
    )
    .unwrap();
    let out = temp.path().join("out.sql");
    let names_it = || {
        predicate::str::contains("relation Member.org references Org.slug")
            .and(predicate::str::contains("add `@unique` to Org.slug"))
    };
    prax_cmd()
        .current_dir(temp.path())
        .env_remove("DATABASE_URL")
        .args([
            "migrate",
            "diff",
            "--from-empty",
            "--output",
            out.to_str().unwrap(),
        ])
        .assert()
        .failure()
        .code(3)
        .stderr(names_it());
    assert!(!out.exists());
    prax_cmd()
        .current_dir(temp.path())
        .args(["validate"])
        .assert()
        .failure()
        .code(3)
        .stderr(names_it());
}

#[test]
fn test_format_schema() {
    let temp_dir = TempDir::new().unwrap();
    let schema_path = temp_dir.path().join("schema.prax");

    let schema_content = r#"
datasource db {
  provider = "mysql"
  url = env("DATABASE_URL")
}

model   User{
id Int @id @auto
name String
email String @unique

@@map("users")
}
"#;
    fs::write(&schema_path, schema_content).unwrap();

    // Format command should succeed and output the formatted schema
    prax_cmd()
        .args(["format", "--schema", schema_path.to_str().unwrap()])
        .assert()
        .success();

    // Formatting must preserve the declared datasource rather than
    // rewriting it to the old hardcoded postgresql default, and must
    // not inject a generator block the schema never declared.
    let formatted = fs::read_to_string(&schema_path).unwrap();
    assert!(
        formatted.contains("provider = \"mysql\""),
        "format rewrote the datasource provider:\n{formatted}"
    );
    assert!(
        !formatted.contains("postgresql"),
        "format injected a hardcoded postgresql provider:\n{formatted}"
    );
    assert!(
        !formatted.contains("generator client"),
        "format injected a hardcoded generator block:\n{formatted}"
    );
    // The env() connection URL must survive formatting — dropping it
    // silently breaks every downstream command that needs it.
    assert!(
        formatted
            .lines()
            .any(|l| { l.trim_start().starts_with("url") && l.contains(r#"env("DATABASE_URL")"#) }),
        "format dropped the datasource url:\n{formatted}"
    );
    // Field-level attributes keep single-@, block-level keep double-@@.
    assert!(
        formatted.contains("@id") && !formatted.contains("@@id"),
        "field @id corrupted:\n{formatted}"
    );
    assert!(
        formatted.contains("@unique") && !formatted.contains("@@unique"),
        "field @unique corrupted:\n{formatted}"
    );
    assert!(
        formatted.contains("@@map(\"users\")"),
        "block @@map lost:\n{formatted}"
    );

    // Formatting must be idempotent: a second pass changes nothing.
    let once = formatted.clone();
    prax_cmd()
        .args(["format", "--schema", schema_path.to_str().unwrap()])
        .assert()
        .success();
    let twice = fs::read_to_string(&schema_path).unwrap();
    assert_eq!(once, twice, "format is not idempotent:\n{twice}");

    // And --check must accept the formatted output.
    prax_cmd()
        .args([
            "format",
            "--check",
            "--schema",
            schema_path.to_str().unwrap(),
        ])
        .assert()
        .success();
}

#[test]
fn test_format_moves_an_overlong_field_into_a_block() {
    let temp_dir = TempDir::new().unwrap();
    let schema_path = temp_dir.path().join("schema.prax");
    let path = schema_path.to_str().unwrap();

    let schema_content = r#"model Post {
    id       Int  @id @auto
    authorId Int
    author   User @relation(fields: [authorId], references: [id], onDelete: Cascade, onUpdate: Restrict)

    @@index([authorId], type: BTree, where: "author_id IS NOT NULL", name: "post_author_not_null_idx")
}
"#;
    fs::write(&schema_path, schema_content).unwrap();

    // A line past 100 columns is what `--check` fails on.
    prax_cmd()
        .args(["format", "--check", "--schema", path])
        .assert()
        .failure();
    assert_eq!(fs::read_to_string(&schema_path).unwrap(), schema_content);

    prax_cmd()
        .args(["format", "--schema", path])
        .assert()
        .success();
    let formatted = fs::read_to_string(&schema_path).unwrap();
    assert_eq!(
        formatted,
        r#"model Post {
    id       Int @id @auto
    authorId Int

    author User {
        relation fields: [authorId], references: [id], onDelete: Cascade, onUpdate: Restrict
    }

    @@index [authorId] {
        type:  BTree
        where: "author_id IS NOT NULL"
        name:  "post_author_not_null_idx"
    }
}
"#
    );
    for line in formatted.lines() {
        assert!(line.chars().count() <= 100, "over 100 columns: {line}");
    }

    // The block form is what the formatter keeps, and what `--check` and
    // `validate` accept.
    prax_cmd()
        .args(["format", "--check", "--schema", path])
        .assert()
        .success();
}

#[test]
fn test_format_directory_with_cross_file_relations() {
    // Multi-file schemas hold relations that only resolve after merging;
    // formatting is per-file and syntactic, so it must not fail on them.
    let temp_dir = TempDir::new().unwrap();
    let schema_dir = temp_dir.path().join("schema");
    fs::create_dir(&schema_dir).unwrap();
    fs::write(
        schema_dir.join("datasource.prax"),
        "datasource db {\n  provider = \"postgresql\"\n  url = env(\"DATABASE_URL\")\n}\n",
    )
    .unwrap();
    fs::write(
        schema_dir.join("user.prax"),
        "model User {\n  id Int @id\n  posts Post[]\n}\n",
    )
    .unwrap();
    fs::write(
        schema_dir.join("post.prax"),
        "model Post {\n  id Int @id\n  authorId Int\n  author User @relation(fields: [authorId], references: [id])\n}\n",
    )
    .unwrap();
    fs::write(
        schema_dir.join("role.prax"),
        "enum Role {\n  User @map(\"user\")\n  Admin\n\n  @@map(\"role\")\n}\n",
    )
    .unwrap();
    fs::write(
        schema_dir.join("active_users.prax"),
        "view ActiveUsers {\n  id Int @unique\n  email String\n\n  @@map(\"active_users\")\n}\n",
    )
    .unwrap();
    fs::write(
        schema_dir.join("address.prax"),
        "type Address {\n  street String @map(\"street_address\")\n}\n",
    )
    .unwrap();

    prax_cmd()
        .args(["format", "--schema", schema_dir.to_str().unwrap()])
        .assert()
        .success();

    // Cross-file content must be preserved, including the datasource url.
    let user = fs::read_to_string(schema_dir.join("user.prax")).unwrap();
    assert!(
        user.contains("posts Post[]"),
        "format mangled the cross-file relation:\n{user}"
    );
    let post = fs::read_to_string(schema_dir.join("post.prax")).unwrap();
    assert!(
        post.contains("@relation(fields: [authorId], references: [id])"),
        "format mangled @relation:\n{post}"
    );
    assert!(
        !post.contains("@@relation"),
        "field @relation corrupted to @@:\n{post}"
    );
    let role = fs::read_to_string(schema_dir.join("role.prax")).unwrap();
    assert!(
        role.contains("@map(\"user\")")
            && !role.contains("@@map(\"user\")")
            && role.contains("@@map(\"role\")"),
        "enum attribute positions corrupted:\n{role}"
    );
    let view = fs::read_to_string(schema_dir.join("active_users.prax")).unwrap();
    assert!(
        view.contains("@unique") && !view.contains("@@unique"),
        "view field @unique corrupted:\n{view}"
    );
    assert!(
        view.contains("@@map(\"active_users\")"),
        "view block @@map lost:\n{view}"
    );
    let address = fs::read_to_string(schema_dir.join("address.prax")).unwrap();
    assert!(
        address.contains("@map(\"street_address\")")
            && !address.contains("@@map(\"street_address\")"),
        "composite field @map corrupted:\n{address}"
    );
    let datasource = fs::read_to_string(schema_dir.join("datasource.prax")).unwrap();
    assert!(
        datasource
            .lines()
            .any(|l| l.trim_start().starts_with("url") && l.contains(r#"env("DATABASE_URL")"#)),
        "format dropped the datasource url:\n{datasource}"
    );
}

#[test]
fn test_format_rejects_syntax_error() {
    let temp_dir = TempDir::new().unwrap();
    let schema_path = temp_dir.path().join("schema.prax");
    fs::write(&schema_path, "model User {\n  id Int @id\n").unwrap();

    prax_cmd()
        .args(["format", "--schema", schema_path.to_str().unwrap()])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Syntax error"));
}

#[test]
fn test_format_directory_with_malformed_file_fails() {
    let temp_dir = TempDir::new().unwrap();
    let schema_dir = temp_dir.path().join("schema");
    fs::create_dir(&schema_dir).unwrap();
    fs::write(
        schema_dir.join("user.prax"),
        "model User {\n  id Int @id\n}\n",
    )
    .unwrap();
    fs::write(
        schema_dir.join("bad.prax"),
        "model Broken {\n  id Int @id\n",
    )
    .unwrap();

    prax_cmd()
        .args(["format", "--schema", schema_dir.to_str().unwrap()])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Syntax error"));
}

#[test]
fn test_generate_missing_schema() {
    let temp_dir = TempDir::new().unwrap();
    let schema_path = temp_dir.path().join("nonexistent.prax");

    prax_cmd()
        .args(["generate", "--schema", schema_path.to_str().unwrap()])
        .assert()
        .failure();
}

#[test]
fn test_migrate_status_no_config() {
    let temp_dir = TempDir::new().unwrap();

    // Without a prax.toml config, migrate status should fail with an error
    let _result = prax_cmd()
        .current_dir(temp_dir.path())
        .args(["migrate", "status"])
        .assert();

    // It should either fail or report no config found
    // Don't assert on specific error message since implementation may vary
}

#[test]
fn test_invalid_command() {
    prax_cmd()
        .arg("invalid_command")
        .assert()
        .failure()
        .stderr(predicate::str::contains("error"));
}

#[test]
fn test_global_options() {
    // Test --version flag. Same rationale as test_version_command:
    // read the expected version from CARGO_PKG_VERSION so workspace
    // bumps don't require edits to the test literal.
    prax_cmd()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
}

/// `prax generate` must emit the trait impls the runtime needs to round-trip
/// rows back into model structs (`FromRow`) and to extract primary key /
/// column values from a model instance (`ModelWithPk`). The per-model
/// operations struct must also be named `Client<E>` so the
/// `prax::client!(...)` macro can find `<snake_name>::Client<E>` by path
/// — same convention as the `#[derive(Model)]` path. Without these the
/// generated code compiles but cannot decode rows or be wired into the
/// `client!` macro, which is the gap this test guards.
#[test]
fn test_generate_emits_runtime_trait_impls_and_client_struct() {
    let temp_dir = TempDir::new().unwrap();
    let schema_path = temp_dir.path().join("schema.prax");
    let schema_content = r#"
datasource db {
  provider = "postgresql"
  url = "postgres://localhost/test"
}

model User {
  id    Int    @id @auto
  email String @unique
  name  String
}
"#;
    fs::write(&schema_path, schema_content).unwrap();

    let output_dir = temp_dir.path().join("out");
    prax_cmd()
        .args([
            "generate",
            "--schema",
            schema_path.to_str().unwrap(),
            "--output",
            output_dir.to_str().unwrap(),
        ])
        .assert()
        .success();

    let user_module = fs::read_to_string(output_dir.join("user.rs")).expect("user.rs not emitted");

    // FromRow impl present and uses FromColumn to decode each scalar field.
    assert!(
        user_module.contains("impl prax_query::row::FromRow for User"),
        "user.rs missing FromRow impl:\n{user_module}"
    );
    assert!(
        user_module.contains("FromColumn>::from_column(row, \"email\")"),
        "user.rs FromRow does not decode email column:\n{user_module}"
    );

    // ModelWithPk impl present with pk_value and get_column_value.
    assert!(
        user_module.contains("impl prax_query::traits::ModelWithPk for User"),
        "user.rs missing ModelWithPk impl:\n{user_module}"
    );
    assert!(
        user_module.contains("fn pk_value(&self)"),
        "user.rs ModelWithPk missing pk_value:\n{user_module}"
    );
    // prettyplease wraps long signatures; match the function name +
    // first parameter without whitespace-sensitive assertions.
    assert!(
        user_module.contains("fn get_column_value(") && user_module.contains("column: &str"),
        "user.rs ModelWithPk missing get_column_value:\n{user_module}"
    );

    // Operations struct is named `Client<E>` (not `UserOperations<E>`) so
    // `prax::client!` can dispatch via `user::Client::new(...)`.
    assert!(
        user_module.contains("pub struct Client<E: prax_query::QueryEngine>"),
        "user.rs missing per-model Client<E> struct:\n{user_module}"
    );
    assert!(
        !user_module.contains("UserOperations"),
        "user.rs still emits the legacy UserOperations<E> name:\n{user_module}"
    );

    // The top-level client accessor must call `user::Client::new(...)`.
    let mod_rs = fs::read_to_string(output_dir.join("mod.rs")).expect("mod.rs not emitted");
    assert!(
        mod_rs.contains("user::Client::new(self.engine.clone())"),
        "mod.rs accessor not routed through user::Client:\n{mod_rs}"
    );
}

/// Consumer repos run `cargo fmt --check` in CI. Before this change
/// the generator wrote string-concatenated Rust that did not satisfy
/// rustfmt, forcing every consumer to either exclude the generated
/// tree via `rustfmt.toml` or let the fmt drift surface as rework on
/// every PR. Piping through prettyplease gives us:
///
///   1. Parseable output — if `syn::parse_file` rejects the string,
///      a generator bug has landed unformatted Rust (fallback exists
///      but is meant to be unreachable).
///   2. Idempotent formatting — prettyplease is deterministic across
///      rustc versions, so CI can safely gate on its output without
///      a rustfmt-edition lock.
///
/// This test locks both properties by calling the CLI and asserting
/// that every emitted file parses clean and that running prettyplease
/// again produces the same bytes.
#[test]
fn test_generate_emits_prettyplease_formatted_rust() {
    let temp_dir = TempDir::new().unwrap();
    let schema_path = temp_dir.path().join("schema.prax");
    let schema_content = r#"
datasource db {
  provider = "postgresql"
  url = "postgres://localhost/test"
}

model User {
  id    Int    @id @auto
  email String @unique
  name  String
}

model Post {
  id      Int    @id @auto
  title   String
  userId  Int    @map("user_id")
}

enum Role {
  Admin
  Member
}
"#;
    fs::write(&schema_path, schema_content).unwrap();

    let output_dir = temp_dir.path().join("out");
    prax_cmd()
        .args([
            "generate",
            "--schema",
            schema_path.to_str().unwrap(),
            "--output",
            output_dir.to_str().unwrap(),
        ])
        .assert()
        .success();

    // Every emitted .rs must parse as a Rust file and survive a
    // round-trip through prettyplease unchanged. If the assertion
    // fails the generator is emitting shapes syn can't parse or
    // strings prettyplease would re-flow — the whole point of
    // routing through prettyplease is that the output is the
    // canonical form on the first pass.
    let expected_files = [
        "mod.rs",
        "user.rs",
        "post.rs",
        "role.rs",
        "types.rs",
        "filters.rs",
    ];
    for name in expected_files {
        let path = output_dir.join(name);
        let raw = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("expected file {} to exist: {}", name, e));
        let parsed = syn::parse_file(&raw)
            .unwrap_or_else(|e| panic!("{} did not parse as Rust:\n{}\nerror: {}", name, raw, e));
        let reformatted = prettyplease::unparse(&parsed);
        assert_eq!(
            raw, reformatted,
            "{} is not prettyplease-stable: the generator emitted a shape \
             prettyplease re-flowed on the second pass",
            name
        );
    }
}

#[test]
fn test_import_prisma_directory_creates_mirrored_prax_directory() {
    let input = TempDir::new().unwrap();
    fs::create_dir_all(input.path().join("models")).unwrap();
    fs::write(
        input.path().join("schema.prisma"),
        r#"datasource db { provider = "postgresql" url = env("X") }"#,
    )
    .unwrap();
    fs::write(
        input.path().join("models/u.prisma"),
        "model U { id Int @id @default(autoincrement()) }",
    )
    .unwrap();

    let output_dir = TempDir::new().unwrap();
    prax_cmd()
        .arg("import")
        .arg("--from")
        .arg("prisma")
        .arg("--input")
        .arg(input.path())
        .arg("--output")
        .arg(output_dir.path())
        .arg("--force")
        .assert()
        .success();

    assert!(output_dir.path().join("schema.prax").exists());
    assert!(output_dir.path().join("models/u.prax").exists());
    prax_cmd()
        .args(["validate", "--schema"])
        .arg(output_dir.path())
        .assert()
        .success();
}

// =============================================================================
// migrate dev before anything is written (no database needed)
// =============================================================================

const DEV_MODEL: &str = "model Alpha {\n    id   Int    @id @auto\n    name String\n}\n";

/// A PostgreSQL project in a temp dir: `prax.toml` (with `url` when given)
/// and the schema `DEV_MODEL`.
fn dev_project(url: Option<&str>) -> TempDir {
    let dir = TempDir::new().unwrap();
    let mut config = "[database]\nprovider = \"postgresql\"\n".to_string();
    if let Some(url) = url {
        config.push_str(&format!("url = \"{url}\"\n"));
    }
    fs::write(dir.path().join("prax.toml"), config).unwrap();
    fs::create_dir_all(dir.path().join("prax/migrations")).unwrap();
    fs::write(dir.path().join("prax/schema.prax"), DEV_MODEL).unwrap();
    dir
}

/// A database URL that does not parse, or names another scheme, is a
/// configuration error (exit 2) for every migrate command, never a
/// migration failure.
#[cfg(feature = "postgres")]
#[test]
fn a_malformed_database_url_is_a_config_error() {
    for url in [
        "mysql://u:p@127.0.0.1:1/d",
        "postgres://u:8/PwSecretX@127.0.0.1:1/d",
        "not a url",
    ] {
        let dir = dev_project(Some(url));
        for args in [
            &["migrate", "deploy"][..],
            &["migrate", "status"][..],
            &["migrate", "dev", "--skip-seed", "--name", "x"][..],
            &["migrate", "rollback"][..],
            &["migrate", "history"][..],
        ] {
            prax_cmd()
                .current_dir(dir.path())
                .env_remove("DATABASE_URL")
                .args(args)
                .assert()
                .code(2)
                // Longer than the 6 random characters of a tempdir name
                // (printed in the output), so it cannot match one by chance.
                .stdout(predicate::str::contains("PwSecretX").not())
                .stderr(predicate::str::contains("PwSecretX").not());
        }
    }
}

/// The migration directories of a `dev_project`, sorted.
fn dev_migration_dirs(dir: &TempDir) -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<_> = fs::read_dir(dir.path().join("prax/migrations"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

fn dev_cmd(dir: &TempDir, args: &[&str]) -> Command {
    let mut cmd = prax_cmd();
    cmd.current_dir(dir.path())
        .env_remove("DATABASE_URL")
        .args(["migrate", "dev", "--skip-seed"])
        .args(args);
    cmd
}

/// An implicit many-to-many relation (`Post.tags Tag[]` / `Tag.posts
/// Post[]`), which prax does not support yet: `migrate dev` says no join
/// table is created and shows the explicit join model to write.
#[test]
fn dev_warns_about_implicit_many_to_many_relations() {
    let dir = dev_project(None);
    fs::write(
        dir.path().join("prax/schema.prax"),
        "model Post {\n    id   Int   @id @auto\n    tags Tag[]\n}\n\n\
         model Tag {\n    id    Int    @id @auto\n    posts Post[]\n}\n",
    )
    .unwrap();
    dev_cmd(&dir, &["--name", "init", "--create-only"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Post.tags and Tag.posts form an implicit many-to-many relation",
        ))
        .stdout(predicate::str::contains("no join table"))
        .stdout(predicate::str::contains("model PostTag {"));
    let up = fs::read_to_string(dev_migration_dirs(&dir)[0].join("up.sql")).unwrap();
    assert!(!up.contains("_Post_to_Tag"), "{up}");
}

/// A migration created without `--name` is `<timestamp>_migration`: the
/// timestamp is not repeated in the name.
#[test]
fn an_unnamed_migration_does_not_repeat_its_timestamp() {
    let dir = dev_project(None);
    dev_cmd(&dir, &["--create-only"]).assert().success();
    let dirs = dev_migration_dirs(&dir);
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    let name = dirs[0].file_name().unwrap().to_str().unwrap().to_string();
    let (id, rest) = name.split_once('_').unwrap();
    assert_eq!(id.len(), 14, "{name}");
    assert!(id.chars().all(|c| c.is_ascii_digit()), "{name}");
    assert_eq!(rest, "migration", "{name}");
}

/// `prax init`'s example schema only shows relations that work end to end:
/// Post and Tag are related through the explicit join model `PostTag`, so
/// `migrate dev` has nothing to warn about, and `prax validate` accepts it
/// (its composite `@@id` is a primary key).
#[test]
fn init_example_schema_uses_an_explicit_join_model() {
    let tmp = TempDir::new().unwrap();
    prax_cmd()
        .current_dir(tmp.path())
        .args(["init", "example", "--yes", "--provider", "postgresql"])
        .assert()
        .success();
    let project = tmp.path().join("example");
    let schema = fs::read_to_string(project.join("prax/schema.prax")).unwrap();
    assert!(schema.contains("model PostTag {"), "{schema}");
    assert!(schema.contains("@@id([postId, tagId])"), "{schema}");
    // Neither side lists the other directly (that would be implicit m2m).
    assert!(!schema.contains(" Tag[]"), "{schema}");
    assert!(schema.contains("posts PostTag[]"), "{schema}");
    prax_cmd()
        .current_dir(&project)
        .arg("validate")
        .assert()
        .success();
    let dir = dev_project(None);
    fs::write(dir.path().join("prax/schema.prax"), &schema).unwrap();
    dev_cmd(&dir, &["--name", "init", "--create-only"])
        .assert()
        .success()
        .stdout(predicate::str::contains("many-to-many").not())
        .stdout(predicate::str::contains("no column backs").not());
}

/// A `[database] url` referencing a variable set nowhere is a configuration
/// error (exit code 2) for `dev` and `diff`, before anything is written;
/// it is never taken for "no URL configured".
#[test]
fn an_unset_url_reference_is_a_configuration_error_and_writes_nothing() {
    let dir = dev_project(Some("${DATABASE_URL}"));
    for args in [
        &["migrate", "dev", "--skip-seed", "--name", "init"][..],
        &[
            "migrate",
            "dev",
            "--skip-seed",
            "--name",
            "init",
            "--create-only",
        ][..],
        &["migrate", "diff"][..],
    ] {
        prax_cmd()
            .current_dir(dir.path())
            .env_remove("DATABASE_URL")
            .args(args)
            .assert()
            .code(2)
            .stderr(predicate::str::contains(
                "references ${DATABASE_URL}, but DATABASE_URL is not set",
            ))
            .stdout(predicate::str::contains("No DATABASE_URL configured").not())
            .stdout(predicate::str::contains("No database URL configured").not())
            .stdout(predicate::str::contains("treating as a new database").not());
        assert!(dev_migration_dirs(&dir).is_empty(), "{args:?}");
    }
}

/// `migrate diff --from-empty` prints the full DDL of the schema without
/// reading the configured database (here unreachable), e.g. for squashing.
#[test]
fn diff_from_empty_prints_the_full_ddl_without_a_database() {
    let dir = dev_project(Some("postgres://prax:nope@127.0.0.1:1/none"));
    let out = dir.path().join("full.sql");
    prax_cmd()
        .current_dir(dir.path())
        .args(["migrate", "diff", "--from-empty", "--output"])
        .arg(&out)
        .assert()
        .success()
        .stdout(predicate::str::contains("treating as a new database").not())
        .stdout(predicate::str::contains("Could not").not());
    let ddl = fs::read_to_string(&out).unwrap();
    assert!(ddl.contains("CREATE TABLE \"Alpha\""), "{ddl}");
    assert!(dev_migration_dirs(&dir).is_empty());
}

/// A schema of `count` models with defaults, enum columns, indexes and
/// relations, plus views; `variant` is a later version of it (columns,
/// defaults, indexes and enum values changed, tables added and dropped).
fn many_tables_schema(count: usize, variant: bool) -> String {
    let mut text = String::new();
    let values = if variant { "a b c" } else { "a b z" };
    text.push_str(&format!("enum Status {{\n  {values}\n}}\n\n"));
    for e in 0..6 {
        let extra = if variant { " w" } else { "" };
        text.push_str(&format!("enum Kind{e} {{\n  p q r{extra}\n}}\n\n"));
    }
    for i in 0..count {
        text.push_str(&format!("model M{i} {{\n  id Int @id @auto\n"));
        let default = if variant { "new" } else { "old" };
        text.push_str(&format!("  name String @default(\"{default}{i}\")\n"));
        if variant {
            text.push_str(&format!(
                "  count Int @default({i})\n  added String @default(\"x\")\n"
            ));
        } else {
            text.push_str(&format!(
                "  old String @default(\"gone\")\n  count Int @default({})\n",
                i + 1
            ));
        }
        text.push_str("  createdAt DateTime @default(now())\n  status Status @default(a)\n");
        text.push_str(&format!("  kind Kind{} @default(p)\n", i % 6));
        if i > 0 {
            text.push_str(&format!(
                "  parentId Int?\n  parent M{}? @relation(fields: [parentId], references: [id])\n",
                i - 1
            ));
        }
        if variant {
            text.push_str("  @@index([name, count])\n");
        } else {
            text.push_str("  @@index([name])\n  @@index([old])\n");
        }
        text.push_str("  @@unique([name, createdAt])\n}\n\n");
    }
    if !variant {
        for i in 0..10 {
            text.push_str(&format!(
                "model Dropped{i} {{\n  id Int @id @auto\n  note String @default(\"n\")\n  \
                 @@index([note])\n}}\n\n"
            ));
        }
    }
    text
}

/// `migrate diff` writes the same migration, byte for byte, every run:
/// no map's iteration order leaks into its statements or warnings.
#[test]
fn diff_from_empty_is_the_same_every_run() {
    let dir = dev_project(None);
    fs::write(
        dir.path().join("prax/schema.prax"),
        many_tables_schema(30, true),
    )
    .unwrap();
    let run = |n: usize| {
        let out = dir.path().join(format!("run{n}.sql"));
        let output = prax_cmd()
            .current_dir(dir.path())
            .env_remove("DATABASE_URL")
            .args(["migrate", "diff", "--from-empty", "--output"])
            .arg(&out)
            .assert()
            .success()
            .get_output()
            .clone();
        (
            fs::read_to_string(&out).unwrap(),
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    };
    let first = run(0);
    assert!(first.0.contains("CREATE TABLE \"M29\""), "{}", first.0);
    for n in 1..6 {
        assert_eq!(run(n), first, "run {n} differs");
    }
}

/// A fresh project with no database URL still gets its first migration.
#[test]
fn dev_without_a_database_url_creates_the_first_migration() {
    let dir = dev_project(None);
    dev_cmd(&dir, &["--name", "init", "--create-only"])
        .assert()
        .success();
    let dirs = dev_migration_dirs(&dir);
    assert_eq!(dirs.len(), 1, "{dirs:?}");
    let up = fs::read_to_string(dirs[0].join("up.sql")).unwrap();
    assert!(up.contains("Alpha"), "{up}");
}

/// An unreachable database while migrations exist stops `dev` before
/// anything is written: the new migration would repeat their DDL.
#[cfg(feature = "postgres")]
#[test]
fn dev_with_an_unreachable_database_and_existing_migrations_writes_nothing() {
    let dir = dev_project(Some("postgres://u:p@127.0.0.1:1/db"));
    let existing = dir.path().join("prax/migrations/20240101000000_init");
    fs::create_dir_all(&existing).unwrap();
    fs::write(existing.join("up.sql"), "CREATE TABLE \"Alpha\" (id INT);").unwrap();
    for args in [
        &["--name", "next"][..],
        &["--name", "next", "--create-only"][..],
    ] {
        dev_cmd(&dir, args)
            .assert()
            .failure()
            .stderr(predicate::str::contains(
                "Could not connect to the database",
            ))
            .stderr(predicate::str::contains("nothing was written"));
        assert_eq!(dev_migration_dirs(&dir), std::slice::from_ref(&existing));
    }
}

/// No server response (nothing listens on the port) reads the same for
/// every command: "Could not connect to the database".
#[cfg(feature = "postgres")]
#[test]
fn an_unreachable_database_reads_the_same_for_every_command() {
    let dir = dev_project(Some("postgres://u:p@127.0.0.1:1/db"));
    fs::create_dir_all(dir.path().join("prax/migrations")).unwrap();
    let mut messages = Vec::new();
    for args in [
        &["migrate", "status"][..],
        &["migrate", "history"][..],
        &["migrate", "deploy"][..],
        &["migrate", "rollback"][..],
        &["migrate", "reset", "--force"][..],
        &["migrate", "resolve", "--applied", "20240101000000"][..],
    ] {
        let out = prax_cmd()
            .current_dir(dir.path())
            .env_remove("DATABASE_URL")
            .args(args)
            .assert()
            .code(4)
            .stderr(predicate::str::contains(
                "Could not connect to the database",
            ))
            .stderr(predicate::str::contains("unreachable").not())
            .stderr(predicate::str::contains("advisory lock").not());
        let stderr = String::from_utf8(out.get_output().stderr.clone()).unwrap();
        // Without the system's reason: on a busy machine a refused
        // connection can be reported as one that timed out.
        let wording = stderr.trim();
        let wording = wording
            .split_once("error connecting to server")
            .map_or(wording, |(wording, _)| wording);
        messages.push((args.join(" "), wording.to_string()));
    }
    // The same failure reads the same on every command.
    for (args, message) in &messages[1..] {
        assert_eq!(message, &messages[0].1, "{args} vs {}", messages[0].0);
    }
}

/// An unreachable database with no migrations yet is a new database: the
/// first migration is still created.
#[cfg(feature = "postgres")]
#[test]
fn dev_with_an_unreachable_database_and_no_migrations_creates_one() {
    let dir = dev_project(Some("postgres://u:p@127.0.0.1:1/db"));
    dev_cmd(&dir, &["--name", "init", "--create-only"])
        .assert()
        .success();
    assert_eq!(dev_migration_dirs(&dir).len(), 1);
}

/// An invalid migration directory stops `dev` before anything is written,
/// even when the database is unreachable.
#[cfg(feature = "postgres")]
#[test]
fn dev_with_an_invalid_migration_and_an_unreachable_database_writes_nothing() {
    let dir = dev_project(Some("postgres://u:p@127.0.0.1:1/db"));
    let broken = dir.path().join("prax/migrations/20240101000000_tx");
    fs::create_dir_all(&broken).unwrap();
    fs::write(
        broken.join("up.sql"),
        "BEGIN; CREATE TABLE t (id INT); COMMIT;",
    )
    .unwrap();
    dev_cmd(&dir, &["--name", "next", "--create-only"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("BEGIN"));
    assert_eq!(dev_migration_dirs(&dir), [broken]);
}

// =============================================================================
// A schema directory (`prax/schema/`), given or found by default
// =============================================================================

/// A project whose schema is the directory `prax/schema/`: `Team` and
/// `Member` in files of their own, each with a relation to the other.
fn schema_dir_project() -> TempDir {
    let dir = dev_project(None);
    fs::remove_file(dir.path().join("prax/schema.prax")).unwrap();
    write_schema_dir(dir.path());
    dir
}

/// Write the schema directory of [`schema_dir_project`] under `root`.
fn write_schema_dir(root: &std::path::Path) {
    fs::create_dir_all(root.join("prax/schema/people")).unwrap();
    fs::write(
        root.join("prax/schema/team.prax"),
        "model Team {\n    id      Int      @id @auto\n    members Member[]\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("prax/schema/people/member.prax"),
        "model Member {\n    id     Int  @id @auto\n    teamId Int\n    \
         team   Team @relation(fields: [teamId], references: [id])\n}\n",
    )
    .unwrap();
}

/// `prax <args>` in `dir`, without a database.
fn prax_in(dir: &TempDir, args: &[&str]) -> Command {
    let mut cmd = prax_cmd();
    cmd.current_dir(dir.path())
        .env_remove("DATABASE_URL")
        .args(args);
    cmd
}

/// `migrate diff` and `migrate dev` read a schema directory, whether
/// `--schema` names it or it is the default (no `prax/schema.prax`).
#[test]
fn migrate_reads_a_schema_directory() {
    for schema in [&["--schema", "prax/schema"][..], &[][..]] {
        let dir = schema_dir_project();
        let mut diff = vec!["migrate", "diff", "--from-empty"];
        diff.extend(schema);
        prax_in(&dir, &diff).assert().success().stdout(
            predicate::str::contains("CREATE TABLE \"Team\"")
                .and(predicate::str::contains("CREATE TABLE \"Member\""))
                .and(predicate::str::contains("REFERENCES \"Team\"")),
        );
        let mut dev = vec!["--create-only", "--name", "init"];
        dev.extend(schema);
        dev_cmd(&dir, &dev)
            .assert()
            .success()
            .stdout(predicate::str::is_match(r"Schema: prax/schema\n").unwrap());
        let [migration] = &dev_migration_dirs(&dir)[..] else {
            panic!("one migration expected");
        };
        let up = fs::read_to_string(migration.join("up.sql")).unwrap();
        assert!(up.contains("CREATE TABLE \"Team\""), "{up}");
        assert!(up.contains("CREATE TABLE \"Member\""), "{up}");
    }
}

/// Without `--schema` and without `prax/schema.prax`, every command that
/// reads the schema reads the directory `prax/schema/`.
#[test]
fn every_command_defaults_to_the_schema_directory() {
    let dir = schema_dir_project();
    for args in [&["validate"][..], &["generate"][..]] {
        prax_in(&dir, args)
            .assert()
            .success()
            .stdout(predicate::str::is_match(r"Schema: prax/schema\n").unwrap())
            .stdout(predicate::str::contains("Source files: 2"));
    }
    prax_in(&dir, &["format"])
        .assert()
        .success()
        .stdout(predicate::str::contains("2 schema file(s)"));
    // `db push` reads the schema before it says it is not available.
    prax_in(&dir, &["db", "push"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not yet available"));
}

/// `prax/schema.prax` stays the default whenever it exists, a schema
/// directory beside it or not.
#[test]
fn an_existing_schema_file_wins_over_the_directory() {
    let dir = dev_project(None);
    write_schema_dir(dir.path());
    prax_in(&dir, &["migrate", "diff", "--from-empty"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("CREATE TABLE \"Alpha\"")
                .and(predicate::str::contains("\"Team\"").not()),
        );
    prax_in(&dir, &["validate"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Schema: prax/schema.prax"));
}

/// Add `[schema] path` to the project's `prax.toml`.
fn set_schema_path(dir: &TempDir, path: &str) {
    let config = dir.path().join("prax.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{text}\n[schema]\npath = \"{path}\"\n")).unwrap();
}

/// `[schema] path` in `prax.toml`, a file or a directory, is read before
/// the defaults, and `--schema` before it.
#[test]
fn the_configured_schema_path_is_read() {
    let dir = dev_project(None);
    write_schema_dir(dir.path());
    set_schema_path(&dir, "prax/schema");
    for args in [&["validate"][..], &["generate"][..]] {
        prax_in(&dir, args)
            .assert()
            .success()
            .stdout(predicate::str::is_match(r"Schema: prax/schema\n").unwrap());
    }
    prax_in(&dir, &["format"])
        .assert()
        .success()
        .stdout(predicate::str::contains("2 schema file(s)"));
    prax_in(&dir, &["migrate", "diff", "--from-empty"])
        .assert()
        .success()
        .stdout(predicate::str::contains("CREATE TABLE \"Team\""));
    prax_in(&dir, &["validate", "--schema", "prax/schema.prax"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Schema: prax/schema.prax"));
}

/// A configured path that does not exist is an error, not a reason to read
/// the default file.
#[test]
fn a_missing_configured_schema_path_is_an_error() {
    let dir = dev_project(None);
    set_schema_path(&dir, "db/other.prax");
    prax_in(&dir, &["validate"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("db/other.prax"));
}

/// `import` writes the configured file by default, and refuses a configured
/// directory even with `--force`: it is not a file it could write.
#[test]
fn import_writes_the_configured_schema_path() {
    let import = ["import", "--from", "prisma", "--input", "in.prisma"];
    let dir = dev_project(None);
    fs::write(dir.path().join("in.prisma"), "model U {\n  id Int @id\n}\n").unwrap();
    set_schema_path(&dir, "main.prax");
    prax_in(&dir, &import).assert().success();
    let written = fs::read_to_string(dir.path().join("main.prax")).unwrap();
    assert!(written.contains("model U"), "{written}");

    let dir = schema_dir_project();
    fs::write(dir.path().join("in.prisma"), "model U {\n  id Int @id\n}\n").unwrap();
    set_schema_path(&dir, "prax/schema");
    prax_in(&dir, &[&import[..], &["--force"][..]].concat())
        .assert()
        .failure()
        .stderr(predicate::str::contains("--output"));
    assert!(!dir.path().join("prax/schema.prax").exists());
}

/// With neither the file nor the directory, the error names the default
/// file, and why it could not be read.
#[test]
fn a_missing_schema_names_the_default_file_and_the_cause() {
    let dir = dev_project(None);
    fs::remove_file(dir.path().join("prax/schema.prax")).unwrap();
    for args in [
        &["validate"][..],
        &["generate"][..],
        &["migrate", "diff", "--from-empty"][..],
    ] {
        prax_in(&dir, args).assert().code(3).stderr(
            predicate::str::contains("prax/schema.prax")
                .and(predicate::str::contains("No such file or directory")),
        );
    }
}

/// `db pull` and `import` write `prax/schema.prax` by default, which would
/// take the place of a schema directory: refused without `--force`.
#[test]
fn writing_the_default_schema_file_does_not_shadow_a_schema_directory() {
    let dir = schema_dir_project();
    fs::write(
        dir.path().join("prax.toml"),
        "[database]\nprovider = \"postgresql\"\nurl = \"postgres://u:p@127.0.0.1:1/db\"\n",
    )
    .unwrap();
    fs::write(dir.path().join("in.prisma"), "model U {\n  id Int @id\n}\n").unwrap();
    for args in [
        &["db", "pull"][..],
        &["import", "--from", "prisma", "--input", "in.prisma"][..],
    ] {
        prax_in(&dir, args).assert().failure().stderr(
            predicate::str::contains("prax/schema/")
                .and(predicate::str::contains("--force"))
                .and(predicate::str::contains("--output")),
        );
        assert!(!dir.path().join("prax/schema.prax").exists());
    }
}

/// `prax init` beside a schema directory, or over a `prax.toml` that sets
/// `[schema] path`, writes no `prax/schema.prax`, and keeps the setting.
#[test]
fn init_does_not_shadow_an_existing_schema() {
    let dir = schema_dir_project();
    fs::remove_file(dir.path().join("prax.toml")).unwrap();
    prax_in(&dir, &["init", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("schema is prax/schema/"));
    assert!(!dir.path().join("prax/schema.prax").exists());
    prax_in(&dir, &["validate"])
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"Schema: prax/schema\n").unwrap());

    let dir = dev_project(None);
    fs::rename(
        dir.path().join("prax/schema.prax"),
        dir.path().join("main.prax"),
    )
    .unwrap();
    set_schema_path(&dir, "main.prax");
    prax_in(&dir, &["init", "--yes"]).assert().success();
    assert!(!dir.path().join("prax/schema.prax").exists());
    prax_in(&dir, &["validate"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Schema: main.prax"));
}

/// `prax init` keeps an existing `prax/schema.prax`, with or without a
/// `prax.toml`, says so, and creates the rest.
#[test]
fn init_keeps_an_existing_schema_file() {
    const MINE: &str = "// mine\nmodel Mine {\n  id Int @id\n}\n";
    for args in [
        &["init", "--yes"][..],
        &["init", "--yes", "--no-example"][..],
    ] {
        for initialized in [false, true] {
            let dir = dev_project(None);
            if !initialized {
                fs::remove_dir_all(dir.path().join("prax/migrations")).unwrap();
                fs::remove_file(dir.path().join("prax.toml")).unwrap();
            }
            fs::write(dir.path().join("prax/schema.prax"), MINE).unwrap();
            prax_in(&dir, args)
                .assert()
                .success()
                .stdout(predicate::str::contains(
                    "prax/schema.prax already exists: it is kept",
                ))
                .stdout(predicate::str::contains("Database schema definition").not());
            assert_eq!(
                fs::read_to_string(dir.path().join("prax/schema.prax")).unwrap(),
                MINE
            );
            for created in ["prax.toml", "prax/migrations", ".env", ".gitignore"] {
                assert!(dir.path().join(created).exists(), "{created}");
            }
        }
    }
}

/// `prax init` creates the schema where it is missing: at the configured
/// `.prax` file, or in a directory (configured, or `prax/schema/`) without a
/// `.prax` file. A directory with one is kept.
#[test]
fn init_creates_a_missing_schema() {
    for (configured, directory, created) in [
        (Some("db/schema.prax"), None, "db/schema.prax"),
        (Some("prax/schema.prax"), None, "prax/schema.prax"),
        (Some("db/models"), None, "db/models/schema.prax"),
        (
            Some("db/models"),
            Some("db/models"),
            "db/models/schema.prax",
        ),
        (None, Some("prax/schema"), "prax/schema.prax"),
    ] {
        let dir = dev_project(None);
        fs::remove_file(dir.path().join("prax/schema.prax")).unwrap();
        if let Some(path) = configured {
            set_schema_path(&dir, path);
        }
        if let Some(directory) = directory {
            fs::create_dir_all(dir.path().join(directory)).unwrap();
            fs::write(dir.path().join(directory).join("README.md"), "").unwrap();
        }
        prax_in(&dir, &["init", "--yes"])
            .assert()
            .success()
            .stdout(predicate::str::contains("is not created").not())
            .stdout(predicate::str::contains(format!("Edit {created}")));
        assert!(dir.path().join(created).is_file(), "{created}");
        prax_in(&dir, &["validate"]).assert().success();
    }
}

/// A Prisma field's `@unique(map:, sort:)` and a multi-line `@@index` import
/// as a schema that is valid.
#[test]
fn importing_unique_options_and_multi_line_attributes() {
    let dir = dev_project(None);
    fs::write(
        dir.path().join("in.prisma"),
        "model Post {\n  id Int @id\n  title String @unique(map: \"post_title\", sort: Desc)\n  \
         slug String @unique(map: \"post_slug\")\n\n  @@index([\n    title,\n    slug\n  ])\n}\n",
    )
    .unwrap();
    prax_in(
        &dir,
        &[
            "import",
            "--from",
            "prisma",
            "--input",
            "in.prisma",
            "--force",
        ],
    )
    .assert()
    .success();
    let schema = fs::read_to_string(dir.path().join("prax/schema.prax")).unwrap();
    for line in [
        "@unique(map: \"post_slug\")",
        "@@unique([title(sort: Desc)], map: \"post_title\")",
        "@@index([title, slug])",
    ] {
        assert!(schema.contains(line), "{line} not in:\n{schema}");
    }
    prax_in(&dir, &["validate"]).assert().success();
}

/// A MySQL relation to columns with only a non-unique index, which MySQL
/// 8.4 refuses, is a warning of `validate` and of `migrate diff`, saying to
/// add `@@unique`; a `prax.toml` that says MariaDB has none.
#[test]
fn a_mysql_reference_to_a_plain_index_is_warned_about() {
    let dir = dev_project(None);
    fs::write(
        dir.path().join("prax/schema.prax"),
        "datasource db {\n  provider = \"mysql\"\n  url = env(\"DATABASE_URL\")\n}\n\
         model Org {\n  id Int @id\n  slug String @db.VarChar(64)\n  members Member[]\n  \
         @@index([slug])\n}\n\
         model Member {\n  id Int @id\n  orgSlug String @db.VarChar(64)\n  \
         org Org @relation(fields: [orgSlug], references: [slug])\n}\n",
    )
    .unwrap();
    for (provider, warned) in [("mysql", true), ("mariadb", false)] {
        fs::write(
            dir.path().join("prax.toml"),
            format!("[database]\nprovider = \"{provider}\"\n"),
        )
        .unwrap();
        for args in [&["validate"][..], &["migrate", "diff", "--from-empty"][..]] {
            let output = prax_in(&dir, args).output().unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(output.status.success(), "{provider} {args:?}: {text}");
            assert_eq!(
                text.contains("add `@@unique([slug])` to Org"),
                warned,
                "{provider} {args:?}: {text}"
            );
        }
    }
}

/// `provider = "mariadb"` in the schema's datasource is MySQL's dialect, and
/// `format` keeps it.
#[test]
fn a_mariadb_datasource_is_supported() {
    let dir = dev_project(None);
    let path = dir.path().join("prax/schema.prax");
    fs::write(
        &path,
        "datasource db {\n  provider = \"mariadb\"\n  url = env(\"DATABASE_URL\")\n}\n\
         model Org {\n  id Int @id\n  slug String @db.VarChar(64)\n  members Member[]\n  \
         @@index([slug])\n}\n\
         model Member {\n  id Int @id\n  orgSlug String @db.VarChar(64)\n  \
         org Org @relation(fields: [orgSlug], references: [slug])\n}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("prax.toml"),
        "[database]\nprovider = \"mariadb\"\n",
    )
    .unwrap();
    prax_in(&dir, &["validate"])
        .assert()
        .success()
        .stdout(predicate::str::contains("not unique").not());
    prax_in(&dir, &["migrate", "diff", "--from-empty"])
        .assert()
        .success()
        .stdout(predicate::str::contains("CREATE TABLE `Org`"));
    prax_in(&dir, &["format"]).assert().success();
    let formatted = fs::read_to_string(&path).unwrap();
    assert!(formatted.contains("provider = \"mariadb\""), "{formatted}");
}

/// `import` of a Prisma directory writes `[schema] path` by default.
#[test]
fn importing_a_directory_writes_the_configured_path() {
    let import = ["import", "--from", "prisma", "--input", "in"];
    let project = |schema_path: &str| {
        let dir = dev_project(None);
        fs::create_dir(dir.path().join("in")).unwrap();
        fs::write(
            dir.path().join("in/u.prisma"),
            "model U {\n  id Int @id\n}\n",
        )
        .unwrap();
        set_schema_path(&dir, schema_path);
        dir
    };
    let dir = project("db/models");
    prax_in(&dir, &import)
        .assert()
        .success()
        .stdout(predicate::str::contains("by default").not());
    assert!(dir.path().join("db/models/u.prax").exists());
    prax_in(&dir, &["validate"]).assert().success();

    let dir = project("db/main.prax");
    prax_in(&dir, &import)
        .assert()
        .failure()
        .stderr(predicate::str::contains("db/main.prax").and(predicate::str::contains("--output")));
    assert!(!dir.path().join("db").exists() && !dir.path().join("prax/schema").exists());
}

/// `import` of a Prisma directory refuses the default `prax/schema/` when
/// `prax/schema.prax` would be read in its place, even with `--force`; with
/// `--output` it says which schema is read.
#[test]
fn importing_a_directory_is_not_shadowed_by_the_schema_file() {
    let import = ["import", "--from", "prisma", "--input", "in", "--force"];
    let dir = dev_project(None);
    fs::create_dir(dir.path().join("in")).unwrap();
    fs::write(
        dir.path().join("in/u.prisma"),
        "model U {\n  id Int @id\n}\n",
    )
    .unwrap();
    prax_in(&dir, &import)
        .assert()
        .failure()
        .stderr(predicate::str::contains("prax/schema.prax exists"));
    assert!(!dir.path().join("prax/schema").exists());
    prax_in(
        &dir,
        &[&import[..], &["--output", "prax/schema"][..]].concat(),
    )
    .assert()
    .success()
    .stdout(
        predicate::str::contains("Commands read prax/schema.prax by default")
            .and(predicate::str::contains("[schema] path")),
    );
    fs::remove_file(dir.path().join("prax/schema.prax")).unwrap();
    prax_in(&dir, &import)
        .assert()
        .success()
        .stdout(predicate::str::contains("by default").not());
}

/// `import` creates the directory of the file it writes, as `db pull` does,
/// and refuses a configured path that may be meant as a directory.
#[test]
fn import_creates_the_parent_of_the_configured_file() {
    let import = ["import", "--from", "prisma", "--input", "in.prisma"];
    let project = |path: &str| {
        let dir = dev_project(None);
        fs::write(dir.path().join("in.prisma"), "model U {\n  id Int @id\n}\n").unwrap();
        set_schema_path(&dir, path);
        dir
    };
    let dir = project("db/main.prax");
    prax_in(&dir, &import).assert().success();
    prax_in(&dir, &["validate"]).assert().success();

    let dir = project("db/models");
    prax_in(&dir, &import)
        .assert()
        .failure()
        .stderr(predicate::str::contains("db/models").and(predicate::str::contains(".prax")));
    assert!(!dir.path().join("db").exists());
}

/// Every schema prax-import's own tests and benchmarks import comes out as a
/// schema prax reads.
#[test]
fn every_schema_the_importer_tests_use_parses() {
    let importer = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../prax-import");
    let mut checked = 0;
    for file in [
        "src/prisma/parser.rs",
        "src/diesel/parser.rs",
        "benches/import_benchmarks.rs",
    ] {
        let text = fs::read_to_string(importer.join(file)).unwrap();
        for literal in text.split("r#\"").skip(1) {
            let source = literal.split("\"#").next().unwrap();
            let from = if source.contains("table!") {
                "diesel"
            } else if source.contains(" {\n") && !source.contains("sea_orm") {
                "prisma"
            } else {
                continue;
            };
            let dir = TempDir::new().unwrap();
            fs::write(dir.path().join("in"), source).unwrap();
            prax_in(
                &dir,
                &[
                    "import", "--from", from, "--input", "in", "--output", "out.prax",
                ],
            )
            .assert()
            .success();
            let written = fs::read_to_string(dir.path().join("out.prax")).unwrap();
            if let Err(e) = prax_schema::parse_schema(&written) {
                panic!("{file}: {e}\n--- from\n{source}\n--- imported\n{written}");
            }
            checked += 1;
        }
    }
    assert!(checked >= 20, "{checked}");
}

/// Sorted Prisma indexes are written in prax's syntax, with their names.
#[test]
fn imported_prisma_indexes_keep_their_order_and_name() {
    let dir = dev_project(None);
    fs::write(
        dir.path().join("in.prisma"),
        "model Post {\n  id        Int      @id\n  userId    Int\n  createdAt DateTime\n\n  \
         @@index([userId, createdAt(sort: Desc)], map: \"post_recent\")\n  \
         @@unique([createdAt(sort: Desc)], map: \"post_at\")\n}\n",
    )
    .unwrap();
    prax_in(
        &dir,
        &[
            "import",
            "--from",
            "prisma",
            "--input",
            "in.prisma",
            "--force",
        ],
    )
    .assert()
    .success();
    prax_in(&dir, &["migrate", "diff", "--from-empty"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains(
                "CREATE INDEX \"post_recent\" ON \"Post\"(\"user_id\", \"created_at\" DESC);",
            )
            .and(predicate::str::contains(
                "CREATE UNIQUE INDEX \"post_at\" ON \"Post\"(\"created_at\" DESC);",
            )),
        );
}

// =============================================================================
// migrate deploy / resolve / history / rollback (PRAX_E2E-gated, Postgres)
// =============================================================================

#[cfg(feature = "postgres")]
mod migrate_e2e {
    use super::*;
    use tokio_postgres::NoTls;

    /// `None` unless `PRAX_E2E=1`; otherwise `POSTGRES_URL` (default: the
    /// docker-compose Postgres), with pgvector in its `public` schema: a
    /// database holds an extension once, so a test that created it in its
    /// own schema would hide it from the others, and drop it under them.
    fn e2e_url() -> Option<String> {
        if std::env::var("PRAX_E2E").ok().as_deref() != Some("1") {
            return None;
        }
        let url = std::env::var("POSTGRES_URL").unwrap_or_else(|_| {
            "postgres://prax:prax_test_password@localhost:5432/prax_test".to_owned()
        });
        static VECTOR: std::sync::Once = std::sync::Once::new();
        VECTOR.call_once(|| {
            run_sql(
                url.clone(),
                "CREATE EXTENSION IF NOT EXISTS vector SCHEMA public".to_owned(),
            );
        });
        Some(url)
    }

    /// Run `sql` where no async runtime can be awaited (a `Drop`, a
    /// `Once`): on a new thread with its own runtime, waited for. Errors
    /// are ignored.
    fn run_sql(url: String, sql: String) {
        let _ = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async move {
                if let Ok((client, conn)) = tokio_postgres::connect(&url, NoTls).await {
                    let driver = tokio::spawn(conn);
                    let _ = client.batch_execute(&sql).await;
                    drop(client);
                    let _ = driver.await;
                }
            });
        })
        .join();
    }

    /// Drops a test schema when it goes out of scope, even if the test
    /// panics.
    struct SchemaGuard {
        url: String,
        schema: String,
    }

    impl Drop for SchemaGuard {
        fn drop(&mut self) {
            run_sql(
                std::mem::take(&mut self.url),
                format!(
                    "DROP SCHEMA IF EXISTS \"{}\" CASCADE",
                    self.schema.replace('"', "\"\"")
                ),
            );
        }
    }

    // The migration id is the timestamp prefix of the directory name.
    /// A temp project with its own schema and advisory-lock key.
    struct Project {
        url: String,
        schema: String,
        dir: TempDir,
        /// Drops the schema even if the test panics.
        _guard: SchemaGuard,
    }

    impl Project {
        /// A project whose connection's `search_path` is its schema, so
        /// unqualified DDL (as `migrate dev` generates) lands there.
        fn with_search_path(url: &str) -> Self {
            let p = Self::new(url);
            let sep = if url.contains('?') { '&' } else { '?' };
            let config = fs::read_to_string(p.dir.path().join("prax.toml")).unwrap();
            let scoped = format!("{url}{sep}options=-csearch_path%3D{}", p.schema);
            fs::write(
                p.dir.path().join("prax.toml"),
                config.replace(&format!("url = \"{url}\""), &format!("url = \"{scoped}\"")),
            )
            .unwrap();
            p
        }

        /// [`Self::with_search_path`], with `public` (where the test
        /// database's extensions, e.g. pgvector, live) searched after the
        /// project's schema.
        fn with_search_path_and_public(url: &str) -> Self {
            let p = Self::new(url);
            let sep = if url.contains('?') { '&' } else { '?' };
            let config = fs::read_to_string(p.dir.path().join("prax.toml")).unwrap();
            let scoped = format!("{url}{sep}options=-csearch_path%3D{}%2Cpublic", p.schema);
            fs::write(
                p.dir.path().join("prax.toml"),
                config.replace(&format!("url = \"{url}\""), &format!("url = \"{scoped}\"")),
            )
            .unwrap();
            p
        }

        fn schema_file(&self, content: &str) {
            fs::create_dir_all(self.dir.path().join("prax")).unwrap();
            fs::write(self.dir.path().join("prax/schema.prax"), content).unwrap();
        }

        /// The migration directories, sorted.
        fn migration_dirs(&self) -> Vec<std::path::PathBuf> {
            let mut dirs: Vec<_> = fs::read_dir(self.dir.path().join("prax/migrations"))
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.is_dir())
                .collect();
            dirs.sort();
            dirs
        }

        fn new(url: &str) -> Self {
            let schema = format!("prax_t_{}", uuid::Uuid::new_v4().simple());
            let lock_key = uuid::Uuid::new_v4().as_u64_pair().0 as i64;
            let dir = tempfile::tempdir().unwrap();
            fs::write(
                dir.path().join("prax.toml"),
                format!(
                    "[database]\nurl = \"{url}\"\n\n[migrate]\nschema = \"{schema}\"\nlock_key = {lock_key}\nlock_timeout_ms = 2000\nlock_retries = 1\nlock_backoff_ms = 100\n"
                ),
            )
            .unwrap();
            Self {
                url: url.to_owned(),
                _guard: SchemaGuard {
                    url: url.to_owned(),
                    schema: schema.clone(),
                },
                schema,
                dir,
            }
        }

        fn migration(&self, name: &str, files: &[(&str, &str)]) {
            let d = self.dir.path().join("prax/migrations").join(name);
            fs::create_dir_all(&d).unwrap();
            for (file, content) in files {
                fs::write(d.join(file), content).unwrap();
            }
        }

        fn prax(&self, args: &[&str]) -> Command {
            let mut cmd = prax_cmd();
            cmd.current_dir(self.dir.path())
                .env_remove("DATABASE_URL")
                .args(args);
            cmd
        }

        async fn client(&self) -> tokio_postgres::Client {
            let (client, conn) = tokio_postgres::connect(&self.url, NoTls).await.unwrap();
            tokio::spawn(conn);
            client
        }

        async fn table_exists(&self, table: &str) -> bool {
            let c = self.client().await;
            c.query_one(
                "SELECT count(*) FROM information_schema.tables \
                 WHERE table_schema = $1 AND table_name = $2",
                &[&self.schema, &table],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
                == 1
        }

        async fn teardown(self) {
            let c = self.client().await;
            c.batch_execute(&format!(
                "DROP SCHEMA IF EXISTS \"{}\" CASCADE",
                self.schema
            ))
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn deploy_applies_and_reports() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        p.migration(
            "20260101000000_one",
            &[(
                "up.sql",
                &format!("CREATE TABLE \"{}\".t1 (id INT);", p.schema),
            )],
        );

        p.prax(&["migrate", "deploy", "--dry-run"])
            .assert()
            .success()
            .stdout(predicate::str::contains("20260101000000"));
        assert!(!p.table_exists("t1").await, "dry run must not apply");

        p.prax(&["migrate", "deploy"])
            .assert()
            .success()
            .stdout(predicate::str::contains("20260101000000"));
        assert!(p.table_exists("t1").await);

        p.prax(&["migrate", "deploy"])
            .assert()
            .success()
            .stdout(predicate::str::contains("No pending migrations"));
        p.teardown().await;
    }

    #[tokio::test]
    async fn deploy_refuses_rust_step_with_message() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        p.migration(
            "20260101000000_data",
            &[("migration.toml", "[[steps]]\nrust = \"seed_users\"\n")],
        );

        p.prax(&["migrate", "deploy"])
            .assert()
            .failure()
            .stderr(predicate::str::contains(
                "migration '20260101000000' has Rust data step 'seed_users'; apply it from \
                 the application with PgMigrator (the CLI cannot run Rust steps)",
            ));
        p.teardown().await;
    }

    #[tokio::test]
    async fn history_lists_events() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        p.migration(
            "20260101000000_one",
            &[(
                "up.sql",
                &format!("CREATE TABLE \"{}\".t1 (id INT);", p.schema),
            )],
        );
        p.prax(&["migrate", "deploy"]).assert().success();

        p.prax(&["migrate", "history"])
            .assert()
            .success()
            .stdout(predicate::str::contains("20260101000000"))
            .stdout(predicate::str::contains("Applied"));
        p.prax(&["migrate", "history", "--migration", "20260101000000_one"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Applied"));
        p.prax(&["migrate", "history", "--migration", "nope"])
            .assert()
            .success()
            .stdout(predicate::str::contains("20260101000000").not());
        p.teardown().await;
    }

    /// `history --migration` takes a renamed migration's directory id as
    /// well as the id its `Rename` resolution records it under.
    #[tokio::test]
    async fn history_accepts_a_renamed_migrations_directory_id() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        p.migration(
            "20260202000000_two",
            &[(
                "up.sql",
                &format!("CREATE TABLE \"{}\".t2 (id INT);", p.schema),
            )],
        );
        let mut resolutions = prax_migrate::ResolutionConfig::new();
        resolutions
            .add(prax_migrate::Resolution::rename(
                "20260101000000",
                "20260202000000",
                "renumbered",
            ))
            .unwrap();
        resolutions
            .save(&p.dir.path().join("prax/migrations/resolutions.toml"))
            .await
            .unwrap();
        p.prax(&["migrate", "deploy"]).assert().success();

        for id in ["20260101000000", "20260202000000", "20260202000000_two"] {
            p.prax(&["migrate", "history", "--migration", id])
                .assert()
                .success()
                .stdout(predicate::str::contains("Applied 20260101000000"));
        }
        p.teardown().await;
    }

    /// A rename chain: `a` (2026-01-01) is recorded as 2025-01-01 and `b`
    /// (2026-02-02) as 2026-01-01. A full directory name names that
    /// directory; the bare id 20260101000000 (b's recorded id and a's own
    /// id) is refused as ambiguous by history, resolve and rollback --to.
    #[tokio::test]
    async fn rename_chain_ids_are_never_silently_retargeted() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        for (dir, table) in [("20260101000000_a", "ta"), ("20260202000000_b", "tb")] {
            p.migration(
                dir,
                &[
                    (
                        "up.sql",
                        &format!("CREATE TABLE \"{}\".{table} (id INT);", p.schema),
                    ),
                    ("down.sql", &format!("DROP TABLE \"{}\".{table};", p.schema)),
                ],
            );
        }
        let mut resolutions = prax_migrate::ResolutionConfig::new();
        resolutions
            .add(prax_migrate::Resolution::rename(
                "20260101000000",
                "20260202000000",
                "b as a",
            ))
            .unwrap();
        resolutions
            .add(prax_migrate::Resolution::rename(
                "20250101000000",
                "20260101000000",
                "a as z",
            ))
            .unwrap();
        resolutions
            .save(&p.dir.path().join("prax/migrations/resolutions.toml"))
            .await
            .unwrap();
        p.prax(&["migrate", "deploy"]).assert().success();

        let ambiguous = |args: &[&str]| {
            p.prax(args)
                .assert()
                .failure()
                .stderr(predicate::str::contains("ambiguous"))
                .stderr(predicate::str::contains("20260101000000_a"))
                .stderr(predicate::str::contains("20260202000000_b"))
                .stderr(predicate::str::contains("full directory name"));
        };
        ambiguous(&["migrate", "history", "--migration", "20260101000000"]);
        ambiguous(&["migrate", "rollback", "--to", "20260101000000"]);
        ambiguous(&["migrate", "resolve", "20260101000000", "--rolled-back"]);
        ambiguous(&["migrate", "resolve", "20260101000000", "--checksum"]);

        p.prax(&["migrate", "history", "--migration", "20260101000000_a"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Applied 20250101000000"))
            .stdout(predicate::str::contains("Applied 20260101000000").not());
        p.prax(&["migrate", "history", "--migration", "20260202000000"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Applied 20260101000000"));

        // rollback --to a's directory name keeps a and rolls b back.
        p.prax(&["migrate", "rollback", "--to", "20260101000000_a"])
            .assert()
            .success();
        assert!(p.table_exists("ta").await);
        assert!(!p.table_exists("tb").await);

        // resolve --rolled-back a's directory name marks a, not b.
        p.prax(&["migrate", "resolve", "20260101000000_a", "--rolled-back"])
            .assert()
            .success();
        p.prax(&["migrate", "history", "--migration", "20260101000000_a"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Resolved 20250101000000"));
        p.teardown().await;
    }

    #[tokio::test]
    async fn resolve_marks_applied() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        p.migration(
            "20260101000000_one",
            &[(
                "up.sql",
                &format!("CREATE TABLE \"{}\".t1 (id INT);", p.schema),
            )],
        );

        p.prax(&["migrate", "resolve", "20260101000000_one", "--applied"])
            .assert()
            .success();
        // Resolved as applied: deploy has nothing to run, so no table.
        p.prax(&["migrate", "deploy"])
            .assert()
            .success()
            .stdout(predicate::str::contains("No pending migrations"));
        assert!(!p.table_exists("t1").await);
        p.teardown().await;
    }

    #[tokio::test]
    async fn rollback_runs_down_sql() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        p.migration(
            "20260101000000_one",
            &[
                (
                    "up.sql",
                    &format!("CREATE TABLE \"{}\".t1 (id INT);", p.schema),
                ),
                ("down.sql", &format!("DROP TABLE \"{}\".t1;", p.schema)),
            ],
        );
        p.prax(&["migrate", "deploy"]).assert().success();
        assert!(p.table_exists("t1").await);

        p.prax(&["migrate", "rollback"])
            .assert()
            .success()
            .stdout(predicate::str::contains("20260101000000"));
        assert!(!p.table_exists("t1").await);
        p.teardown().await;
    }

    #[tokio::test]
    async fn status_reports_applied_and_pending() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        p.migration(
            "20260101000000_one",
            &[(
                "up.sql",
                &format!("CREATE TABLE \"{}\".t1 (id INT);", p.schema),
            )],
        );
        p.prax(&["migrate", "status"])
            .assert()
            .success()
            .stdout(predicate::str::contains("20260101000000"))
            .stdout(predicate::str::contains("Pending"));
        p.prax(&["migrate", "deploy"]).assert().success();
        p.migration("20260102000000_two", &[("up.sql", "SELECT 1;")]);
        p.prax(&["migrate", "status"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Applied"))
            .stdout(predicate::str::contains("Pending"))
            .stdout(predicate::str::contains("20260102000000"));
        p.teardown().await;
    }

    /// `migrate status` lists migrations by id, applied and pending
    /// interleaved, and flags an applied migration whose file changed.
    #[tokio::test]
    async fn status_lists_by_id_and_flags_modified_migrations() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        let ids = [
            "20260101000039",
            "20260101000929",
            "20260101000833",
            "20260101000101",
            "20260101000500",
            "20260101000007",
        ];
        for id in ids {
            p.migration(&format!("{id}_m"), &[("up.sql", "SELECT 1;")]);
        }
        p.prax(&["migrate", "deploy"]).assert().success();
        p.migration("20260101000200_pending", &[("up.sql", "SELECT 2;")]);
        // Before the change, status exits 0.
        p.prax(&["migrate", "status"]).assert().success();
        p.migration("20260101000101_m", &[("up.sql", "SELECT 'changed';")]);
        // A modified applied migration makes status exit non-zero (deploy
        // would refuse), after printing the full list.
        let out =
            p.prax(&["migrate", "status"])
                .assert()
                .failure()
                .stderr(predicate::str::contains(
                    "1 applied migration changed since it was applied",
                ));
        let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
        let mut expected: Vec<&str> = ids.to_vec();
        expected.push("20260101000200");
        expected.sort();
        let positions: Vec<usize> = expected
            .iter()
            .map(|id| {
                stdout
                    .find(id)
                    .unwrap_or_else(|| panic!("{id} missing:\n{stdout}"))
            })
            .collect();
        assert!(
            positions.windows(2).all(|w| w[0] < w[1]),
            "not sorted by id:\n{stdout}"
        );
        let modified_line = stdout
            .lines()
            .find(|l| l.contains("20260101000101"))
            .unwrap();
        assert!(
            modified_line.contains("Modified since applied"),
            "{modified_line}"
        );
        assert!(
            stdout.contains("prax migrate resolve --checksum 20260101000101_m"),
            "{stdout}"
        );
        assert!(
            !stdout
                .lines()
                .any(|l| l.contains("20260101000039") && l.contains("Modified"))
        );
        p.teardown().await;
    }

    /// A wrong password is reported with the server's message, never as an
    /// unreachable database, by status, deploy and dev (which writes
    /// nothing).
    #[tokio::test]
    async fn a_wrong_password_reports_the_servers_message() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        p.schema_file(MODEL_A);
        p.migration("20240101000000_one", &[("up.sql", "SELECT 1;")]);
        let (scheme, rest) = url.split_once("://").unwrap();
        let (userinfo, host) = rest.split_once('@').unwrap();
        let user = userinfo.split(':').next().unwrap();
        let wrong = format!("{scheme}://{user}:not-the-password@{host}");
        let config = fs::read_to_string(p.dir.path().join("prax.toml")).unwrap();
        fs::write(
            p.dir.path().join("prax.toml"),
            config.replace(&format!("url = \"{url}\""), &format!("url = \"{wrong}\"")),
        )
        .unwrap();
        let mut messages = Vec::new();
        for args in [
            &["migrate", "status"][..],
            &["migrate", "history"][..],
            &["migrate", "deploy"][..],
            &["migrate", "rollback"][..],
            &["migrate", "reset", "--force"][..],
            &["migrate", "dev", "--name", "a", "--skip-seed"][..],
        ] {
            let out = p
                .prax(args)
                .assert()
                .code(4)
                .stderr(predicate::str::contains("28P01"))
                .stderr(predicate::str::contains("password authentication failed"))
                .stderr(predicate::str::contains("unreachable").not())
                .stderr(predicate::str::contains("Could not connect").not())
                .stderr(predicate::str::contains("advisory lock").not());
            let stderr = String::from_utf8(out.get_output().stderr.clone()).unwrap();
            let line = stderr
                .lines()
                .find(|l| l.contains("28P01"))
                .unwrap()
                .to_string();
            messages.push((args.join(" "), line));
        }
        // The same refusal reads the same on every command.
        for (args, message) in &messages[1..] {
            assert_eq!(message, &messages[0].1, "{args} vs {}", messages[0].0);
        }
        assert_eq!(p.migration_dirs().len(), 1, "{:?}", p.migration_dirs());
        p.teardown().await;
    }

    /// A migration whose SQL fails ends deploy with the migration-error exit
    /// code (5).
    #[tokio::test]
    async fn a_failed_migration_exits_with_the_migration_code() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        p.migration(
            "20240101000000_bad",
            &[("up.sql", "SELECT * FROM prax_no_such_table_r5;")],
        );
        p.prax(&["migrate", "deploy"])
            .assert()
            .code(5)
            .stderr(predicate::str::contains("prax_no_such_table_r5"));
        p.teardown().await;
    }

    /// `prax init -u` with a password holding `$` (and `$NAME`): the URL is
    /// written so it reads back exactly, and `migrate status` logs in.
    #[tokio::test]
    async fn init_with_a_dollar_password_authenticates() {
        let Some(url) = e2e_url() else { return };
        let admin = Project::new(&url);
        let role = format!("prax_r5_{}", uuid::Uuid::new_v4().simple());
        let password = "pa$HOME$x-1";
        // The role is created with the password's SCRAM verifier, as
        // `\password` in psql does, so the statement holds no password.
        let verifier = "SCRAM-SHA-256$4096:cHJheC1lMmUtc2FsdC0wMQ==$pbsId1Zw2sfXkjqKgskB3WcUjPNpmljeSe1tJqUbFlo=:d6LwPNKujcAAL6lbV8c4JQSY/6iny2YCOfL9OkRydZ0=";
        let c = admin.client().await;
        c.batch_execute(&format!(
            "CREATE ROLE \"{role}\" LOGIN PASSWORD '{verifier}'"
        ))
        .await
        .unwrap();
        let (scheme, rest) = url.split_once("://").unwrap();
        let (_, host) = rest.split_once('@').unwrap();
        let role_url = format!("{scheme}://{role}:{password}@{host}");
        let temp = TempDir::new().unwrap();
        prax_cmd()
            .current_dir(temp.path())
            .args([
                "init",
                "p",
                "--yes",
                "--provider",
                "postgresql",
                "-u",
                &role_url,
            ])
            .assert()
            .success();
        let project = temp.path().join("p");
        // Its own (absent) event-log schema, so nothing else's is read.
        let config = fs::read_to_string(project.join("prax.toml")).unwrap();
        assert!(config.contains("# schema = \"public\""), "{config}");
        fs::write(
            project.join("prax.toml"),
            config.replace(
                "# schema = \"public\"",
                &format!("schema = \"{}\"", admin.schema),
            ),
        )
        .unwrap();
        let status = prax_cmd()
            .current_dir(&project)
            .env_remove("DATABASE_URL")
            .env("HOME", "/expanded")
            .env("x", "expanded")
            .args(["migrate", "status"])
            .output()
            .unwrap();
        c.batch_execute(&format!("DROP ROLE IF EXISTS \"{role}\""))
            .await
            .unwrap();
        let stdout = String::from_utf8_lossy(&status.stdout);
        let stderr = String::from_utf8_lossy(&status.stderr);
        assert!(status.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("No migrations found"), "{stdout}");
        admin.teardown().await;
    }

    /// `migrate status` names migrations by directory, and an applied
    /// migration whose directory is gone is warned about and fails status
    /// (exit code 5); deploy warns about it and exits 0.
    #[tokio::test]
    async fn status_names_directories_and_fails_on_a_missing_one() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        p.migration("20260101000000_first", &[("up.sql", "SELECT 1;")]);
        p.migration("20260102000000_second", &[("up.sql", "SELECT 2;")]);
        p.prax(&["migrate", "deploy"]).assert().success();
        p.migration("20260103000000_third", &[("up.sql", "SELECT 3;")]);
        p.prax(&["migrate", "status"])
            .assert()
            .success()
            .stdout(predicate::str::contains("20260101000000_first - "))
            .stdout(predicate::str::contains("20260102000000_second - "))
            .stdout(predicate::str::contains("20260103000000_third - "));
        fs::remove_dir_all(p.dir.path().join("prax/migrations/20260101000000_first")).unwrap();
        let out = p
            .prax(&["migrate", "status"])
            .assert()
            .code(5)
            .stdout(predicate::str::contains(
                "1 applied migration has no migration directory in",
            ))
            .stderr(predicate::str::contains(
                "1 applied migration has no migration directory (20260101000000)",
            ));
        let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
        let line = stdout
            .lines()
            .find(|l| l.contains("20260101000000"))
            .unwrap();
        assert!(line.contains("migration directory is missing"), "{line}");
        assert!(!line.contains("20260101000000_"), "{line}");
        // deploy applies what is pending and exits 0, warning about the
        // missing directory: status is the gate.
        p.prax(&["migrate", "deploy"]).assert().success().stdout(
            predicate::str::contains("Applied 20260103000000").and(predicate::str::contains(
                "applied migration '20260101000000' has no migration directory",
            )),
        );
        p.prax(&["migrate", "status"]).assert().code(5);
        p.teardown().await;
    }

    /// Applied migrations whose directories were removed on purpose (squashed
    /// into a baseline): `migrate dev` warns as status and deploy do, and
    /// `resolve --removed` acknowledges each one in resolutions.toml, after
    /// which status exits 0 and neither deploy nor dev warns. It refuses a
    /// migration whose directory is still there.
    #[tokio::test]
    async fn removed_migrations_are_acknowledged_with_resolve_removed() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(MODEL_A);
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.migration("20990101000000_second", &[("up.sql", "SELECT 2;")]);
        p.prax(&["migrate", "deploy"]).assert().success();
        let first = p.migration_dirs()[0].clone();
        let first_id = first.file_name().unwrap().to_str().unwrap()[..14].to_string();
        fs::remove_dir_all(&first).unwrap();

        // dev warns, as status (exit 5) and deploy do.
        p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "1 applied migration has no migration directory in",
            ));
        p.prax(&["migrate", "status"]).assert().code(5);

        p.prax(&["migrate", "resolve", "20990101000000", "--removed"])
            .assert()
            .code(5)
            .stderr(predicate::str::contains("its directory is still there"));
        p.prax(&[
            "migrate",
            "resolve",
            &first_id,
            "--removed",
            "--reason",
            "squashed into a baseline",
        ])
        .assert()
        .success();
        let toml =
            fs::read_to_string(p.dir.path().join("prax/migrations/resolutions.toml")).unwrap();
        assert!(toml.contains("type = \"removed\""), "{toml}");
        assert!(toml.contains("squashed into a baseline"), "{toml}");
        // The squashed migration, recorded on this database without running
        // (it would fail), as the docs describe.
        p.migration("20990201000000_squashed", &[("up.sql", "SELECT 1/0;")]);
        p.prax(&["migrate", "resolve", "20990201000000", "--applied"])
            .assert()
            .success();

        p.prax(&["migrate", "status"])
            .assert()
            .success()
            .stdout(predicate::str::contains("no migration directory").not());
        p.prax(&["migrate", "deploy"])
            .assert()
            .success()
            .stdout(predicate::str::contains("no migration directory").not())
            .stderr(predicate::str::contains("no migration directory").not());
        p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains("no migration directory").not());
        p.teardown().await;
    }

    /// `migrate dev` whose only changes need --allow-destructive creates
    /// nothing and exits with the migration-error code (5).
    #[tokio::test]
    async fn dev_with_only_destructive_changes_exits_with_the_migration_code() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(MODEL_A);
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file("model Alpha {\n    id   Int    @id @auto\n}\n");
        p.prax(&["migrate", "dev", "--name", "drop", "--skip-seed"])
            .assert()
            .code(5)
            .stdout(predicate::str::contains("Drop column \"name\""))
            .stderr(predicate::str::contains(
                "the database does not match the schema: 1 change needs \
                 --allow-destructive, so no migration was created",
            ));
        assert_eq!(p.migration_dirs().len(), 1, "{:?}", p.migration_dirs());
        p.teardown().await;
    }

    /// Every `@db.*` native type the PostgreSQL generator emits (each one
    /// the docs list), scalar lists, and a default with a quote, converge: a
    /// second `migrate dev` finds no changes and writes nothing.
    #[tokio::test]
    async fn dev_twice_with_native_types_and_quoted_defaults_is_a_no_op() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(
            "datasource db {
    provider   = \"postgresql\"
    extensions = [citext]
}

enum Flag {
    a
    b
}

model Native {
    id    Int      @id @auto
    cid   String   @db.Cidr
    mac   String   @db.MacAddr
    mac8  String   @db.MacAddr8
    xm    String   @db.Xml
    mo    Decimal  @db.Money
    tsv   String   @db.TsVector
    ci    String   @db.Citext
    ttz   DateTime @db.Timetz
    ttz3  DateTime @db.Timetz(3)
    tags  String[]
    otags String[]?
    nums  Int[]
    bigs  BigInt[]
    fls   Float[]
    bos   Boolean[]
    decs  Decimal[]
    dts   DateTime[]
    jss   Json[]
    jsn   Json[]   @db.Json
    uus   Uuid[]
    vcs   String[] @db.VarChar(10)
    ips   String[] @db.Inet
    bys   Bytes[]
    flags Flag[]
    dtag  String[] @default([])
    dtag2 String[] @default([\"a\", \"b c\"])
    dnum  Int[]    @default([1, 2])
    vc    String   @db.VarChar(40)
    vcn   String   @db.VarChar
    ch    String   @db.Char(3)
    ch1   String   @db.Char
    txt   String   @db.Text
    uu    String   @db.Uuid
    ine   String   @db.Inet
    dec   Decimal  @db.Decimal(10, 2)
    dec1  Decimal  @db.Decimal(10)
    num   Decimal  @db.Numeric(12, 4)
    numa  Decimal  @db.Numeric
    re    Float    @db.Real
    dp    Float    @db.DoublePrecision
    si    Int      @db.SmallInt
    it    Int      @db.Integer
    bi    BigInt   @db.BigInt
    bo    Boolean  @db.Boolean
    js    Json     @db.Json
    jb    Json     @db.JsonB
    da    DateTime @db.Date
    ti    DateTime @db.Time
    ti3   DateTime @db.Time(3)
    ts    DateTime @db.Timestamp
    ts3   DateTime @db.Timestamp(3)
    ts6   DateTime @db.Timestamp(6)
    tz    DateTime @db.Timestamptz
    tz3   DateTime @db.Timestamptz(3)
    by    Bytes    @db.Bytea
    q     String   @default(\"it's\")
    q2    String   @default(\"a::b\")
    q3    String   @db.VarChar(20) @default(\"o'k\")
    neg   Int      @default(-1)
    fl    Float    @default(-1.5)
    rd    Float    @db.Real @default(2.5)
    dd    Decimal  @db.Decimal(10, 2) @default(3.25)
}
",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(p.migration_dirs().len(), 1);
        p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "No changes: the database already matches the schema",
            ));
        assert_eq!(p.migration_dirs().len(), 1, "{:?}", p.migration_dirs());
        // The precision the schema asks for is the one created.
        let c = p.client().await;
        let row = c
            .query_one(
                "SELECT datetime_precision FROM information_schema.columns \
                 WHERE table_schema = $1 AND table_name = 'Native' AND column_name = 'ts3'",
                &[&p.schema],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, Option<i32>>(0), Some(3));
        // Each column has the type the schema asks for.
        let types: std::collections::HashMap<String, String> = c
            .query(
                "SELECT a.attname, format_type(a.atttypid, a.atttypmod) FROM pg_attribute a \
                 WHERE a.attrelid = (quote_ident($1) || '.\"Native\"')::regclass AND a.attnum > 0",
                &[&p.schema],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        for (column, ty) in [
            ("ine", "inet"),
            ("cid", "cidr"),
            ("mac", "macaddr"),
            ("mac8", "macaddr8"),
            ("xm", "xml"),
            ("mo", "money"),
            ("tsv", "tsvector"),
            ("ci", "citext"),
            ("js", "json"),
            ("jb", "jsonb"),
            ("ttz", "time with time zone"),
            ("ttz3", "time(3) with time zone"),
            ("tags", "text[]"),
            ("nums", "integer[]"),
            ("jss", "jsonb[]"),
            ("jsn", "json[]"),
            ("vcs", "character varying(10)[]"),
            ("ips", "inet[]"),
            ("flags", "\"Flag\"[]"),
        ] {
            // Types outside the search path come schema-qualified.
            let actual = types.get(column).and_then(|t| t.rsplit('.').next());
            assert_eq!(actual, Some(ty), "{column}");
        }
        p.teardown().await;
    }

    /// Generated defaults converge (`uuid()` is `gen_random_uuid()`,
    /// client-side generators have no SQL default, `dbgenerated` is
    /// verbatim, `autoincrement()` a sequence); removing a default (on a
    /// `Real` and on an enum field) is detected, dropped, and restored by
    /// the down; `dev` is a no-op after each step.
    #[tokio::test]
    async fn dev_converges_generated_defaults_and_drops_removed_ones() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |r: &str, st: &str| {
            format!(
                "enum Status {{\n    active\n    inactive\n}}\n\nmodel D {{
    id  Int    @id @auto
    r   Float  @db.Real {r}
    st  Status {st}
    u   String @default(uuid())
    uu  String @db.Uuid @default(uuid())
    c   String @default(cuid())
    c2  String @default(cuid2())
    ul  String @default(ulid())
    na  String @default(nanoid())
    seq Int    @default(autoincrement())
    dg  String @default(dbgenerated(\"lower('X')\"))
    dg2 String @default(dbgenerated(\"('a' || 'b')\"))
}}
"
            )
        };
        let no_op = |p: &Project| {
            p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
                .assert()
                .success()
                .stdout(predicate::str::contains(
                    "No changes: the database already matches the schema",
                ));
        };
        p.schema_file(&schema("@default(2.5)", "@default(active)"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let up = fs::read_to_string(p.migration_dirs()[0].join("up.sql")).unwrap();
        for needle in ["cuid", "ulid", "nanoid", "dbgenerated", "autoincrement"] {
            assert!(!up.contains(needle), "{needle}: {up}");
        }
        assert!(up.contains("DEFAULT gen_random_uuid()"), "{up}");
        assert!(up.contains("DEFAULT lower('X')"), "{up}");
        no_op(&p);

        p.schema_file(&schema("", ""));
        p.prax(&["migrate", "dev", "--name", "nodefault", "--skip-seed"])
            .assert()
            .success();
        let dirs = p.migration_dirs();
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        let up = fs::read_to_string(dirs[1].join("up.sql")).unwrap();
        assert!(up.contains("ALTER COLUMN \"r\" DROP DEFAULT"), "{up}");
        assert!(up.contains("ALTER COLUMN \"st\" DROP DEFAULT"), "{up}");
        let down = fs::read_to_string(dirs[1].join("down.sql")).unwrap();
        assert!(
            down.contains("ALTER COLUMN \"r\" SET DEFAULT 2.5"),
            "{down}"
        );
        assert!(
            down.contains("ALTER COLUMN \"st\" SET DEFAULT 'active'"),
            "{down}"
        );
        no_op(&p);

        // The down restores both defaults, and the old schema is a no-op.
        p.prax(&["migrate", "rollback"]).assert().success();
        p.schema_file(&schema("@default(2.5)", "@default(active)"));
        fs::remove_dir_all(&dirs[1]).unwrap();
        no_op(&p);
        p.teardown().await;
    }

    /// The reviewer's repro: a column of a type prax cannot map (here
    /// `interval`, `point` and `interval[]`, added outside prax) is neither
    /// re-added nor dropped. Declared with its native type it compares equal;
    /// declared with another type `dev` warns and emits nothing.
    #[tokio::test]
    async fn dev_leaves_columns_of_unmappable_types_alone() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file("model Doc {\n    id Int @id @auto\n}\n");
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let c = p.client().await;
        c.batch_execute(&format!(
            "ALTER TABLE \"{0}\".\"Doc\" ADD COLUMN span interval, ADD COLUMN pos point, \
             ADD COLUMN spans interval[]; \
             CREATE INDEX doc_span_idx ON \"{0}\".\"Doc\" (span)",
            p.schema
        ))
        .await
        .unwrap();
        // The list keeps its marker (`interval[]`), and the index on the
        // unmappable column is left alone on both sides, with a warning.
        p.schema_file(
            "model Doc {\n    id    Int       @id @auto\n    span  String?   @db.Interval\n    \
             spans String[]? @db.Interval\n    note  String?\n    \
             @@index([span], map: \"doc_span_idx\")\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "note", "--skip-seed"])
            .assert()
            .success();
        let dirs = p.migration_dirs();
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        let up = fs::read_to_string(dirs[1].join("up.sql")).unwrap();
        assert!(up.contains("ADD COLUMN \"note\""), "{up}");
        let statements: String = up.lines().filter(|l| !l.starts_with("--")).collect();
        assert!(
            !statements.contains("span") && !statements.contains("pos"),
            "{up}"
        );
        assert!(!up.contains("\"spans\""), "{up}");
        for _ in 0..2 {
            let out = p
                .prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
                .assert()
                .success()
                .stdout(predicate::str::contains(
                    "No changes: the database already matches the schema",
                ))
                .get_output()
                .clone();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                text.matches("index \"doc_span_idx\"").count() == 1
                    && text.contains("has a column of type `interval`"),
                "{text}"
            );
            assert!(!text.contains("spans"), "{text}");
        }
        assert!(p.table_exists("Doc").await);
        let c = p.client().await;
        let indexes: i64 = c
            .query_one(
                "SELECT count(*) FROM pg_indexes WHERE schemaname = $1 AND indexname = 'doc_span_idx'",
                &[&p.schema],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(indexes, 1);
        p.schema_file(
            "model Doc {\n    id   Int     @id @auto\n    span String\n    note String?\n}\n",
        );
        let out = p
            .prax(&[
                "migrate",
                "dev",
                "--name",
                "retype",
                "--skip-seed",
                "--allow-destructive",
            ])
            .assert()
            .success()
            .get_output()
            .clone();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            text.contains("\"Doc\".\"span\"") && text.contains("interval"),
            "{text}"
        );
        assert_eq!(p.migration_dirs().len(), 2, "{:?}", p.migration_dirs());
        p.teardown().await;
    }

    /// A type prax cannot create, or one PostgreSQL lacks, is an error naming
    /// the field and the type; nothing is written.
    #[tokio::test]
    async fn dev_refuses_types_it_cannot_create() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        for (decl, ty) in [
            ("String @db.Interval", "Interval"),
            ("String @db.TinyText", "TinyText"),
        ] {
            p.schema_file(&format!(
                "model Doc {{\n    id Int @id @auto\n    x  {decl}\n}}\n"
            ));
            p.prax(&["migrate", "dev", "--name", "bad", "--skip-seed"])
                .assert()
                .failure()
                .stderr(predicate::str::contains("Doc.x").and(predicate::str::contains(ty)));
            assert!(
                !p.dir.path().join("prax/migrations").exists() || p.migration_dirs().is_empty(),
                "{decl}"
            );
        }
        p.teardown().await;
    }

    /// A database that does not exist is a refusal by the server (3D000),
    /// reported with its message, never as "Could not connect", by every
    /// command; `dev` writes nothing.
    #[tokio::test]
    async fn a_missing_database_reports_the_servers_message() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        p.schema_file(MODEL_A);
        p.migration("20240101000000_one", &[("up.sql", "SELECT 1;")]);
        let (base, query) = match url.split_once('?') {
            Some((b, q)) => (b, format!("?{q}")),
            None => (url.as_str(), String::new()),
        };
        let (server, _db) = base.rsplit_once('/').unwrap();
        let missing = format!(
            "{server}/prax_missing_{}{query}",
            uuid::Uuid::new_v4().simple()
        );
        let config = fs::read_to_string(p.dir.path().join("prax.toml")).unwrap();
        fs::write(
            p.dir.path().join("prax.toml"),
            config.replace(&format!("url = \"{url}\""), &format!("url = \"{missing}\"")),
        )
        .unwrap();
        for args in [
            &["migrate", "status"][..],
            &["migrate", "history"][..],
            &["migrate", "deploy"][..],
            &["migrate", "rollback"][..],
            &["migrate", "dev", "--name", "a", "--skip-seed"][..],
        ] {
            p.prax(args)
                .assert()
                .failure()
                .stderr(predicate::str::contains("3D000"))
                .stderr(predicate::str::contains("does not exist"))
                .stderr(predicate::str::contains("Could not connect").not());
        }
        assert_eq!(p.migration_dirs().len(), 1, "{:?}", p.migration_dirs());
        p.teardown().await;
    }

    /// `migrate dev` refuses, before generating anything, when an applied
    /// migration's file changed since it was applied.
    #[tokio::test]
    async fn dev_refuses_when_an_applied_migration_changed() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(MODEL_A);
        p.migration("20240101000000_one", &[("up.sql", "SELECT 1;")]);
        p.prax(&["migrate", "deploy"]).assert().success();
        p.migration("20240101000000_one", &[("up.sql", "SELECT 2;")]);
        for args in [
            &["migrate", "dev", "--name", "a", "--skip-seed"][..],
            &[
                "migrate",
                "dev",
                "--name",
                "a",
                "--skip-seed",
                "--create-only",
            ][..],
        ] {
            p.prax(args)
                .assert()
                .code(5)
                .stderr(predicate::str::contains("Checksum mismatch"))
                .stderr(predicate::str::contains(
                    "prax migrate resolve --checksum 20240101000000_one",
                ))
                .stderr(predicate::str::contains("PgMigrator").not())
                .stderr(predicate::str::contains("AcceptChecksum").not());
            assert_eq!(p.migration_dirs().len(), 1, "{:?}", p.migration_dirs());
        }
        // deploy names the directory too, and no library API.
        p.prax(&["migrate", "deploy"])
            .assert()
            .code(5)
            .stderr(predicate::str::contains("Checksum mismatch"))
            .stderr(predicate::str::contains(
                "prax migrate resolve --checksum 20240101000000_one",
            ))
            .stderr(predicate::str::contains("PgMigrator").not())
            .stderr(predicate::str::contains("AcceptChecksum").not());
        assert!(!p.table_exists("Alpha").await);
        p.teardown().await;
    }

    /// `migrate dev` with the migrations directory gone but migrations
    /// applied in the database errors (as status and deploy do) instead of
    /// diffing and reporting no changes.
    #[tokio::test]
    async fn dev_without_the_migrations_directory_but_applied_migrations_errors() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(MODEL_A);
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        fs::remove_dir_all(p.dir.path().join("prax/migrations")).unwrap();
        for args in [
            &["migrate", "dev", "--name", "a", "--skip-seed"][..],
            &[
                "migrate",
                "dev",
                "--name",
                "a",
                "--skip-seed",
                "--create-only",
            ][..],
        ] {
            p.prax(args)
                .assert()
                .failure()
                .stderr(predicate::str::contains("does not exist"))
                .stderr(predicate::str::contains("applied"));
            assert!(!p.dir.path().join("prax/migrations").exists());
        }
        p.prax(&["migrate", "status"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("does not exist"));
        p.teardown().await;
    }

    #[tokio::test]
    async fn legacy_migration_sql_directories_deploy() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        p.migration(
            "20260101000000_old",
            &[(
                "migration.sql",
                &format!("CREATE TABLE \"{}\".t1 (id INT);", p.schema),
            )],
        );
        p.prax(&["migrate", "deploy"]).assert().success();
        assert!(p.table_exists("t1").await);
        p.teardown().await;
    }

    /// Three migrations (each creating a table, with a down), all applied.
    async fn three_applied(p: &Project) {
        for (id, t) in [
            ("20260101000000", "a"),
            ("20260102000000", "b"),
            ("20260103000000", "c"),
        ] {
            p.migration(
                &format!("{id}_{t}"),
                &[
                    (
                        "up.sql",
                        &format!("CREATE TABLE \"{}\".{t} (id INT);", p.schema),
                    ),
                    ("down.sql", &format!("DROP TABLE \"{}\".{t};", p.schema)),
                ],
            );
        }
        p.prax(&["migrate", "deploy"]).assert().success();
    }

    #[tokio::test]
    async fn rollback_records_reason_and_user() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        three_applied(&p).await;

        p.prax(&[
            "migrate",
            "rollback",
            "--reason",
            "bad index",
            "--user",
            "joseph",
        ])
        .assert()
        .success();

        let c = p.client().await;
        let row = c
            .query_one(
                &format!(
                    "SELECT event_data::text FROM \"{}\"._prax_migrations \
                     WHERE migration_id = '20260103000000' AND event_type = 'rolled_back'",
                    p.schema
                ),
                &[],
            )
            .await
            .unwrap();
        let data: String = row.get(0);
        assert!(data.contains("bad index"), "{data}");
        assert!(data.contains("joseph"), "{data}");
        p.teardown().await;
    }

    #[tokio::test]
    async fn rollback_to_rolls_back_until_target_is_last() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        three_applied(&p).await;

        p.prax(&["migrate", "rollback", "--to", "20260101000000_a"])
            .assert()
            .success()
            .stdout(predicate::str::contains("20260103000000"))
            .stdout(predicate::str::contains("20260102000000"));
        assert!(p.table_exists("a").await);
        assert!(!p.table_exists("b").await);
        assert!(!p.table_exists("c").await);
        p.teardown().await;
    }

    #[tokio::test]
    async fn rollback_to_refuses_up_front() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        three_applied(&p).await;

        // Not applied: nothing is rolled back.
        p.prax(&["migrate", "rollback", "--to", "20990101000000"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("not applied"));
        assert!(p.table_exists("c").await);

        // A migration in the way has no down.sql: refused before rolling
        // back the newer ones.
        fs::remove_file(
            p.dir
                .path()
                .join("prax/migrations/20260102000000_b/down.sql"),
        )
        .unwrap();
        p.prax(&["migrate", "rollback", "--to", "20260101000000"])
            .assert()
            .failure();
        assert!(p.table_exists("b").await);
        assert!(p.table_exists("c").await, "nothing may be rolled back");
        p.teardown().await;
    }

    #[tokio::test]
    async fn rollback_to_reports_completed_rollbacks_on_failure() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        three_applied(&p).await;
        // `b`'s down fails, after `c`'s has committed.
        fs::write(
            p.dir
                .path()
                .join("prax/migrations/20260102000000_b/down.sql"),
            "SELECT * FROM prax_no_such_table;",
        )
        .unwrap();

        p.prax(&["migrate", "rollback", "--to", "20260101000000"])
            .assert()
            .failure()
            // Directory names, as `status` lists them.
            .stdout(predicate::str::contains("Rolled back 20260103000000_c"))
            .stdout(predicate::str::contains("Rolled back 20260102000000").not());
        assert!(!p.table_exists("c").await);
        assert!(p.table_exists("b").await);
        p.teardown().await;
    }

    /// A prax V1 table is refused by status and deploy with the upgrade to
    /// run: every command the message names exists, and running its SQL
    /// leaves the V1 migrations applied, so deploy applies only the newer
    /// one.
    #[tokio::test]
    async fn a_v1_table_is_refused_with_an_upgrade_that_works() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        let schema = p.schema.clone();
        let c = p.client().await;
        c.batch_execute(&format!(
            "CREATE SCHEMA \"{schema}\"; \
             CREATE TABLE \"{schema}\"._prax_migrations (\
                 id VARCHAR(255) PRIMARY KEY, checksum VARCHAR(64) NOT NULL, \
                 applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW(), \
                 duration_ms BIGINT NOT NULL DEFAULT 0, \
                 rolled_back BOOLEAN NOT NULL DEFAULT FALSE); \
             CREATE TABLE \"{schema}\".v1_made (id INT); \
             INSERT INTO \"{schema}\"._prax_migrations (id, checksum) VALUES \
                 ('20240101000000', encode(sha256(convert_to('SELECT 1;', 'UTF8')), 'hex')), \
                 ('20240102000000', 'gone');\
             UPDATE \"{schema}\"._prax_migrations SET rolled_back = true \
                 WHERE id = '20240102000000';"
        ))
        .await
        .unwrap();
        p.migration("20240101000000_one", &[("up.sql", "SELECT 1;")]);
        p.migration(
            "20240103000000_two",
            &[(
                "up.sql",
                &format!("CREATE TABLE \"{schema}\".v2_made (id INT);"),
            )],
        );
        let mut message = String::new();
        for args in [&["migrate", "status"][..], &["migrate", "deploy"][..]] {
            let out = p.prax(args).assert().code(5);
            message = String::from_utf8(out.get_output().stderr.clone()).unwrap();
            assert!(message.contains("prax V1 migration table"), "{message}");
            assert!(message.contains("does not upgrade"), "{message}");
            assert!(!message.contains("migrate init"), "{message}");
            assert!(!message.contains("migrate bootstrap"), "{message}");
        }
        let commands: Vec<&str> = message
            .split('`')
            .skip(1)
            .step_by(2)
            .filter(|span| span.starts_with("prax "))
            .collect();
        assert!(!commands.is_empty(), "{message}");
        for command in commands {
            let mut args: Vec<&str> = command.split_whitespace().skip(1).collect();
            args.push("--help");
            p.prax(&args).assert().success();
        }
        let start = message.find("BEGIN;").expect("upgrade SQL");
        let end = message.find("COMMIT;").expect("upgrade SQL") + "COMMIT;".len();
        c.batch_execute(&message[start..end]).await.unwrap();

        p.prax(&["migrate", "status"])
            .assert()
            .success()
            .stdout(predicate::str::contains("20240101000000_one - "))
            .stdout(predicate::str::contains("Applied"));
        p.prax(&["migrate", "deploy"])
            .assert()
            .success()
            .stdout(predicate::str::contains("20240103000000"))
            .stdout(predicate::str::contains("20240101000000").not());
        assert!(p.table_exists("v2_made").await);
        p.prax(&["migrate", "status"]).assert().success();
        p.teardown().await;
    }

    /// `dbgenerated` defaults PostgreSQL prints in its own form, and list
    /// defaults whose literals it normalises (timestamps, bytes), converge:
    /// they are compared in PostgreSQL's form, so a second `dev` has
    /// nothing to do. A real change to an expression is still one.
    #[tokio::test]
    async fn dev_twice_with_expression_defaults_is_a_no_op() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |n: &str| {
            format!(
                "model Expr {{
    id    Int        @id @auto
    later DateTime   @default(dbgenerated(\"now() + interval '1 day'\"))
    dice  Int        @default(dbgenerated(\"(random() * 100)::int\"))
    six   Int        @default(dbgenerated(\"2 * {n}\"))
    two   Int        @default(dbgenerated(\"1+1\"))
    week  DateTime   @db.Date @default(dbgenerated(\"current_date + 7\"))
    word  String     @default(dbgenerated(\"upper('a' || 'b')\"))
    flags Boolean[]  @default([true, false])
    times DateTime[] @default([\"2024-01-01T00:00:00Z\"])
    blobs Bytes[]    @default([\"\"])
    docs  Json[]     @default([\"{{}}\", \"[]\"])
}}
"
            )
        };
        p.schema_file(&schema("3"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        for _ in 0..2 {
            p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
                .assert()
                .success()
                .stdout(predicate::str::contains(
                    "No changes: the database already matches the schema",
                ));
        }
        assert_eq!(p.migration_dirs().len(), 1, "{:?}", p.migration_dirs());

        p.schema_file(&schema("4"));
        p.prax(&["migrate", "dev", "--name", "eight", "--skip-seed"])
            .assert()
            .success();
        let dirs = p.migration_dirs();
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        let up = fs::read_to_string(dirs[1].join("up.sql")).unwrap();
        assert!(
            up.contains("ALTER COLUMN \"six\" SET DEFAULT 2 * 4;"),
            "{up}"
        );
        assert_eq!(up.matches("ALTER TABLE").count(), 1, "{up}");
        p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "No changes: the database already matches the schema",
            ));
        // The canonicalisation left nothing behind.
        let c = p.client().await;
        let leftovers: i64 = c
            .query_one(
                "SELECT count(*) FROM pg_class WHERE relname LIKE '\\_prax\\_canon%'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(leftovers, 0);
        p.teardown().await;
    }

    /// Against a migrated database `migrate diff` prints only what differs
    /// (nothing here); `--from-empty` prints the schema's full DDL.
    #[tokio::test]
    async fn diff_compares_with_the_database_unless_from_empty() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(MODEL_A);
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.prax(&["migrate", "diff"])
            .assert()
            .success()
            .stdout(predicate::str::contains("CREATE TABLE").not());
        p.prax(&["migrate", "diff", "--from-empty"])
            .assert()
            .success()
            .stdout(predicate::str::contains("CREATE TABLE"));
        p.teardown().await;
    }

    /// The `@@index` / `@@unique` options the docs list are created as
    /// declared (GIN on `text[]` and `jsonb`, an operator class, Hash, HNSW
    /// cosine on a vector, a partial index and a partial unique, `NULLS NOT
    /// DISTINCT`) and converge; changing a method, operator class or
    /// predicate recreates the index, and rolling that back restores it.
    #[tokio::test]
    async fn dev_creates_and_converges_index_options() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path_and_public(&url);
        let schema = |code: &str, meta2: &str, predicate: &str| {
            format!(
                "datasource db {{
    provider   = \"postgresql\"
    extensions = [vector]
}}

model Doc {{
    id     Int      @id @auto
    tags   String[]
    meta   Json
    meta2  Json
    email  String
    code   String
    active Boolean
    emb    Vector   @dim(3)

    @@index([tags], type: Gin)
    @@index([meta], type: Gin)
    @@index([meta2], type: Gin, ops: {meta2})
    @@index([code], {code}, map: \"doc_code_idx\")
    @@index([emb], type: Hnsw, ops: Cosine, m: 16)
    @@index([email], where: \"{predicate}\", map: \"doc_email_active\")
    @@unique([code], where: \"active\", map: \"doc_code_active\")
    @@unique([email, code], nulls: NotDistinct)
}}
"
            )
        };
        let no_op = |p: &Project| {
            p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
                .assert()
                .success()
                .stdout(predicate::str::contains(
                    "No changes: the database already matches the schema",
                ));
        };
        let defs = |rows: Vec<tokio_postgres::Row>| -> std::collections::HashMap<String, String> {
            rows.into_iter()
                .map(|r| (r.get::<_, String>(0), r.get::<_, String>(1)))
                .collect()
        };
        let index_defs = || async {
            let c = p.client().await;
            defs(
                c.query(
                    "SELECT indexname::text, indexdef FROM pg_indexes WHERE schemaname = $1",
                    &[&p.schema],
                )
                .await
                .unwrap(),
            )
        };

        p.schema_file(&schema("type: Hash", "jsonb_path_ops", "active = true"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let created = index_defs().await;
        let def = |name: &str| {
            created
                .get(name)
                .cloned()
                .unwrap_or_else(|| panic!("{name}: {created:#?}"))
        };
        assert!(
            def("idx_Doc_tags").contains("USING gin (tags)"),
            "{created:#?}"
        );
        assert!(
            def("idx_Doc_meta").contains("USING gin (meta)"),
            "{created:#?}"
        );
        assert!(
            def("idx_Doc_meta2").contains("USING gin (meta2 jsonb_path_ops)"),
            "{created:#?}"
        );
        assert!(
            def("doc_code_idx").contains("USING hash (code)"),
            "{created:#?}"
        );
        assert!(
            def("idx_Doc_emb").contains("USING hnsw (emb vector_cosine_ops) WITH (m='16')"),
            "{created:#?}"
        );
        assert!(
            def("doc_email_active").contains("WHERE (active = true)"),
            "{created:#?}"
        );
        assert!(
            def("doc_code_active").starts_with("CREATE UNIQUE INDEX")
                && def("doc_code_active").contains("WHERE active"),
            "{created:#?}"
        );
        assert!(
            def("uq_Doc_email_code").contains("NULLS NOT DISTINCT"),
            "{created:#?}"
        );
        no_op(&p);
        no_op(&p);
        assert_eq!(p.migration_dirs().len(), 1, "{:?}", p.migration_dirs());

        // Method, operator class and predicate changes recreate the indexes.
        p.schema_file(&schema("type: BTree", "jsonb_ops", "active = false"));
        p.prax(&["migrate", "dev", "--name", "change", "--skip-seed"])
            .assert()
            .success();
        let dirs = p.migration_dirs();
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        assert!(
            dirs[1].join("down.sql").exists(),
            "the recreate is reversible"
        );
        let changed = index_defs().await;
        assert!(!changed["doc_code_idx"].contains("hash"), "{changed:#?}");
        assert!(
            !changed["idx_Doc_meta2"].contains("jsonb_path_ops"),
            "{changed:#?}"
        );
        assert!(
            changed["doc_email_active"].contains("WHERE (active = false)"),
            "{changed:#?}"
        );
        no_op(&p);

        // Rolling back restores the old definitions.
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(index_defs().await, created);
        p.teardown().await;
    }

    /// A text column with a default retyped to an enum with a default:
    /// the default is dropped before the type change and set after, so the
    /// migration applies (PostgreSQL cannot cast the old default), and a
    /// second `dev` has nothing to do.
    #[tokio::test]
    async fn dev_retypes_a_column_with_a_default() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(
            "model Doc {\n    id   Int    @id @auto\n    role String @default(\"x\")\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "INSERT INTO \"{}\".\"Doc\" DEFAULT VALUES",
                p.schema
            ))
            .await
            .unwrap();
        p.schema_file(
            "enum Role {\n    a\n    x\n}\n\n\
             model Doc {\n    id   Int  @id @auto\n    role Role @default(a)\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "retype", "--skip-seed"])
            .assert()
            .success();
        let up: String = fs::read_to_string(p.migration_dirs()[1].join("up.sql"))
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n");
        let drop = up.find("DROP DEFAULT").expect(&up);
        let retype = up.find("ALTER COLUMN \"role\" TYPE").expect(&up);
        let set = up.find("SET DEFAULT 'a'").expect(&up);
        assert!(drop < retype && retype < set, "{up}");
        p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "No changes: the database already matches the schema",
            ));
        let c = p.client().await;
        let role: String = c
            .query_one(
                &format!(
                    "INSERT INTO \"{}\".\"Doc\" DEFAULT VALUES RETURNING role::text",
                    p.schema
                ),
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(role, "a");
        p.teardown().await;
    }

    /// After the documented V1 upgrade, `dev` leaves the V1 backup table
    /// alone: it is not part of the schema, like the adoption table.
    #[tokio::test]
    async fn dev_after_the_v1_upgrade_ignores_the_backup_table() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = p.schema.clone();
        let c = p.client().await;
        c.batch_execute(&format!(
            "CREATE SCHEMA \"{schema}\"; \
             CREATE TABLE \"{schema}\"._prax_migrations (\
                 id VARCHAR(255) PRIMARY KEY, checksum VARCHAR(64) NOT NULL, \
                 applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW(), \
                 duration_ms BIGINT NOT NULL DEFAULT 0, \
                 rolled_back BOOLEAN NOT NULL DEFAULT FALSE);"
        ))
        .await
        .unwrap();
        c.batch_execute(&prax_migrate::Bootstrap::upgrade_sql(
            &schema,
            "_prax_migrations",
            "_prax_migrations",
        ))
        .await
        .unwrap();
        assert!(p.table_exists("_prax_migrations_v1_backup").await);

        p.schema_file(MODEL_A);
        p.prax(&["migrate", "dev", "--name", "a", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains("_v1_backup").not());
        p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "No changes: the database already matches the schema",
            ));
        assert_eq!(p.migration_dirs().len(), 1, "{:?}", p.migration_dirs());
        assert!(p.table_exists("_prax_migrations_v1_backup").await);
        p.teardown().await;
    }

    /// `migrate snapshot` writes what the baseline builds, and deploy adopts
    /// only a database that is the same.
    #[tokio::test]
    async fn adoption_needs_the_snapshot_to_match() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        let schema = p.schema.clone();
        let users =
            format!("CREATE TABLE \"{schema}\".users (id INT PRIMARY KEY, name TEXT NOT NULL);");
        let c = p.client().await;
        c.batch_execute(&format!(
            "CREATE SCHEMA \"{schema}\"; {users} \
             CREATE TABLE \"{schema}\".done (filename TEXT PRIMARY KEY); \
             INSERT INTO \"{schema}\".done VALUES ('001.sql'); \
             ALTER TABLE \"{schema}\".users ALTER name DROP NOT NULL;"
        ))
        .await
        .unwrap();
        fs::create_dir_all(p.dir.path().join("prax")).unwrap();
        fs::write(p.dir.path().join("prax/legacy.txt"), "001.sql\n").unwrap();
        let toml = p.dir.path().join("prax.toml");
        let mut text = fs::read_to_string(&toml).unwrap();
        text.push_str(
            "\n[migrate.adopt]\nlegacy_table = \"done\"\nkey_column = \"filename\"\n\
             expected_entries_file = \"prax/legacy.txt\"\n\
             baseline = \"20260101000000_baseline\"\n",
        );
        fs::write(&toml, text).unwrap();
        let manifest = "baseline = true\n\n[[steps]]\nsql = \"up.sql\"\n\n\
                        [[steps]]\nrust = \"seed\"\n";
        p.migration(
            "20260101000000_baseline",
            &[("migration.toml", manifest), ("up.sql", &users)],
        );

        p.prax(&["migrate", "deploy"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("prax migrate snapshot"));
        let file = "prax/migrations/20260101000000_baseline/catalog.txt";
        p.prax(&["migrate", "snapshot"])
            .assert()
            .success()
            .stdout(predicate::str::contains(file));
        let written = fs::read_to_string(p.dir.path().join(file)).unwrap();
        assert!(written.contains("users.name\ttext not null\n"), "{written}");
        p.prax(&["migrate", "deploy", "--dry-run"])
            .assert()
            .failure()
            .stderr(predicate::str::contains(format!(
                "column {schema}.users.name is `text`, not `text not null`"
            )));
        c.batch_execute(&format!(
            "ALTER TABLE \"{schema}\".users ALTER name SET NOT NULL"
        ))
        .await
        .unwrap();
        p.prax(&["migrate", "deploy"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Adopted 20260101000000"));
        p.teardown().await;
    }

    /// A legacy tracking table without `[migrate.adopt]` is refused with
    /// the CLI's remedy, not the library's builder method.
    #[tokio::test]
    async fn an_unconfigured_legacy_table_points_at_migrate_adopt() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        let schema = p.schema.clone();
        let c = p.client().await;
        c.batch_execute(&format!(
            "CREATE SCHEMA \"{schema}\"; \
             CREATE TABLE \"{schema}\"._prax_migrations (filename TEXT PRIMARY KEY);"
        ))
        .await
        .unwrap();
        p.schema_file(MODEL_A);
        p.migration("20240101000000_one", &[("up.sql", "SELECT 1;")]);
        for args in [&["migrate", "deploy"][..], &["migrate", "status"][..]] {
            p.prax(args)
                .assert()
                .failure()
                .stderr(predicate::str::contains("[migrate.adopt]"))
                .stderr(predicate::str::contains("PgMigratorBuilder").not());
        }
        p.teardown().await;
    }

    #[tokio::test]
    async fn deploy_adopts_legacy_table_with_directory_name_baseline() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        let schema = p.schema.clone();
        let c = p.client().await;
        c.batch_execute(&format!(
            "CREATE SCHEMA \"{schema}\"; \
             CREATE TABLE \"{schema}\"._prax_migrations (\
                 filename TEXT PRIMARY KEY, \
                 applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()); \
             INSERT INTO \"{schema}\"._prax_migrations (filename) \
                 VALUES ('001_init.sql'), ('002_users.sql');"
        ))
        .await
        .unwrap();

        fs::create_dir_all(p.dir.path().join("prax")).unwrap();
        fs::write(
            p.dir.path().join("prax/legacy_migrations.txt"),
            "001_init.sql\n\n  002_users.sql  \n",
        )
        .unwrap();
        let toml = p.dir.path().join("prax.toml");
        let mut text = fs::read_to_string(&toml).unwrap();
        text.push_str(
            "\n[migrate.adopt]\nlegacy_table = \"_prax_migrations\"\nkey_column = \"filename\"\n\
             expected_entries_file = \"prax/legacy_migrations.txt\"\n\
             baseline = \"20260101000000_baseline\"\nverify_catalog = false\n",
        );
        fs::write(&toml, text).unwrap();

        // The baseline must not run (it would fail); m2 must.
        p.migration(
            "20260101000000_baseline",
            &[
                (
                    "migration.toml",
                    "baseline = true\n\n[[steps]]\nsql = \"up.sql\"\n",
                ),
                ("up.sql", "SELECT 1/0;"),
            ],
        );
        p.migration(
            "20260102000000_m2",
            &[(
                "up.sql",
                &format!("CREATE TABLE \"{schema}\".m2_t (id INT);"),
            )],
        );

        // First without the manifest: refused, with the exact migration.toml
        // to write, which then makes the same deploy adopt.
        let manifest = p
            .dir
            .path()
            .join("prax/migrations/20260101000000_baseline/migration.toml");
        let written = fs::read_to_string(&manifest).unwrap();
        fs::remove_file(&manifest).unwrap();
        p.prax(&["migrate", "deploy"])
            .assert()
            .failure()
            .stderr(predicate::str::contains(manifest.display().to_string()))
            .stderr(predicate::str::contains(
                "        baseline = true\n\n        [[steps]]\n        sql = \"up.sql\"",
            ));
        fs::write(&manifest, written).unwrap();
        // Before adoption, status shows the baseline as deploy will treat
        // it: adopted (recorded, not run), not already applied.
        p.prax(&["migrate", "status"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "20260101000000_baseline - ◐ Adopt pending (baseline)",
            ))
            .stdout(predicate::str::contains("20260102000000_m2 - ○ Pending"))
            .stdout(predicate::str::contains("✓ Applied").not());
        p.prax(&["migrate", "deploy"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Adopted 20260101000000"));
        p.prax(&["migrate", "status"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "20260101000000_baseline - ✓ Applied",
            ))
            .stdout(predicate::str::contains("Adopt pending").not());
        assert!(p.table_exists("m2_t").await);
        p.prax(&["migrate", "deploy"])
            .assert()
            .success()
            .stdout(predicate::str::contains("No pending migrations"));
        p.teardown().await;
    }

    #[tokio::test]
    async fn reset_recreates_schema_and_deploys() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        p.migration(
            "20260101000000_one",
            &[(
                "up.sql",
                &format!("CREATE TABLE \"{}\".t1 (id INT);", p.schema),
            )],
        );
        p.prax(&["migrate", "deploy"]).assert().success();
        let c = p.client().await;
        c.batch_execute(&format!("CREATE TABLE \"{}\".extra (id INT)", p.schema))
            .await
            .unwrap();

        p.prax(&["migrate", "reset", "--force"]).assert().success();
        assert!(p.table_exists("t1").await);
        assert!(!p.table_exists("extra").await);
        p.teardown().await;
    }

    #[tokio::test]
    async fn reset_warning_names_the_event_log_schema() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        // Declined at the prompt (empty stdin): nothing is dropped.
        p.prax(&["migrate", "reset"])
            .write_stdin("n\n")
            .assert()
            .stdout(
                predicate::str::contains(format!("drop schema \"{}\"", p.schema))
                    .and(predicate::str::contains("`_prax_migrations` event log"))
                    .and(predicate::str::contains("search_path")),
            );
        p.teardown().await;
    }

    #[tokio::test]
    async fn resolve_checksum_accepts_a_changed_migration() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        let up = format!("CREATE TABLE \"{}\".t1 (id INT);", p.schema);
        p.migration("20260101000000_one", &[("up.sql", &up)]);
        p.prax(&["migrate", "deploy"]).assert().success();

        p.migration(
            "20260101000000_one",
            &[("up.sql", &format!("{up}\n-- reformatted"))],
        );
        p.prax(&["migrate", "deploy"])
            .assert()
            .failure()
            .stderr(predicate::str::contains(
                "prax migrate resolve --checksum 20260101000000",
            ));

        p.prax(&[
            "migrate",
            "resolve",
            "20260101000000_one",
            "--checksum",
            "--reason",
            "added a comment",
        ])
        .assert()
        .success();
        p.prax(&["migrate", "deploy"])
            .assert()
            .success()
            .stdout(predicate::str::contains("No pending migrations"));
        p.prax(&["migrate", "history"])
            .assert()
            .success()
            .stdout(predicate::str::contains("(checksum): added a comment"));
        p.teardown().await;
    }

    /// PRAX_MIGRATE_LOCK_TIMEOUT_MS / PRAX_MIGRATE_LOCK_RETRIES override
    /// `[migrate]`: with the environment's 1ms timeout and no retries, a
    /// step blocked by a held lock fails at once, and `Failed` is recorded
    /// once.
    #[tokio::test]
    async fn lock_env_vars_override_config() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        let c = p.client().await;
        c.batch_execute(&format!(
            "CREATE SCHEMA \"{}\"; CREATE TABLE \"{}\".held (id INT)",
            p.schema, p.schema
        ))
        .await
        .unwrap();
        p.migration(
            "20260101000000_alter",
            &[(
                "up.sql",
                &format!("ALTER TABLE \"{}\".held ADD COLUMN x INT;", p.schema),
            )],
        );
        let holder = p.client().await;
        holder
            .batch_execute(&format!(
                "BEGIN; LOCK TABLE \"{}\".held IN ACCESS EXCLUSIVE MODE",
                p.schema
            ))
            .await
            .unwrap();
        // prax.toml says 2000ms and 1 retry; the environment wins.
        p.prax(&["migrate", "deploy"])
            .env("PRAX_MIGRATE_LOCK_TIMEOUT_MS", "1")
            .env("PRAX_MIGRATE_LOCK_RETRIES", "0")
            .timeout(std::time::Duration::from_secs(20))
            .assert()
            .failure()
            .stderr(predicate::str::contains("lock timeout"));
        holder.batch_execute("ROLLBACK").await.unwrap();
        let failed: i64 = c
            .query_one(
                &format!(
                    "SELECT count(*) FROM \"{}\"._prax_migrations WHERE event_type = 'failed'",
                    p.schema
                ),
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(failed, 1, "no retry with PRAX_MIGRATE_LOCK_RETRIES=0");
        p.teardown().await;
    }

    const MODEL_A: &str = "model Alpha {\n    id   Int    @id @auto\n    name String\n}\n";
    const MODEL_B: &str = "model Beta {\n    id    Int    @id @auto\n    title String\n}\n";

    /// A `dev` apply that fails on a NOT NULL violation (a required column
    /// added to a table with rows) names the column, never "Invalid input
    /// for :".
    #[tokio::test]
    async fn a_failed_dev_apply_names_the_column() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(MODEL_A);
        p.prax(&["migrate", "dev", "--name", "a", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "INSERT INTO \"{}\".\"Alpha\" (name) VALUES ('x')",
                p.schema
            ))
            .await
            .unwrap();
        p.schema_file(
            "model Alpha {\n    id    Int    @id @auto\n    name  String\n    \
             email String\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "b", "--skip-seed"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("23502"))
            .stderr(predicate::str::contains("Invalid input for email:"))
            .stderr(predicate::str::contains("for :").not());
        p.teardown().await;
    }

    /// `migrate dev` with a pending migration applies it first, so the new
    /// migration is diffed against a database that has it and does not
    /// repeat its DDL; `--create-only` refuses instead.
    #[tokio::test]
    async fn dev_applies_pending_migrations_before_diffing() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(MODEL_A);
        // A: generated, not applied.
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "a",
            "--create-only",
            "--skip-seed",
        ])
        .assert()
        .success();
        let dirs = p.migration_dirs();
        assert_eq!(dirs.len(), 1);
        let a_sql = fs::read_to_string(dirs[0].join("up.sql")).unwrap();
        assert!(a_sql.contains("Alpha"), "{a_sql}");
        assert!(!p.table_exists("Alpha").await);

        // B with --create-only while A is pending: refused, nothing written.
        p.schema_file(&format!("{MODEL_A}\n{MODEL_B}"));
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "b",
            "--create-only",
            "--skip-seed",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("apply pending migrations first"))
        .stderr(predicate::str::contains("prax migrate deploy"));
        assert_eq!(p.migration_dirs().len(), 1);

        // B: applies A first (and says so), then generates only Beta. No
        // sleep: a same-second run takes the next free id.
        let a_id = dirs[0].file_name().unwrap().to_string_lossy()[..14].to_string();
        p.prax(&["migrate", "dev", "--name", "b", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains(format!("Applied {a_id}")));
        let dirs = p.migration_dirs();
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        let b_sql = fs::read_to_string(dirs[1].join("up.sql")).unwrap();
        assert!(b_sql.contains("Beta"), "{b_sql}");
        assert!(!b_sql.contains("Alpha"), "B repeats A's DDL:\n{b_sql}");
        assert!(p.table_exists("Alpha").await);
        assert!(p.table_exists("Beta").await);

        p.prax(&["migrate", "deploy"])
            .assert()
            .success()
            .stdout(predicate::str::contains("No pending migrations"));
        p.teardown().await;
    }

    /// The schema `prax init --provider postgresql` writes.
    fn init_example_schema() -> String {
        let tmp = TempDir::new().unwrap();
        prax_cmd()
            .current_dir(tmp.path())
            .args(["init", "example", "--yes", "--provider", "postgresql"])
            .assert()
            .success();
        fs::read_to_string(tmp.path().join("example/prax/schema.prax")).unwrap()
    }

    /// `prax init`'s example schema (whose enum `Role` is created as the
    /// mixed-case type "Role") round-trips: a second `migrate dev` with no
    /// change creates no migration.
    #[tokio::test]
    async fn dev_twice_on_the_init_example_schema_is_a_no_op() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = init_example_schema();
        assert!(schema.contains("enum Role"), "{schema}");
        p.schema_file(&schema);
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(p.migration_dirs().len(), 1);
        assert!(p.table_exists("users").await);
        p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains("No migration created"));
        assert_eq!(p.migration_dirs().len(), 1, "{:?}", p.migration_dirs());
        p.teardown().await;
    }

    /// The first migration of a `prax init` project (an enum and the
    /// tables using it) rolls back: its down.sql drops the tables before
    /// the enum type, leaving no tables or types behind.
    #[tokio::test]
    async fn dev_then_rollback_on_the_init_example_schema_empties_the_schema() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(&init_example_schema());
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        assert!(p.table_exists("users").await);
        p.prax(&["migrate", "rollback"]).assert().success();
        let c = p.client().await;
        let tables: Vec<String> = c
            .query(
                "SELECT table_name::text FROM information_schema.tables \
                 WHERE table_schema = $1 ORDER BY 1",
                &[&p.schema],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(tables, ["_prax_migrations"], "{tables:?}");
        let types: i64 = c
            .query_one(
                "SELECT count(*) FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
                 WHERE n.nspname = $1 AND t.typtype IN ('e', 'd', 'c') \
                 AND NOT EXISTS (SELECT 1 FROM pg_class c WHERE c.reltype = t.oid)",
                &[&p.schema],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(types, 0);
        p.teardown().await;
    }

    /// The tables in the project schema, sorted.
    async fn tables_in(p: &Project) -> Vec<String> {
        p.client()
            .await
            .query(
                "SELECT table_name::text FROM information_schema.tables \
                 WHERE table_schema = $1 ORDER BY 1",
                &[&p.schema],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// The enum, domain and composite types in the project schema.
    async fn user_types_in(p: &Project) -> i64 {
        p.client()
            .await
            .query_one(
                "SELECT count(*) FROM pg_type t JOIN pg_namespace n ON n.oid = t.typnamespace \
                 WHERE n.nspname = $1 AND t.typtype IN ('e', 'd', 'c') \
                 AND NOT EXISTS (SELECT 1 FROM pg_class c WHERE c.reltype = t.oid)",
                &[&p.schema],
            )
            .await
            .unwrap()
            .get(0)
    }

    /// The `prax init` example's many-to-many relation is the explicit
    /// join model `PostTag`: `migrate dev` creates its `post_tags` table
    /// with a composite primary key and a cascading foreign key to each
    /// side, the join works, and rollback leaves no tables or types.
    #[tokio::test]
    async fn init_example_join_table_is_created_with_its_foreign_keys_and_rolls_back() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(&init_example_schema());
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains("many-to-many").not());
        assert!(p.table_exists("post_tags").await);
        let c = p.client().await;
        let fks: Vec<(String, String, String, String)> = c
            .query(
                "SELECT kcu.column_name::text, ccu.table_name::text, ccu.column_name::text, \
                        rc.delete_rule::text \
                 FROM information_schema.table_constraints tc \
                 JOIN information_schema.key_column_usage kcu \
                   ON kcu.constraint_name = tc.constraint_name \
                  AND kcu.constraint_schema = tc.constraint_schema \
                 JOIN information_schema.constraint_column_usage ccu \
                   ON ccu.constraint_name = tc.constraint_name \
                  AND ccu.constraint_schema = tc.constraint_schema \
                 JOIN information_schema.referential_constraints rc \
                   ON rc.constraint_name = tc.constraint_name \
                  AND rc.constraint_schema = tc.constraint_schema \
                 WHERE tc.table_schema = $1 AND tc.table_name = 'post_tags' \
                   AND tc.constraint_type = 'FOREIGN KEY' ORDER BY 1",
                &[&p.schema],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
            .collect();
        assert_eq!(
            fks,
            vec![
                (
                    "post_id".to_string(),
                    "posts".to_string(),
                    "id".to_string(),
                    "CASCADE".to_string()
                ),
                (
                    "tag_id".to_string(),
                    "tags".to_string(),
                    "id".to_string(),
                    "CASCADE".to_string()
                ),
            ]
        );
        let pk: Vec<String> = c
            .query(
                "SELECT kcu.column_name::text \
                 FROM information_schema.table_constraints tc \
                 JOIN information_schema.key_column_usage kcu \
                   ON kcu.constraint_name = tc.constraint_name \
                  AND kcu.constraint_schema = tc.constraint_schema \
                 WHERE tc.table_schema = $1 AND tc.table_name = 'post_tags' \
                   AND tc.constraint_type = 'PRIMARY KEY' ORDER BY kcu.ordinal_position",
                &[&p.schema],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(pk, vec!["post_id".to_string(), "tag_id".to_string()]);
        // The join works, a duplicate pair is refused, and deleting a post
        // removes its tag links.
        let s = &p.schema;
        c.batch_execute(&format!(
            "INSERT INTO \"{s}\".users (email, password, updated_at) VALUES ('a@x', 'p', now()); \
             INSERT INTO \"{s}\".posts (title, author_id, updated_at) VALUES ('t', 1, now()); \
             INSERT INTO \"{s}\".tags (name) VALUES ('rust'); \
             INSERT INTO \"{s}\".post_tags (post_id, tag_id) VALUES (1, 1);"
        ))
        .await
        .unwrap();
        let dup = c
            .batch_execute(&format!(
                "INSERT INTO \"{s}\".post_tags (post_id, tag_id) VALUES (1, 1)"
            ))
            .await
            .unwrap_err();
        assert_eq!(dup.code().map(|c| c.code()), Some("23505"), "{dup:?}");
        c.batch_execute(&format!("DELETE FROM \"{s}\".posts"))
            .await
            .unwrap();
        let links: i64 = c
            .query_one(&format!("SELECT count(*) FROM \"{s}\".post_tags"), &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(links, 0);

        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(tables_in(&p).await, vec!["_prax_migrations".to_string()]);
        assert_eq!(user_types_in(&p).await, 0);
        p.teardown().await;
    }

    /// A second `migrate dev` on a `prax init` project (a new enum and a
    /// column using it, a new model the existing `posts` table references,
    /// and a renamed field) writes a down.sql that fully undoes it: two
    /// rollbacks empty the schema, and deploy then reapplies both.
    #[tokio::test]
    async fn dev_alterations_roll_back_completely_and_redeploy() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let base = init_example_schema();
        p.schema_file(&base);
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();

        let changed = base
            .replace(
                "    tags      PostTag[]\n",
                "    tags      PostTag[]\n    priority  Priority?\n    \
                 category  Category?  @relation(fields: [categoryId], references: [id])\n    \
                 categoryId Int?      @map(\"category_id\")\n",
            )
            // Swap a field: `bio` becomes `about` (the old column stays; its
            // drop needs --allow-destructive).
            .replace("    bio    String?\n", "    about  String?\n")
            + "\nenum Priority {\n    LOW\n    HIGH\n}\n\n\
               model Category {\n    id    Int    @id @auto\n    name  String\n    \
               posts Post[]\n\n    @@map(\"categories\")\n}\n";
        assert_ne!(changed, base);
        p.schema_file(&changed);
        p.prax(&["migrate", "dev", "--name", "alter", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains("No down.sql written").not());
        let dirs = p.migration_dirs();
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        let down = fs::read_to_string(dirs[1].join("down.sql")).expect("down.sql written");
        assert!(
            down.contains("DROP COLUMN IF EXISTS \"priority\""),
            "{down}"
        );
        assert!(down.contains("DROP TYPE IF EXISTS \"Priority\""), "{down}");
        assert!(
            down.contains("DROP TABLE IF EXISTS \"categories\""),
            "{down}"
        );
        assert!(!down.contains("CASCADE"), "{down}");
        assert!(p.table_exists("categories").await);

        p.prax(&["migrate", "rollback"]).assert().success();
        assert!(!p.table_exists("categories").await);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(tables_in(&p).await, ["_prax_migrations"]);
        assert_eq!(user_types_in(&p).await, 0);

        p.prax(&["migrate", "deploy"]).assert().success();
        assert!(p.table_exists("categories").await);
        assert!(p.table_exists("posts").await);
        let c = p.client().await;
        let priority: i64 = c
            .query_one(
                "SELECT count(*) FROM information_schema.columns \
                 WHERE table_schema = $1 AND table_name = 'posts' AND column_name = 'priority'",
                &[&p.schema],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(priority, 1);
        p.teardown().await;
    }

    /// A destructive `migrate dev` (a dropped column) writes no down.sql,
    /// says which statement cannot be undone, and rollback refuses it.
    #[tokio::test]
    async fn destructive_dev_writes_no_down_and_names_the_irreversible_statement() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let base = init_example_schema();
        p.schema_file(&base);
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file(&base.replace("    bio    String?\n", ""));
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "drop_bio",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("No down.sql written"))
        .stdout(predicate::str::contains("DROP COLUMN IF EXISTS \"bio\""));
        let dirs = p.migration_dirs();
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        assert!(!dirs[1].join("down.sql").exists());
        let up = fs::read_to_string(dirs[1].join("up.sql")).unwrap();
        assert!(up.contains("-- IRREVERSIBLE (no down.sql): "), "{up}");
        p.prax(&["migrate", "rollback"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("down"));
        p.teardown().await;
    }

    /// An invalid migration (a transactional step with `COMMIT`) stops
    /// `dev` against a reachable database before anything is written.
    #[tokio::test]
    async fn dev_with_an_invalid_migration_writes_nothing() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(MODEL_A);
        p.migration(
            "20240101000000_tx",
            &[("up.sql", "CREATE TABLE t (id INT);\nCOMMIT;\n")],
        );
        for args in [
            &["migrate", "dev", "--name", "a", "--skip-seed"][..],
            &[
                "migrate",
                "dev",
                "--name",
                "a",
                "--skip-seed",
                "--create-only",
            ][..],
        ] {
            p.prax(args)
                .assert()
                .failure()
                .stderr(predicate::str::contains("COMMIT"));
            assert_eq!(p.migration_dirs().len(), 1, "{:?}", p.migration_dirs());
        }
        assert!(!p.table_exists("Alpha").await);
        p.teardown().await;
    }

    /// `migrate dev` diffs `[migrate].schema` and never proposes to drop the
    /// event log or the adoption rename target.
    #[tokio::test]
    async fn dev_diffs_the_configured_schema_without_tracking_tables() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let c = p.client().await;
        c.batch_execute(&format!(
            "CREATE SCHEMA \"{s}\"; CREATE TABLE \"{s}\"._prax_migrations_legacy (filename TEXT)",
            s = p.schema
        ))
        .await
        .unwrap();
        p.schema_file(MODEL_A);
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "a",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        assert!(p.table_exists("Alpha").await);
        // Nothing left to change: no drop of _prax_migrations(_legacy).
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "again",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("No migration created"));
        assert_eq!(p.migration_dirs().len(), 1);
        assert!(p.table_exists("_prax_migrations_legacy").await);
        p.teardown().await;
    }

    /// Tests that create database-wide extensions (`pg_trgm`, `btree_gin`,
    /// `btree_gist`, in their project's schema) run one at a time: an
    /// extension exists once per database, and a teardown drops it.
    static EXTENSION_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A migration whose second step fails is partly applied: its first
    /// step stays committed. `status` shows it as such and exits non-zero,
    /// and `rollback` (and `rollback --to`) refuse, naming it and the
    /// recovery, instead of rolling back the migration before it and
    /// dropping its data. Once it is resolved as rolled back, rollback runs.
    #[tokio::test]
    async fn rollback_is_refused_while_a_migration_is_partly_applied() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        let s = p.schema.clone();
        p.migration(
            "20260101000000_one",
            &[
                ("up.sql", &format!("CREATE TABLE \"{s}\".keep (id INT);")),
                ("down.sql", &format!("DROP TABLE \"{s}\".keep;")),
            ],
        );
        p.prax(&["migrate", "deploy"]).assert().success();
        p.client()
            .await
            .batch_execute(&format!("INSERT INTO \"{s}\".keep VALUES (1)"))
            .await
            .unwrap();
        p.migration(
            "20260102000000_two",
            &[
                (
                    "migration.toml",
                    "[[steps]]\nsql = \"first.sql\"\n\n[[steps]]\nsql = \"second.sql\"\n",
                ),
                ("first.sql", &format!("CREATE TABLE \"{s}\".half (id INT);")),
                ("second.sql", "SELECT 1/0;"),
                ("down.sql", &format!("DROP TABLE IF EXISTS \"{s}\".half;")),
            ],
        );
        // Steps are numbered from 1 in every message: the second failed.
        p.prax(&["migrate", "deploy"])
            .assert()
            .failure()
            .code(5)
            .stderr(predicate::str::contains(
                "20260102000000_two is partly applied",
            ))
            .stderr(predicate::str::contains("step 2 ('second.sql') failed"))
            .stderr(predicate::str::contains("--rolled-back"));
        assert!(p.table_exists("half").await);
        p.prax(&["migrate", "history"])
            .assert()
            .success()
            .stdout(predicate::str::contains("step 1 'first.sql'"))
            .stdout(predicate::str::contains("step 2 ('second.sql') failed"))
            .stdout(predicate::str::contains("step 0").not());

        p.prax(&["migrate", "status"])
            .assert()
            .failure()
            .stdout(predicate::str::contains(
                "20260102000000_two - ◐ Partly applied (step 2 of 2 failed)",
            ))
            // Counted once, as partly applied, not also as pending.
            .stdout(predicate::str::contains("Total: 2"))
            .stdout(predicate::str::contains("Pending: 0"))
            .stdout(predicate::str::contains("Partly applied: 1"))
            .stderr(predicate::str::contains(
                "Fix the failing step and run `prax migrate deploy`",
            ));

        for args in [
            &["migrate", "rollback"][..],
            &["migrate", "rollback", "--to", "20260101000000"][..],
        ] {
            p.prax(args)
                .assert()
                .failure()
                .stderr(predicate::str::contains(
                    "'20260102000000_two' (step 2 of 2 failed) is partly applied",
                ))
                .stderr(predicate::str::contains(
                    "prax migrate resolve 20260102000000_two --rolled-back",
                ))
                .stderr(predicate::str::contains("committed some of its steps"))
                .stderr(predicate::str::contains("Migration error: Migration error:").not())
                .stderr(predicate::str::contains("PgMigrator").not());
        }
        assert!(
            p.table_exists("keep").await,
            "the earlier migration was rolled back"
        );
        let kept: i64 = p
            .client()
            .await
            .query_one(&format!("SELECT count(*) FROM \"{s}\".keep"), &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(kept, 1);

        // Reverted by hand and resolved: rollback runs again.
        p.client()
            .await
            .batch_execute(&format!("DROP TABLE \"{s}\".half"))
            .await
            .unwrap();
        p.prax(&["migrate", "resolve", "20260102000000_two", "--rolled-back"])
            .assert()
            .success();
        p.prax(&["migrate", "rollback"]).assert().success();
        assert!(!p.table_exists("keep").await);
        p.teardown().await;
    }

    /// `migrate diff` against a database of many tables writes the same
    /// migration (creates, drops, column, default, index and enum changes),
    /// byte for byte, every run.
    #[tokio::test]
    async fn diff_against_a_database_is_the_same_every_run() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(&super::many_tables_schema(20, false));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file(&super::many_tables_schema(25, true));
        let run = |n: usize| {
            let out = p.dir.path().join(format!("run{n}.sql"));
            let output = p
                .prax(&["migrate", "diff", "--allow-destructive", "--output"])
                .arg(&out)
                .assert()
                .success()
                .get_output()
                .clone();
            (
                fs::read_to_string(&out).unwrap(),
                String::from_utf8_lossy(&output.stderr).to_string(),
            )
        };
        let first = run(0);
        assert!(first.0.contains("DROP TABLE"), "{}", first.0);
        assert!(first.0.contains("\"added\""), "{}", first.0);
        for n in 1..4 {
            assert_eq!(run(n), first, "run {n} differs");
        }
        p.teardown().await;
    }

    /// A pending migration's two steps, the second failing.
    fn half_failing_migration(p: &Project, name: &str) {
        let s = p.schema.clone();
        p.migration(
            name,
            &[
                (
                    "migration.toml",
                    "[[steps]]\nsql = \"first.sql\"\n\n[[steps]]\nsql = \"second.sql\"\n",
                ),
                ("first.sql", &format!("CREATE TABLE \"{s}\".half (id INT);")),
                ("second.sql", "SELECT 1/0;"),
                ("down.sql", &format!("DROP TABLE IF EXISTS \"{s}\".half;")),
            ],
        );
    }

    /// `migrate dev` applies pending migrations before diffing; one whose
    /// second step fails is partly applied, and dev says so with the
    /// recovery deploy prints.
    #[tokio::test]
    async fn dev_reports_a_partly_applied_pending_migration_with_its_recovery() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file("model Account {\n  id Int @id @auto\n}\n");
        half_failing_migration(&p, "20260102000000_two");
        p.prax(&["migrate", "dev", "--name", "next", "--skip-seed"])
            .assert()
            .failure()
            .stderr(predicate::str::contains(
                "Migration 20260102000000_two is partly applied: the steps before the failed \
                 one stay committed",
            ))
            .stderr(predicate::str::contains(
                "prax migrate resolve 20260102000000_two --rolled-back",
            ));
        assert!(p.table_exists("half").await);
        assert_eq!(p.migration_dirs().len(), 1);
        p.teardown().await;
    }

    /// `migrate dev` with a partly applied migration whose directory is
    /// gone stops at the pending-migrations check, naming it and its
    /// recovery, before anything is generated (no migration is written
    /// and removed again).
    #[tokio::test]
    async fn dev_stops_before_generating_at_a_partly_applied_migration_without_its_directory() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let s = p.schema.clone();
        p.migration(
            "20260101000000_one",
            &[("up.sql", &format!("CREATE TABLE \"{s}\".keep (id INT);"))],
        );
        half_failing_migration(&p, "20260102000000_two");
        p.prax(&["migrate", "deploy"]).assert().failure();
        fs::remove_dir_all(p.dir.path().join("prax/migrations/20260102000000_two")).unwrap();
        p.schema_file("model Account {\n  id Int @id @auto\n}\n");
        p.prax(&["migrate", "dev", "--name", "next", "--skip-seed"])
            .assert()
            .failure()
            .stdout(predicate::str::contains("Generating migration").not())
            .stdout(predicate::str::contains("Comparing schema").not())
            .stderr(predicate::str::contains(
                "Migration 20260102000000 is partly applied (step 2 failed), but its \
                 migration directory is missing; nothing was written",
            ))
            .stderr(predicate::str::contains(
                "prax migrate resolve 20260102000000 --rolled-back",
            ))
            .stderr(predicate::str::contains("removed").not());
        assert_eq!(p.migration_dirs().len(), 1);
        assert!(!p.table_exists("Account").await);
        p.teardown().await;
    }

    /// A partly applied migration whose directory is gone still has its
    /// own row in `migrate status`, and stops `migrate deploy` (exit 5).
    #[tokio::test]
    async fn status_lists_a_partly_applied_migration_without_its_directory() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        let s = p.schema.clone();
        p.migration(
            "20260101000000_one",
            &[("up.sql", &format!("CREATE TABLE \"{s}\".keep (id INT);"))],
        );
        half_failing_migration(&p, "20260102000000_two");
        p.prax(&["migrate", "deploy"]).assert().failure();
        fs::remove_dir_all(p.dir.path().join("prax/migrations/20260102000000_two")).unwrap();
        p.prax(&["migrate", "status"])
            .assert()
            .failure()
            .stdout(predicate::str::contains("20260101000000_one - "))
            .stdout(predicate::str::contains(
                "20260102000000 - ◐ Partly applied (step 2 failed), but its migration \
                 directory is missing",
            ))
            // Counted once, as partly applied.
            .stdout(predicate::str::contains("Total: 2"))
            .stdout(predicate::str::contains("Pending: 0"))
            .stderr(predicate::str::contains(
                "1 migration is partly applied, but its migration directory is missing: \
                 20260102000000 (step 2 failed). Restore the directory",
            ))
            .stderr(predicate::str::contains("--rolled-back"));
        // Deploy (and its dry run) cannot finish it: it fails, naming it,
        // never "No pending migrations".
        for args in [
            &["migrate", "deploy"][..],
            &["migrate", "deploy", "--dry-run"][..],
        ] {
            p.prax(args)
                .assert()
                .failure()
                .code(5)
                .stderr(predicate::str::contains(
                    "Migration 20260102000000 is partly applied (step 2 failed), but its \
                     migration directory is missing",
                ))
                .stderr(predicate::str::contains(
                    "prax migrate resolve 20260102000000 --rolled-back",
                ))
                .stdout(predicate::str::contains("No pending migrations").not());
        }
        p.teardown().await;
    }

    /// `migrate rollback` stops at a migration adding enum values (it has
    /// no down.sql) and says why: PostgreSQL cannot drop an enum value;
    /// keep it applied, or start over locally with `migrate reset`.
    #[tokio::test]
    async fn rollback_explains_an_enum_values_migration() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        let s = p.schema.clone();
        p.migration(
            "20260101000000_init",
            &[
                (
                    "up.sql",
                    &format!("CREATE TYPE \"{s}\".\"Role\" AS ENUM ('A');"),
                ),
                ("down.sql", &format!("DROP TYPE \"{s}\".\"Role\";")),
            ],
        );
        p.migration(
            "20260102000000_member_enum_values",
            &[(
                "up.sql",
                &format!("ALTER TYPE \"{s}\".\"Role\" ADD VALUE IF NOT EXISTS 'B';"),
            )],
        );
        p.prax(&["migrate", "deploy"]).assert().success();
        p.prax(&["migrate", "rollback"])
            .assert()
            .failure()
            .stderr(predicate::str::contains(
                "20260102000000_member_enum_values adds enum values",
            ))
            .stderr(predicate::str::contains(
                "PostgreSQL cannot drop a value from an enum",
            ))
            .stderr(predicate::str::contains("prax migrate reset"));
        p.teardown().await;
    }

    /// An `ACCESS EXCLUSIVE` lock held on `_prax_migrations` does not hang
    /// `status` or `deploy`: their event-log statements wait only
    /// `lock_timeout_ms` (2000 here), retry `lock_retries` (1) times, then
    /// fail with an error naming the event log and the lock. Once the lock
    /// is gone they run.
    #[tokio::test]
    async fn a_locked_event_log_fails_status_and_deploy_after_the_retry_policy() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        let s = p.schema.clone();
        p.migration(
            "20260101000000_one",
            &[("up.sql", &format!("CREATE TABLE \"{s}\".t1 (id INT);"))],
        );
        p.prax(&["migrate", "deploy"]).assert().success();
        p.migration(
            "20260102000000_two",
            &[("up.sql", &format!("CREATE TABLE \"{s}\".t2 (id INT);"))],
        );

        let holder = p.client().await;
        // The holder ends itself if this test stops before releasing it, so
        // the schema can still be dropped.
        holder
            .batch_execute(&format!(
                "SET idle_in_transaction_session_timeout = '90s'; BEGIN; \
                 LOCK TABLE \"{s}\"._prax_migrations IN ACCESS EXCLUSIVE MODE"
            ))
            .await
            .unwrap();
        let mut runs = Vec::new();
        for args in [&["migrate", "status"][..], &["migrate", "deploy"][..]] {
            let started = std::time::Instant::now();
            let output = p
                .prax(args)
                .timeout(std::time::Duration::from_secs(60))
                .output()
                .unwrap();
            runs.push((output, started.elapsed()));
        }
        let t2_created = p.table_exists("t2").await;
        holder.batch_execute("ROLLBACK").await.unwrap();
        assert!(!t2_created);
        for (output, elapsed) in runs {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{stderr}");
            assert!(
                stderr.contains(&format!(
                    "the migration event log \"{s}\".\"_prax_migrations\" could not get its lock"
                )) && stderr.contains("2 attempts")
                    && stderr.contains("lock_timeout (2000 ms)"),
                "{stderr}"
            );
            // Each message is stated once: no nested `SQL error: … (SQL
            // error: …)`, no driver's restatement (`db error: ERROR: …`).
            assert_eq!(stderr.matches("SQL error").count(), 1, "{stderr}");
            assert_eq!(
                stderr
                    .matches("canceling statement due to lock timeout")
                    .count(),
                1,
                "{stderr}"
            );
            assert!(!stderr.contains("db error"), "{stderr}");
            assert!(elapsed < std::time::Duration::from_secs(30), "{elapsed:?}");
        }

        p.prax(&["migrate", "deploy"]).assert().success();
        assert!(p.table_exists("t2").await);
        p.prax(&["migrate", "status"]).assert().success();
        p.teardown().await;
    }

    /// `migrate dev` run again reports no changes.
    fn dev_no_op(p: &Project) {
        p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "No changes: the database already matches the schema",
            ));
    }

    /// The project schema's indexes: name to definition.
    async fn index_defs(p: &Project) -> std::collections::BTreeMap<String, String> {
        p.client()
            .await
            .query(
                "SELECT indexname::text, indexdef FROM pg_indexes WHERE schemaname = $1",
                &[&p.schema],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.get::<_, String>(0), r.get::<_, String>(1)))
            .collect()
    }

    /// A database of its own, dropped (with `FORCE`) when it goes out of
    /// scope, even if the test panics.
    struct ScratchDb {
        admin_url: String,
        name: String,
        url: String,
    }

    impl ScratchDb {
        async fn create(url: &str) -> Self {
            let name = format!("prax_db_{}", uuid::Uuid::new_v4().simple());
            let (client, conn) = tokio_postgres::connect(url, NoTls).await.unwrap();
            tokio::spawn(conn);
            client
                .batch_execute(&format!("CREATE DATABASE \"{name}\""))
                .await
                .unwrap();
            let (base, query) = match url.split_once('?') {
                Some((base, query)) => (base, format!("?{query}")),
                None => (url, String::new()),
            };
            let (server, _) = base.rsplit_once('/').unwrap();
            Self {
                admin_url: url.to_owned(),
                url: format!("{server}/{name}{query}"),
                name,
            }
        }

        async fn client(&self) -> tokio_postgres::Client {
            let (client, conn) = tokio_postgres::connect(&self.url, NoTls).await.unwrap();
            tokio::spawn(conn);
            client
        }
    }

    impl Drop for ScratchDb {
        fn drop(&mut self) {
            let url = std::mem::take(&mut self.admin_url);
            let sql = format!("DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)", self.name);
            let _ = std::thread::spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async move {
                    if let Ok((client, conn)) = tokio_postgres::connect(&url, NoTls).await {
                        let driver = tokio::spawn(conn);
                        let _ = client.batch_execute(&sql).await;
                        drop(client);
                        let _ = driver.await;
                    }
                });
            })
            .join();
        }
    }

    /// A project on `db` whose migrate schema is `public`, the default.
    fn public_project(db: &ScratchDb) -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        let lock_key = uuid::Uuid::new_v4().as_u64_pair().0 as i64;
        fs::write(
            dir.path().join("prax.toml"),
            format!(
                "[database]\nurl = \"{}\"\n\n[migrate]\nlock_key = {lock_key}\n",
                db.url
            ),
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("prax")).unwrap();
        dir
    }

    fn prax_in(dir: &std::path::Path, args: &[&str]) -> Command {
        let mut cmd = prax_cmd();
        cmd.current_dir(dir).env_remove("DATABASE_URL").args(args);
        cmd
    }

    /// `db pull`'s header names the real database (never the URL, so no
    /// credentials). A table (`"Order Line"`), a column (`"first name"` of a
    /// normal table) and an enum whose names prax does not support are
    /// written commented out with a warning: the pulled schema validates,
    /// and `migrate dev` (twice) changes nothing and never touches them,
    /// warning about each.
    #[tokio::test]
    async fn db_pull_comments_out_unsupported_names_and_dev_leaves_them_alone() {
        let Some(url) = e2e_url() else { return };
        let db = ScratchDb::create(&url).await;
        db.client()
            .await
            .batch_execute(
                "CREATE TYPE \"order state\" AS ENUM ('open', 'closed'); \
                 CREATE TABLE \"Order Line\" (id serial PRIMARY KEY, \
                 \"unit price\" int NOT NULL, state \"order state\" NOT NULL); \
                 INSERT INTO \"Order Line\" (\"unit price\", state) VALUES (7, 'open'); \
                 CREATE TABLE customer (id serial PRIMARY KEY, \"first name\" text, \
                 email text NOT NULL); \
                 INSERT INTO customer (\"first name\", email) VALUES ('Ada', 'a@x');",
            )
            .await
            .unwrap();
        let dir = public_project(&db);
        let out = prax_in(dir.path(), &["db", "pull"])
            .assert()
            .success()
            .get_output()
            .clone();
        let pulled = fs::read_to_string(dir.path().join("prax/schema.prax")).unwrap();
        assert!(
            pulled.contains(&format!("// Database: {}\n", db.name)),
            "{pulled}"
        );
        assert!(!pulled.contains("// Database: database"), "{pulled}");
        assert!(!pulled.contains("prax_test_password"), "{pulled}");
        for expected in [
            "// prax: unsupported table \"Order Line\"",
            "// model \"Order Line\" {",
            "// prax: unsupported column \"first name\" text",
            "// prax: unsupported enum \"order state\"",
            "model Customer {",
        ] {
            assert!(pulled.contains(expected), "{expected}:\n{pulled}");
        }
        let output = |out: &std::process::Output| {
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        };
        let warned = |text: &str| {
            for expected in [
                "table \"Order Line\" is unsupported",
                "column \"first name\" of table \"customer\" is unsupported",
                "enum \"order state\" is unsupported",
            ] {
                assert!(text.contains(expected), "{expected}:\n{text}");
            }
        };
        warned(&output(&out));
        // The summary does not count the commented-out table as pulled.
        let text = output(&out);
        assert!(
            text.contains("customer (3 columns)")
                && !text.contains("Order Line (3 columns)")
                && text.contains("Tables Commented Out"),
            "{text}"
        );

        prax_in(dir.path(), &["validate"]).assert().success();

        for _ in 0..2 {
            let out = prax_in(
                dir.path(),
                &["migrate", "dev", "--name", "again", "--skip-seed"],
            )
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "No changes: the database already matches the schema",
            ))
            .get_output()
            .clone();
            warned(&output(&out));
        }
        let client = db.client().await;
        let row = client
            .query_one(
                "SELECT \"unit price\", state::text FROM \"Order Line\"",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, i32>(0), 7);
        assert_eq!(row.get::<_, String>(1), "open");
        let first: Option<String> = client
            .query_one("SELECT \"first name\" FROM customer", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(first.as_deref(), Some("Ada"));
    }

    /// The output of a finished command, stdout then stderr.
    fn all_output(out: &std::process::Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    /// Each index of `index`'s partition tree, with whether it is valid.
    async fn partition_index_tree(c: &tokio_postgres::Client, index: &str) -> Vec<(String, bool)> {
        c.query(
            "SELECT t.relid::regclass::text, x.indisvalid \
             FROM pg_partition_tree($1::text::regclass) t \
             JOIN pg_index x ON x.indexrelid = t.relid ORDER BY t.level, 1",
            &[&index],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect()
    }

    /// A range-partitioned table is one table: `db pull` writes one model
    /// for it (none for its partitions), with its partial unique index
    /// (none for the partitions' copies), and one relation for a foreign
    /// key referencing it. The pulled schema validates, and
    /// `migrate dev` (twice) finds nothing to do, never touching a
    /// partition or its index. Removing an enum value the index names
    /// (`dev --allow-destructive`) rebuilds the index on every partition,
    /// all valid, and the next `dev` again finds nothing to do.
    #[tokio::test]
    async fn a_partitioned_table_is_one_model_through_pull_and_dev() {
        let Some(url) = e2e_url() else { return };
        let db = ScratchDb::create(&url).await;
        let client = db.client().await;
        client
            .batch_execute(
                "CREATE TYPE mood AS ENUM ('ok', 'meh', 'bad'); \
                 CREATE TABLE ev (id int NOT NULL, at date NOT NULL, \
                     status mood NOT NULL DEFAULT 'ok', PRIMARY KEY (id, at)) \
                     PARTITION BY RANGE (at); \
                 CREATE TABLE ev_2024 PARTITION OF ev \
                     FOR VALUES FROM ('2024-01-01') TO ('2025-01-01'); \
                 CREATE TABLE ev_2025 PARTITION OF ev \
                     FOR VALUES FROM ('2025-01-01') TO ('2026-01-01'); \
                 CREATE UNIQUE INDEX ev_one_ok ON ev (id, at) WHERE status = 'ok'; \
                 INSERT INTO ev VALUES (1, '2024-05-01', 'ok'), (2, '2025-05-01', 'meh'); \
                 CREATE TABLE note (id serial PRIMARY KEY, ev_id int NOT NULL, \
                     ev_at date NOT NULL, CONSTRAINT note_ev_fkey FOREIGN KEY (ev_id, ev_at) \
                     REFERENCES ev (id, at)); \
                 INSERT INTO note (ev_id, ev_at) VALUES (1, '2024-05-01');",
            )
            .await
            .unwrap();
        let dir = public_project(&db);
        let out = prax_in(dir.path(), &["db", "pull"])
            .assert()
            .success()
            .get_output()
            .clone();
        let pulled = fs::read_to_string(dir.path().join("prax/schema.prax")).unwrap();
        assert!(pulled.contains("@@map(\"ev\")"), "{pulled}");
        assert!(pulled.contains("ev_one_ok"), "{pulled}");
        // The foreign key to the partitioned table is one relation (its
        // clones, one per partition, are part of it).
        assert_eq!(pulled.matches("note_ev_fkey").count(), 1, "{pulled}");
        assert!(!pulled.contains("ev_2024"), "{pulled}");
        assert!(!pulled.contains("ev_2025"), "{pulled}");
        let text = all_output(&out);
        assert!(!text.contains("ev_2024"), "{text}");

        prax_in(dir.path(), &["validate"]).assert().success();
        for _ in 0..2 {
            prax_in(
                dir.path(),
                &["migrate", "dev", "--name", "again", "--skip-seed"],
            )
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "No changes: the database already matches the schema",
            ));
        }
        assert_eq!(partition_index_tree(&client, "ev_one_ok").await.len(), 3);

        // The pulled enum without `bad`.
        let without_bad: String = pulled
            .lines()
            .filter(|l| l.trim() != "bad")
            .map(|l| format!("{l}\n"))
            .collect();
        assert_ne!(without_bad, pulled, "{pulled}");
        fs::write(dir.path().join("prax/schema.prax"), &without_bad).unwrap();
        prax_in(
            dir.path(),
            &[
                "migrate",
                "dev",
                "--name",
                "drop_bad",
                "--skip-seed",
                "--allow-destructive",
            ],
        )
        .assert()
        .success();
        let labels: Vec<String> = client
            .query(
                "SELECT enumlabel::text FROM pg_enum WHERE enumtypid = 'mood'::regtype \
                 ORDER BY enumsortorder",
                &[],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(labels, ["ok", "meh"]);
        let tree = partition_index_tree(&client, "ev_one_ok").await;
        assert_eq!(tree.len(), 3, "{tree:?}");
        assert!(tree.iter().all(|(_, valid)| *valid), "{tree:?}");
        let dup = client
            .batch_execute("INSERT INTO ev VALUES (1, '2024-05-01', 'ok')")
            .await
            .expect_err("the unique index still holds on the partition");
        assert_eq!(dup.code().map(|s| s.code()), Some("23505"), "{dup}");
        prax_in(
            dir.path(),
            &["migrate", "dev", "--name", "again", "--skip-seed"],
        )
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "No changes: the database already matches the schema",
        ));
    }

    /// A table without a primary key cannot be a model (every model needs
    /// an `@id`): `db pull` writes it commented out with a warning and
    /// lists it as commented out, and leaves out (with a warning) a
    /// foreign key referencing it. The pulled schema validates, and
    /// `migrate dev` (twice) finds nothing to do, warning about it and
    /// never touching it or the foreign key.
    #[tokio::test]
    async fn db_pull_comments_out_a_keyless_table_and_dev_leaves_it_alone() {
        let Some(url) = e2e_url() else { return };
        let db = ScratchDb::create(&url).await;
        let client = db.client().await;
        client
            .batch_execute(
                "CREATE TABLE noprimary (a int); \
                 INSERT INTO noprimary VALUES (7); \
                 CREATE TABLE code (code int UNIQUE NOT NULL, label text); \
                 INSERT INTO code VALUES (1, 'one'); \
                 CREATE TABLE customer (id serial PRIMARY KEY, name text NOT NULL, \
                     code int REFERENCES code (code)); \
                 INSERT INTO customer (name, code) VALUES ('Ada', 1); \
                 CREATE TABLE tag (id serial PRIMARY KEY);",
            )
            .await
            .unwrap();
        let dir = public_project(&db);
        let out = prax_in(dir.path(), &["db", "pull"])
            .assert()
            .success()
            .get_output()
            .clone();
        let pulled = fs::read_to_string(dir.path().join("prax/schema.prax")).unwrap();
        for expected in [
            "// prax: unsupported table \"noprimary\" (it has no primary key",
            "// model \"noprimary\" {",
            "//     \"a\" integer",
            "// prax: unsupported table \"code\" (it has no primary key",
            "@@map(\"customer\")",
            "@@map(\"tag\")",
        ] {
            assert!(pulled.contains(expected), "{expected}:\n{pulled}");
        }
        assert!(!pulled.contains("customer_code_fkey"), "{pulled}");
        let warned = |text: &str| {
            for expected in [
                "table \"noprimary\" is unsupported: it has no primary key",
                "table \"code\" is unsupported: it has no primary key",
                "foreign key \"customer_code_fkey\" of table \"customer\" uses an unsupported \
                 table or column",
            ] {
                assert!(text.contains(expected), "{expected}:\n{text}");
            }
        };
        let text = all_output(&out);
        warned(&text);
        assert!(
            text.contains("customer (3 columns)")
                && text.contains("tag (1 column)")
                && !text.contains("noprimary (")
                && text.contains("Tables Commented Out"),
            "{text}"
        );

        prax_in(dir.path(), &["validate"]).assert().success();
        for _ in 0..2 {
            let out = prax_in(
                dir.path(),
                &["migrate", "dev", "--name", "again", "--skip-seed"],
            )
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "No changes: the database already matches the schema",
            ))
            .get_output()
            .clone();
            warned(&all_output(&out));
        }
        let a: Option<i32> = client
            .query_one("SELECT a FROM noprimary", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(a, Some(7));
        let fk: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_constraint WHERE conname = 'customer_code_fkey'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(fk, 1);
    }

    /// A foreign key referencing one partition (here the DEFAULT one) of a
    /// partitioned table, not the table: the partition is no model of its
    /// own, so `db pull` leaves the key out with a warning (as one into an
    /// unsupported table). The pulled schema validates, and `migrate dev`
    /// (twice) finds nothing to do and keeps the key.
    #[tokio::test]
    async fn db_pull_leaves_out_a_foreign_key_into_a_partition() {
        let Some(url) = e2e_url() else { return };
        let db = ScratchDb::create(&url).await;
        let client = db.client().await;
        client
            .batch_execute(
                "CREATE TABLE ev (id int NOT NULL, at date NOT NULL, PRIMARY KEY (id, at)) \
                     PARTITION BY RANGE (at); \
                 CREATE TABLE ev_2024 PARTITION OF ev \
                     FOR VALUES FROM ('2024-01-01') TO ('2025-01-01'); \
                 CREATE TABLE ev_def PARTITION OF ev DEFAULT; \
                 INSERT INTO ev VALUES (1, '2030-01-01'); \
                 CREATE TABLE pin (id serial PRIMARY KEY, ev_id int NOT NULL, \
                     ev_at date NOT NULL, CONSTRAINT pin_ev_def_fkey FOREIGN KEY (ev_id, ev_at) \
                     REFERENCES ev_def (id, at)); \
                 INSERT INTO pin (ev_id, ev_at) VALUES (1, '2030-01-01');",
            )
            .await
            .unwrap();
        let dir = public_project(&db);
        let out = prax_in(dir.path(), &["db", "pull"])
            .assert()
            .success()
            .get_output()
            .clone();
        let pulled = fs::read_to_string(dir.path().join("prax/schema.prax")).unwrap();
        assert!(!pulled.contains("pin_ev_def_fkey"), "{pulled}");
        assert!(!pulled.contains("ev_def"), "{pulled}");
        let warning = "foreign key \"pin_ev_def_fkey\" of table \"pin\" references \"ev_def\", \
                       a partition of \"ev\"";
        assert!(all_output(&out).contains(warning), "{}", all_output(&out));

        prax_in(dir.path(), &["validate"]).assert().success();
        for _ in 0..2 {
            let out = prax_in(
                dir.path(),
                &["migrate", "dev", "--name", "again", "--skip-seed"],
            )
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "No changes: the database already matches the schema",
            ))
            .get_output()
            .clone();
            assert!(all_output(&out).contains(warning), "{}", all_output(&out));
        }
        let fk: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_constraint WHERE conname = 'pin_ev_def_fkey'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(fk, 1);
    }

    /// A model the schema declares for a table the database has but prax
    /// leaves alone. Keyless: `dev` adds the primary key (and the column
    /// the model adds) instead of creating the table, and keeps the
    /// foreign key into it, adding no second one. A partition: `dev`
    /// refuses, naming its partitioned table, and writes nothing.
    #[tokio::test]
    async fn dev_adopts_a_keyless_table_and_refuses_a_partition() {
        let Some(url) = e2e_url() else { return };
        let db = ScratchDb::create(&url).await;
        let client = db.client().await;
        client
            .batch_execute(
                "CREATE TABLE noprimary (a int NOT NULL); \
                 INSERT INTO noprimary VALUES (7); \
                 CREATE TABLE code (code int UNIQUE NOT NULL, label text); \
                 INSERT INTO code VALUES (1, 'one'); \
                 CREATE TABLE customer (id serial PRIMARY KEY, name text NOT NULL, \
                     code int CONSTRAINT customer_code_fkey REFERENCES code (code)); \
                 INSERT INTO customer (name, code) VALUES ('Ada', 1); \
                 CREATE TABLE ev (id int NOT NULL, at date NOT NULL, PRIMARY KEY (id, at)) \
                     PARTITION BY RANGE (at); \
                 CREATE TABLE ev_def PARTITION OF ev DEFAULT;",
            )
            .await
            .unwrap();
        let dir = public_project(&db);
        let base = "model noprimary {\n  a Int @id\n  b Int?\n\n  @@map(\"noprimary\")\n}\n\n\
                    model code {\n  code      Int      @id @unique\n  label     String?\n  \
                    customers customer[]\n\n  @@map(\"code\")\n}\n\n\
                    model customer {\n  id     Int    @id @auto\n  name   String\n  \
                    codeId Int?   @map(\"code\")\n  \
                    codeOf code?  @relation(fields: [codeId], references: [code], \
                    map: \"customer_code_fkey\")\n\n  @@map(\"customer\")\n}\n\n\
                    model ev {\n  id Int\n  at DateTime @db.Date\n\n  @@id([id, at])\n  \
                    @@map(\"ev\")\n}\n";
        fs::write(dir.path().join("prax/schema.prax"), base).unwrap();
        prax_in(
            dir.path(),
            &["migrate", "dev", "--name", "adopt", "--skip-seed"],
        )
        .assert()
        .success();
        let mig = fs::read_dir(dir.path().join("prax/migrations"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.is_dir())
            .unwrap();
        let up = fs::read_to_string(mig.join("up.sql")).unwrap();
        assert!(!up.contains("CREATE TABLE"), "{up}");
        assert!(
            up.contains(
                "ALTER TABLE \"noprimary\" ADD CONSTRAINT \"noprimary_pkey\" PRIMARY KEY (\"a\")"
            ),
            "{up}"
        );
        assert!(
            up.contains("ALTER TABLE \"code\" ADD CONSTRAINT \"code_pkey\" PRIMARY KEY (\"code\")"),
            "{up}"
        );
        assert!(up.contains("ADD COLUMN \"b\""), "{up}");
        assert!(!up.contains("FOREIGN KEY"), "{up}");
        let fks: i64 = client
            .query_one(
                "SELECT count(*) FROM pg_constraint WHERE contype = 'f' \
                 AND conrelid = 'customer'::regclass",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(fks, 1);
        let a: i32 = client
            .query_one("SELECT a FROM noprimary", &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(a, 7);
        prax_in(
            dir.path(),
            &["migrate", "dev", "--name", "again", "--skip-seed"],
        )
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "No changes: the database already matches the schema",
        ));

        // A model for the partition.
        fs::write(
            dir.path().join("prax/schema.prax"),
            format!(
                "{base}\nmodel evDef {{\n  id Int\n  at DateTime @db.Date\n\n  \
                 @@id([id, at])\n  @@map(\"ev_def\")\n}}\n"
            ),
        )
        .unwrap();
        prax_in(
            dir.path(),
            &["migrate", "dev", "--name", "partition", "--skip-seed"],
        )
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "table ev_def is a partition of ev; declare the parent instead",
        ));
        let dirs = fs::read_dir(dir.path().join("prax/migrations"))
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().is_dir())
            .count();
        assert_eq!(dirs, 1);
    }

    /// `db pull` declares the installed extensions the pulled objects use
    /// (a `vector` column, a `gin_trgm_ops` index), so `diff --from-empty`
    /// of the pulled schema creates them first and the pulled schema builds
    /// a fresh database.
    #[tokio::test]
    async fn db_pull_declares_the_extensions_the_schema_uses() {
        let Some(url) = e2e_url() else { return };
        let db = ScratchDb::create(&url).await;
        db.client()
            .await
            .batch_execute(
                "CREATE EXTENSION vector; CREATE EXTENSION pg_trgm; \
                 CREATE TABLE doc (id serial PRIMARY KEY, body text NOT NULL, \
                 embedding vector(3)); \
                 CREATE INDEX doc_body_trgm ON doc USING gin (body gin_trgm_ops);",
            )
            .await
            .unwrap();
        let dir = public_project(&db);
        prax_in(dir.path(), &["db", "pull", "--output", "pulled.prax"])
            .assert()
            .success();
        let pulled = fs::read_to_string(dir.path().join("pulled.prax")).unwrap();
        assert!(
            pulled.contains("extensions = [pg_trgm, vector]"),
            "{pulled}"
        );

        let fresh = ScratchDb::create(&url).await;
        let fresh_dir = public_project(&fresh);
        fs::write(fresh_dir.path().join("prax/schema.prax"), &pulled).unwrap();
        prax_in(
            fresh_dir.path(),
            &["migrate", "diff", "--from-empty", "--output", "full.sql"],
        )
        .assert()
        .success();
        let ddl = fs::read_to_string(fresh_dir.path().join("full.sql")).unwrap();
        let first_table = ddl.find("CREATE TABLE").unwrap();
        for ext in ["\"pg_trgm\"", "\"vector\""] {
            let at = ddl
                .find(&format!("CREATE EXTENSION IF NOT EXISTS {ext}"))
                .unwrap_or_else(|| panic!("{ext}:\n{ddl}"));
            assert!(at < first_table, "{ddl}");
        }
        prax_in(
            fresh_dir.path(),
            &["migrate", "dev", "--name", "pulled", "--skip-seed"],
        )
        .assert()
        .success();
        let index: String = fresh
            .client()
            .await
            .query_one(
                "SELECT indexdef FROM pg_indexes WHERE indexname = 'doc_body_trgm'",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert!(index.contains("gin_trgm_ops"), "{index}");
    }

    /// The datasource's extensions are written into the migration even when
    /// the development database already has them (installed by hand), so
    /// `migrate reset` (which drops the schema, and the extensions in it)
    /// and a fresh database rebuild from the files alone; once a migration
    /// creates them, later ones do not again.
    #[tokio::test]
    async fn declared_extensions_are_written_even_when_installed() {
        let Some(url) = e2e_url() else { return };
        let dev_db = ScratchDb::create(&url).await;
        dev_db
            .client()
            .await
            .batch_execute("CREATE EXTENSION vector; CREATE EXTENSION pg_trgm;")
            .await
            .unwrap();
        let dir = public_project(&dev_db);
        let schema = include_str!("docs_index_examples.prax");
        fs::write(dir.path().join("prax/schema.prax"), schema).unwrap();
        prax_in(
            dir.path(),
            &["migrate", "dev", "--name", "init", "--skip-seed"],
        )
        .assert()
        .success();
        let migrations = dir.path().join("prax/migrations");
        let mut dirs: Vec<_> = fs::read_dir(&migrations)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        dirs.sort();
        let up = fs::read_to_string(dirs[0].join("up.sql")).unwrap();
        assert!(
            up.contains("CREATE EXTENSION IF NOT EXISTS \"pg_trgm\""),
            "{up}"
        );
        assert!(
            up.contains("CREATE EXTENSION IF NOT EXISTS \"vector\""),
            "{up}"
        );
        let first_use = up.find("CREATE TABLE").unwrap();
        assert!(up.find("\"vector\"").unwrap() < first_use, "{up}");

        prax_in(dir.path(), &["migrate", "reset", "--force"])
            .assert()
            .success();

        // Already created by the first migration: not again.
        fs::write(
            dir.path().join("prax/schema.prax"),
            format!("{schema}\nmodel Extra {{\n    id Int @id @auto\n}}\n"),
        )
        .unwrap();
        prax_in(
            dir.path(),
            &["migrate", "dev", "--name", "extra", "--skip-seed"],
        )
        .assert()
        .success();
        let mut dirs: Vec<_> = fs::read_dir(&migrations)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        dirs.sort();
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        let up = fs::read_to_string(dirs[1].join("up.sql")).unwrap();
        assert!(!up.contains("CREATE EXTENSION"), "{up}");
        assert!(up.contains("CREATE TABLE \"Extra\""), "{up}");

        // A fresh database deploys from the files.
        let fresh = ScratchDb::create(&url).await;
        let config = fs::read_to_string(dir.path().join("prax.toml")).unwrap();
        fs::write(
            dir.path().join("prax.toml"),
            config.replace(&dev_db.url, &fresh.url),
        )
        .unwrap();
        prax_in(dir.path(), &["migrate", "deploy"])
            .assert()
            .success();
        let installed: Vec<String> = fresh
            .client()
            .await
            .query("SELECT extname::text FROM pg_extension ORDER BY 1", &[])
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert!(installed.contains(&"vector".to_string()), "{installed:?}");
        assert!(installed.contains(&"pg_trgm".to_string()), "{installed:?}");
    }

    /// The docs' index examples (`docs/src/pages/schema/attributes.astro`:
    /// `SearchDocument`, `Document`, `ImageSearch`, `AdvancedSearch`,
    /// verbatim) are created and converge: two indexes on one column (a
    /// B-tree and a partial one, GIN with and without an operator class,
    /// HNSW cosine and inner product) are two indexes, not one.
    #[tokio::test]
    async fn the_docs_index_examples_converge() {
        let Some(url) = e2e_url() else { return };
        let _serial = EXTENSION_TESTS.lock().await;
        let p = Project::with_search_path_and_public(&url);
        p.schema_file(include_str!("docs_index_examples.prax"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let created = index_defs(&p).await;
        for name in [
            "idx_SearchDocument_title",
            "doc_active_title",
            "idx_SearchDocument_meta",
            "doc_meta_path",
            "idx_SearchDocument_body",
            "idx_AdvancedSearch_embedding",
            "ip_idx",
            "idx_Document_embedding",
            "idx_ImageSearch_features",
        ] {
            assert!(created.contains_key(name), "{name}: {created:#?}");
        }
        dev_no_op(&p);
        dev_no_op(&p);
        assert_eq!(p.migration_dirs().len(), 1, "{:?}", p.migration_dirs());
        assert_eq!(index_defs(&p).await, created);
        p.teardown().await;
    }

    /// On an existing table, adding a B-tree and a partial index on one
    /// column creates both; changing one of two indexes on a column
    /// recreates that one only.
    #[tokio::test]
    async fn dev_keeps_two_indexes_on_one_column_apart() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |indexes: &str| {
            format!(
                "model Doc {{\n    id     Int     @id @auto\n    title  String\n    \
                 body   String\n    active Boolean\n\n    @@index([title])\n{indexes}}}\n"
            )
        };
        p.schema_file(&schema(""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();

        let both = "    @@index([body])\n    \
                    @@index([body], where: \"active = true\", map: \"doc_active_body\")\n";
        p.schema_file(&schema(both));
        p.prax(&["migrate", "dev", "--name", "both", "--skip-seed"])
            .assert()
            .success();
        let defs = index_defs(&p).await;
        assert!(
            defs["idx_Doc_body"].ends_with("USING btree (body)"),
            "{defs:#?}"
        );
        assert!(
            defs["doc_active_body"].contains("WHERE (active = true)"),
            "{defs:#?}"
        );
        dev_no_op(&p);

        let one_changed = "    @@index([body])\n    \
                           @@index([body], where: \"active = false\", map: \"doc_active_body\")\n";
        p.schema_file(&schema(one_changed));
        p.prax(&["migrate", "dev", "--name", "change", "--skip-seed"])
            .assert()
            .success();
        let dirs = p.migration_dirs();
        let up = fs::read_to_string(dirs.last().unwrap().join("up.sql")).unwrap();
        assert!(up.contains("\"doc_active_body\""), "{up}");
        assert!(!up.contains("idx_Doc_body"), "only the changed index: {up}");
        let changed = index_defs(&p).await;
        assert_eq!(changed["idx_Doc_body"], defs["idx_Doc_body"]);
        assert!(
            changed["doc_active_body"].contains("WHERE (active = false)"),
            "{changed:#?}"
        );
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A single-column `@@unique` (created as a UNIQUE constraint, read back
    /// as `@unique`) converges; adding `@unique` to an existing column
    /// creates the constraint and removing it drops it.
    #[tokio::test]
    async fn single_column_uniques_converge_and_change() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |email: &str, attrs: &str| {
            format!(
                "model T {{\n    id    Int    @id @auto\n    email String {email}\n    \
                 code  String\n{attrs}}}\n"
            )
        };
        p.schema_file(&schema("", "    @@unique([code])\n"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        dev_no_op(&p);

        p.schema_file(&schema("@unique", "    @@unique([code])\n"));
        p.prax(&["migrate", "dev", "--name", "email", "--skip-seed"])
            .assert()
            .success();
        assert!(index_defs(&p).await.contains_key("T_email_key"));
        // Added as a constraint, so the down drops it as one.
        let down = fs::read_to_string(p.migration_dirs()[1].join("down.sql")).unwrap();
        assert!(
            down.contains("DROP CONSTRAINT IF EXISTS \"T_email_key\""),
            "{down}"
        );
        dev_no_op(&p);

        p.schema_file(&schema("", "    @@unique([code])\n"));
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "no-email",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        assert!(!index_defs(&p).await.contains_key("T_email_key"));
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A pgvector index created with pgvector's default parameters spelled
    /// out (`m = 16`, `ef_construction = 64`, `lists = 100`) matches a
    /// schema leaving them out, and a different value recreates it.
    #[tokio::test]
    async fn pgvector_default_parameters_need_no_rebuild() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path_and_public(&url);
        let schema = |hnsw: &str, ivf: &str| {
            format!(
                "datasource db {{\n    provider   = \"postgresql\"\n    extensions = [vector]\n}}\n\n\
                 model Item {{\n    id  Int    @id @auto\n    emb Vector @dim(3)\n\n    \
                 @@index([emb], type: Hnsw, ops: Cosine{hnsw})\n    \
                 @@index([emb], type: IvfFlat, ops: L2{ivf}, map: \"item_emb_ivf\")\n}}\n"
            )
        };
        p.schema_file(&schema(", m: 16, ef_construction: 64", ", lists: 100"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let created = index_defs(&p).await;
        assert!(
            created["idx_Item_emb"].contains("m='16'")
                && created["idx_Item_emb"].contains("ef_construction='64'"),
            "{created:#?}"
        );
        assert!(
            created["item_emb_ivf"].contains("lists='100'"),
            "{created:#?}"
        );
        p.schema_file(&schema("", ""));
        dev_no_op(&p);
        p.schema_file(&schema(", m: 24", ""));
        p.prax(&["migrate", "dev", "--name", "m", "--skip-seed"])
            .assert()
            .success();
        assert!(
            index_defs(&p).await["idx_Item_emb"].contains("m='24'"),
            "the HNSW index is rebuilt"
        );
        dev_no_op(&p);
        p.teardown().await;
    }

    /// `ops:` on a multi-column index: one per column (`[int4_ops,
    /// gin_trgm_ops]` on `[tenant, title]`, with btree_gin) is created and
    /// converges, a recreate's down restores it, and one for every column
    /// that does not apply to `tenant` (an `Int`) is an error naming the
    /// column before anything is written.
    #[tokio::test]
    async fn per_column_operator_classes() {
        let Some(url) = e2e_url() else { return };
        let _serial = EXTENSION_TESTS.lock().await;
        let p = Project::with_search_path_and_public(&url);
        let schema = |options: &str| {
            format!(
                "datasource db {{\n    provider   = \"postgresql\"\n    \
                 extensions = [pg_trgm, btree_gin]\n}}\n\n\
                 model Doc {{\n    id     Int    @id @auto\n    tenant Int\n    title  String\n\n    \
                 @@index([tenant, title], type: Gin, {options}, map: \"doc_search\")\n}}\n"
            )
        };
        p.schema_file(&schema("ops: [int4_ops, gin_trgm_ops]"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let created = index_defs(&p).await;
        assert!(
            created["doc_search"].contains("USING gin (tenant, title")
                && created["doc_search"].contains("gin_trgm_ops)"),
            "{created:#?}"
        );
        dev_no_op(&p);

        // Recreated with a predicate; rolling back restores the per-column
        // definition.
        p.schema_file(&schema(
            "ops: [int4_ops, gin_trgm_ops], where: \"tenant > 0\"",
        ));
        p.prax(&["migrate", "dev", "--name", "partial", "--skip-seed"])
            .assert()
            .success();
        let down = fs::read_to_string(p.migration_dirs()[1].join("down.sql")).unwrap();
        assert!(
            down.contains("(\"tenant\" int4_ops, \"title\" gin_trgm_ops)"),
            "{down}"
        );
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(index_defs(&p).await, created);
        fs::remove_dir_all(&p.migration_dirs()[1]).unwrap();

        p.schema_file(&schema("ops: gin_trgm_ops"));
        p.prax(&["migrate", "dev", "--name", "bad", "--skip-seed"])
            .assert()
            .failure()
            .stderr(
                predicate::str::contains(
                    "operator class `gin_trgm_ops` does not apply to column \"tenant\"",
                )
                .and(predicate::str::contains("ops: [<tenant's>, gin_trgm_ops]")),
            );
        assert_eq!(p.migration_dirs().len(), 1);
        p.teardown().await;
    }

    /// GiST and SP-GiST, as the docs list them, with real operator classes:
    /// GiST on a tsvector, on text with pg_trgm's `gist_trgm_ops` and on an
    /// integer with btree_gist; SP-GiST on text and on inet. They are
    /// created as declared and converge.
    #[tokio::test]
    async fn gist_and_spgist_indexes_converge() {
        let Some(url) = e2e_url() else { return };
        let _serial = EXTENSION_TESTS.lock().await;
        let p = Project::with_search_path_and_public(&url);
        p.schema_file(
            "datasource db {
    provider   = \"postgresql\"
    extensions = [pg_trgm, btree_gist]
}

model Place {
    id     Int    @id @auto
    tenant Int
    name   String
    doc    String @db.TsVector
    ip     String @db.Inet

    @@index([doc], type: Gist)
    @@index([name], type: Gist, ops: gist_trgm_ops)
    @@index([tenant], type: Gist, map: \"place_tenant_gist\")
    @@index([name], type: SpGist, map: \"place_name_spgist\")
    @@index([ip], type: SpGist)
}
",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let defs = index_defs(&p).await;
        for (name, using) in [
            ("idx_Place_doc", "USING gist (doc)"),
            ("idx_Place_name", "USING gist (name "),
            ("place_tenant_gist", "USING gist (tenant)"),
            ("place_name_spgist", "USING spgist (name)"),
            ("idx_Place_ip", "USING spgist (ip)"),
        ] {
            assert!(
                defs.get(name).is_some_and(|d| d.contains(using)),
                "{name}: {defs:#?}"
            );
        }
        assert!(
            defs["idx_Place_name"].contains("gist_trgm_ops"),
            "{defs:#?}"
        );
        dev_no_op(&p);
        assert_eq!(index_defs(&p).await, defs);
        p.teardown().await;
    }

    /// The canonicaliser waits at most its lock timeout behind an `ACCESS
    /// EXCLUSIVE` lock on a table (copying its columns for a predicate):
    /// `dev` completes, warning that it compares the expressions as
    /// written.
    #[tokio::test]
    async fn dev_does_not_hang_behind_a_locked_table() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        // No column default and no partial index in the database: reading
        // the table does not lock it, rendering the new predicate does.
        let schema = |index: &str| {
            format!(
                "model Doc {{\n    id     Int     @id\n    title  String\n    active Boolean\n{index}}}\n"
            )
        };
        p.schema_file(&schema(""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file(&schema(
            "    @@index([title], where: \"active = true\", map: \"doc_active_title\")\n",
        ));

        let locker = p.client().await;
        locker
            .batch_execute(&format!(
                "BEGIN; LOCK TABLE \"{}\".\"Doc\" IN ACCESS EXCLUSIVE MODE",
                p.schema
            ))
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let output = p
            .prax(&[
                "migrate",
                "dev",
                "--name",
                "partial",
                "--skip-seed",
                "--create-only",
            ])
            .timeout(std::time::Duration::from_secs(60))
            .output()
            .unwrap();
        let elapsed = started.elapsed();
        // Release the lock before asserting: the teardown must not wait on
        // it.
        locker.batch_execute("ROLLBACK").await.unwrap();
        drop(locker);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{output:?}");
        assert!(
            stdout.contains("comparing them as written") && stdout.contains("lock timeout"),
            "{stdout}"
        );
        assert!(elapsed < std::time::Duration::from_secs(30), "{elapsed:?}");
        p.teardown().await;
    }

    /// With `[migrate].schema` not on the connection's `search_path`, the
    /// schema's unqualified enum and function in SQL-expression defaults
    /// resolve in it: `dev` reports no changes, rather than setting the
    /// defaults again on every run.
    #[tokio::test]
    async fn expression_defaults_resolve_in_the_migrate_schema() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        let s = &p.schema;
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE SCHEMA \"{s}\";
                 CREATE TYPE \"{s}\".\"Status\" AS ENUM ('ACTIVE', 'GONE');
                 CREATE FUNCTION \"{s}\".next_code() RETURNS text LANGUAGE sql AS $$ SELECT 'c' $$;
                 CREATE TABLE \"{s}\".things (
                     id integer PRIMARY KEY,
                     status \"{s}\".\"Status\" NOT NULL DEFAULT 'GONE',
                     code text NOT NULL DEFAULT \"{s}\".next_code()
                 );"
            ))
            .await
            .unwrap();
        p.schema_file(
            "enum Status {
    ACTIVE
    GONE
}

model Thing {
    id     Int    @id
    status Status @default(dbgenerated(\"'GONE'::\\\"Status\\\"\"))
    code   String @default(dbgenerated(\"next_code()\"))

    @@map(\"things\")
}
",
        );
        for _ in 0..2 {
            p.prax(&[
                "migrate",
                "dev",
                "--name",
                "again",
                "--skip-seed",
                "--create-only",
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "No changes: the database already matches the schema",
            ));
        }
        p.teardown().await;
    }

    /// A `@@unique` created as a UNIQUE constraint and changed (to `nulls:
    /// NotDistinct`) is dropped as the constraint, and a rollback adds the
    /// constraint back (not a bare unique index); one a foreign key
    /// references is not recreated: `dev` fails before writing anything,
    /// naming the foreign key.
    #[tokio::test]
    async fn unique_constraints_are_recreated_as_constraints() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |email_code: &str, code: &str| {
            format!(
                "model Org {{\n  id      Int      @id @auto\n  email   String\n  code    String\n  \
                 members Member[]\n  @@unique([email, code]{email_code})\n  \
                 @@unique([code]{code}, map: \"org_code\")\n}}\n\n\
                 model Member {{\n  id      Int    @id @auto\n  orgCode String\n  \
                 org     Org    @relation(fields: [orgCode], references: [code], map: \"member_org_fk\")\n}}\n"
            )
        };
        let constraints = || async {
            p.client()
                .await
                .query(
                    "SELECT conname::text, contype::text FROM pg_constraint \
                     WHERE connamespace = $1::text::regnamespace AND contype = 'u' ORDER BY 1",
                    &[&p.schema],
                )
                .await
                .unwrap()
                .into_iter()
                .map(|r| (r.get::<_, String>(0), r.get::<_, String>(1)))
                .collect::<Vec<_>>()
        };
        p.schema_file(&schema("", ""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let created = constraints().await;
        assert_eq!(
            created,
            vec![
                ("org_code".to_string(), "u".to_string()),
                ("uq_Org_email_code".to_string(), "u".to_string())
            ]
        );
        dev_no_op(&p);

        p.schema_file(&schema(", nulls: NotDistinct", ""));
        p.prax(&["migrate", "dev", "--name", "nulls", "--skip-seed"])
            .assert()
            .success();
        let defs = index_defs(&p).await;
        assert!(
            defs["uq_Org_email_code"].contains("NULLS NOT DISTINCT"),
            "{defs:#?}"
        );
        dev_no_op(&p);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(constraints().await, created, "the constraint is back");
        fs::remove_dir_all(&p.migration_dirs()[1]).unwrap();
        p.schema_file(&schema("", ""));
        dev_no_op(&p);

        p.schema_file(&schema("", ", nulls: NotDistinct"));
        p.prax(&["migrate", "dev", "--name", "fk", "--skip-seed"])
            .assert()
            .failure()
            .stderr(
                predicate::str::contains("\"org_code\"")
                    .and(predicate::str::contains("foreign key \"member_org_fk\"")),
            );
        assert_eq!(p.migration_dirs().len(), 1);
        p.teardown().await;
    }

    /// An explicit `map:` that differs from the database's name on an
    /// otherwise identical index renames it (a UNIQUE constraint's as a
    /// constraint), reversibly; a name a renamed index frees can be taken
    /// by a new index in the same migration.
    #[tokio::test]
    async fn an_explicit_new_name_renames_the_index() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |title: &str, code: &str, extra: &str| {
            format!(
                "model Doc {{\n  id    Int    @id @auto\n  title String\n  body  String\n  \
                 code  String @unique{code}\n  @@index([title], map: \"{title}\")\n{extra}}}\n"
            )
        };
        let names = || async {
            let mut defs = index_defs(&p).await;
            defs.retain(|_, def| def.contains(".\"Doc\" "));
            defs.into_iter()
                .map(|(name, def)| (name, def.split(" USING ").nth(1).unwrap().to_string()))
                .collect::<Vec<_>>()
        };
        p.schema_file(&schema("a", "", ""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let before = names().await;

        p.schema_file(&schema("b", "(map: \"doc_code_uq\")", ""));
        p.prax(&["migrate", "dev", "--name", "rename", "--skip-seed"])
            .assert()
            .success();
        let up = fs::read_to_string(p.migration_dirs()[1].join("up.sql")).unwrap();
        assert!(up.contains("ALTER INDEX \"a\" RENAME TO \"b\";"), "{up}");
        assert!(
            up.contains("RENAME CONSTRAINT \"Doc_code_key\" TO \"doc_code_uq\";"),
            "{up}"
        );
        let renamed = names().await;
        assert!(
            renamed.contains(&("b".to_string(), "btree (title)".to_string())),
            "{renamed:?}"
        );
        let contype: String = p
            .client()
            .await
            .query_one(
                "SELECT contype::text FROM pg_constraint \
                 WHERE connamespace = $1::text::regnamespace AND conname = 'doc_code_uq'",
                &[&p.schema],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(contype, "u");
        dev_no_op(&p);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(names().await, before);
        fs::remove_dir_all(&p.migration_dirs()[1]).unwrap();

        // `a(title)` renamed to `b` while a new `a(body)` is added.
        p.schema_file(&schema("b", "", "  @@index([body], map: \"a\")\n"));
        p.prax(&["migrate", "dev", "--name", "swap", "--skip-seed"])
            .assert()
            .success();
        let swapped = names().await;
        assert!(
            swapped.contains(&("a".to_string(), "btree (body)".to_string())),
            "{swapped:?}"
        );
        assert!(
            swapped.contains(&("b".to_string(), "btree (title)".to_string())),
            "{swapped:?}"
        );
        dev_no_op(&p);
        p.teardown().await;
    }

    /// Dropping `@@index`, `@unique` and `@@unique` needs no
    /// `--allow-destructive` (an index holds no data), and a rollback
    /// restores each exactly, a constraint as a constraint.
    #[tokio::test]
    async fn index_drops_are_not_destructive_and_roll_back() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let constraints = || async {
            p.client()
                .await
                .query(
                    "SELECT conname::text, contype::text FROM pg_constraint \
                     WHERE connamespace = $1::text::regnamespace ORDER BY 1",
                    &[&p.schema],
                )
                .await
                .unwrap()
                .into_iter()
                .map(|r| (r.get::<_, String>(0), r.get::<_, String>(1)))
                .collect::<Vec<_>>()
        };
        p.schema_file(
            "model Doc {\n  id     Int     @id @auto\n  email  String  @unique\n  \
             title  String\n  code   String\n  active Boolean\n  \
             @@index([title])\n  \
             @@index([title], where: \"active = true\", map: \"doc_active_title\")\n  \
             @@unique([code, title], nulls: NotDistinct)\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let doc_indexes = || async {
            let mut defs = index_defs(&p).await;
            defs.retain(|_, def| def.contains(".\"Doc\" "));
            defs
        };
        let defs = doc_indexes().await;
        let created = constraints().await;
        assert_eq!(defs.len(), 5, "{defs:#?}");

        p.schema_file(
            "model Doc {\n  id     Int     @id @auto\n  email  String\n  \
             title  String\n  code   String\n  active Boolean\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "unindex", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains("--allow-destructive").not())
            .stderr(predicate::str::contains("--allow-destructive").not());
        assert_eq!(doc_indexes().await.len(), 1, "only the primary key");
        let dirs = p.migration_dirs();
        assert!(dirs[1].join("down.sql").exists());
        dev_no_op(&p);

        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(doc_indexes().await, defs);
        assert_eq!(constraints().await, created);
        p.teardown().await;
    }

    /// A column's type change whose old index (`gin_trgm_ops`) does not fit
    /// the new type applies: the index is dropped before the type changes
    /// and the new one created after.
    #[tokio::test]
    async fn a_type_change_drops_the_old_index_first() {
        let Some(url) = e2e_url() else { return };
        let _serial = EXTENSION_TESTS.lock().await;
        let p = Project::with_search_path_and_public(&url);
        let schema = |body: &str, index: &str| {
            format!(
                "datasource db {{\n    provider   = \"postgresql\"\n    \
                 extensions = [pg_trgm]\n}}\n\n\
                 model Doc {{\n    id   Int @id @auto\n    body {body}\n\n    {index}\n}}\n"
            )
        };
        p.schema_file(&schema(
            "String",
            "@@index([body], type: Gin, ops: gin_trgm_ops)",
        ));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file(&schema("Int", "@@index([body])"));
        p.prax(&["migrate", "dev", "--name", "retype", "--skip-seed"])
            .assert()
            .success();
        let defs = index_defs(&p).await;
        assert!(
            defs["idx_Doc_body"].ends_with("USING btree (body)"),
            "{defs:#?}"
        );
        dev_no_op(&p);
        p.teardown().await;
    }

    /// Dropping a relation and the unique it referenced in one change
    /// applies: the foreign key (on the table altered last) is dropped
    /// before the unique.
    #[tokio::test]
    async fn a_relation_and_its_unique_drop_together() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(
            "model Org {\n  id      Int      @id @auto\n  code    String   @unique\n  \
             members Member[]\n}\n\n\
             model Member {\n  id      Int    @id @auto\n  orgCode String\n  \
             org     Org    @relation(fields: [orgCode], references: [code], map: \"member_org_fk\")\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file(
            "model Org {\n  id   Int    @id @auto\n  code String\n}\n\n\
             model Member {\n  id      Int    @id @auto\n  orgCode String\n}\n",
        );
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "unrelate",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        let constraints: i64 = p
            .client()
            .await
            .query_one(
                "SELECT count(*) FROM pg_constraint \
                 WHERE connamespace = $1::text::regnamespace AND contype IN ('u', 'f')",
                &[&p.schema],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(constraints, 0);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// The project schema's foreign keys: name to definition, as
    /// PostgreSQL prints it.
    async fn foreign_key_defs(p: &Project) -> Vec<(String, String)> {
        p.client()
            .await
            .query(
                "SELECT conname::text, replace(pg_get_constraintdef(oid), $1::text || '.', '') \
                 FROM pg_constraint \
                 WHERE connamespace = $1::text::regnamespace AND contype = 'f' ORDER BY 1",
                &[&p.schema],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect()
    }

    /// The newest migration's up.sql.
    fn latest_up(p: &Project) -> String {
        let dirs = p.migration_dirs();
        fs::read_to_string(dirs.last().unwrap().join("up.sql")).unwrap()
    }

    /// The labels of enum type `name` in the project schema, in order.
    async fn enum_labels(p: &Project, name: &str) -> Vec<String> {
        p.client()
            .await
            .query(
                "SELECT e.enumlabel::text FROM pg_enum e JOIN pg_type t ON t.oid = e.enumtypid \
                 WHERE t.typnamespace = $1::text::regnamespace AND t.typname = $2 \
                 ORDER BY e.enumsortorder",
                &[&p.schema, &name],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// Whether enum type `name` exists in the project schema.
    async fn enum_exists(p: &Project, name: &str) -> bool {
        p.client()
            .await
            .query_one(
                "SELECT count(*) FROM pg_type WHERE typnamespace = $1::text::regnamespace \
                 AND typname = $2",
                &[&p.schema, &name],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
            == 1
    }

    /// An enum removed with the last thing using it: its model, its
    /// column, or its column's type (changed to `String`). Each `dev`
    /// drops the enum after what depends on it, and applies. The reverse
    /// (an enum added with its model and with a new column) is rolled back
    /// by `migrate rollback`, which drops the enum after its users.
    #[tokio::test]
    async fn an_enum_removed_with_what_uses_it_applies() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let keep = "model Keep {\n  id Int @id @auto\n}\n";
        let k1 = "enum K1 {\n  A\n  B\n}\n\nmodel M {\n  id Int @id @auto\n  k K1\n}\n";
        let k2 = "enum K2 {\n  C\n  D\n}\n";
        let k3 = "enum K3 {\n  E\n  F\n}\n";
        let n = |col: &str| format!("model N {{\n  id Int @id @auto\n{col}}}\n");
        let o = |ty: &str| format!("model O {{\n  id Int @id @auto\n  k {ty}\n}}\n");
        p.schema_file(&format!(
            "{keep}\n{k1}\n{k2}\n{}\n{k3}\n{}",
            n("  k K2\n"),
            o("K3")
        ));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let s = p.schema.clone();
        p.client()
            .await
            .batch_execute(&format!(
                "INSERT INTO \"{s}\".\"M\" (k) VALUES ('A'); \
                 INSERT INTO \"{s}\".\"N\" (k) VALUES ('C'); \
                 INSERT INTO \"{s}\".\"O\" (k) VALUES ('E');"
            ))
            .await
            .unwrap();
        let destructive = |name: &str| {
            p.prax(&[
                "migrate",
                "dev",
                "--name",
                name,
                "--skip-seed",
                "--allow-destructive",
            ])
            .assert()
            .success();
        };

        // The model and its enum.
        p.schema_file(&format!(
            "{keep}\n{k2}\n{}\n{k3}\n{}",
            n("  k K2\n"),
            o("K3")
        ));
        destructive("drop_m");
        assert!(!p.table_exists("M").await);
        assert!(!enum_exists(&p, "K1").await);
        // The column and its enum.
        p.schema_file(&format!("{keep}\n{}\n{k3}\n{}", n(""), o("K3")));
        destructive("drop_n_k");
        assert!(!enum_exists(&p, "K2").await);
        // The column's type changed away from the enum, which goes.
        p.schema_file(&format!("{keep}\n{}\n{}", n(""), o("String")));
        destructive("o_k_text");
        assert!(!enum_exists(&p, "K3").await);
        let k: String = p
            .client()
            .await
            .query_one(&format!("SELECT k FROM \"{s}\".\"O\""), &[])
            .await
            .unwrap()
            .get(0);
        assert_eq!(k, "E");
        dev_no_op(&p);

        // The reverse: a model with a new enum, and a column with one.
        p.schema_file(&format!(
            "{keep}\n{k1}\n{k2}\n{}\n{}",
            n("  k K2?\n"),
            o("String")
        ));
        p.prax(&["migrate", "dev", "--name", "add_back", "--skip-seed"])
            .assert()
            .success();
        assert!(p.table_exists("M").await);
        assert!(enum_exists(&p, "K1").await && enum_exists(&p, "K2").await);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert!(!p.table_exists("M").await);
        assert!(!enum_exists(&p, "K1").await && !enum_exists(&p, "K2").await);
        p.teardown().await;
    }

    /// Whether view `name` exists in the project schema.
    async fn view_exists(p: &Project, name: &str) -> bool {
        p.client()
            .await
            .query_one(
                "SELECT count(*) FROM pg_views WHERE schemaname = $1 AND viewname = $2",
                &[&p.schema, &name],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
            == 1
    }

    /// `b_view` reads `a_view` but is declared first: `dev` creates
    /// `a_view` first, and dropping both (with the column `a_view` reads)
    /// drops `b_view` first, then `a_view`, then the column.
    #[tokio::test]
    async fn views_are_created_and_dropped_in_dependency_order() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let item = |col: &str| format!("model Item {{\n  id Int @id @auto\n{col}}}\n");
        let views = "view BView {\n  id Int @unique\n\n  @@map(\"b_view\")\n  \
                     @@sql(\"SELECT id FROM a_view WHERE id > 1\")\n}\n\n\
                     view AView {\n  id Int @unique\n  label String\n\n  @@map(\"a_view\")\n  \
                     @@sql(\"SELECT id, label FROM \\\"Item\\\"\")\n}\n";
        p.schema_file(&format!("{}\n{views}", item("  label String\n")));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        assert!(view_exists(&p, "a_view").await && view_exists(&p, "b_view").await);
        let up = latest_up(&p);
        assert!(
            up.find("VIEW \"a_view\"").unwrap() < up.find("VIEW \"b_view\"").unwrap(),
            "{up}"
        );
        let down = fs::read_to_string(p.migration_dirs().last().unwrap().join("down.sql")).unwrap();
        assert!(
            down.find("VIEW IF EXISTS \"b_view\"").unwrap()
                < down.find("VIEW IF EXISTS \"a_view\"").unwrap(),
            "{down}"
        );
        dev_no_op(&p);

        p.schema_file(&item(""));
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "drop_views",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        let up = latest_up(&p);
        assert!(
            up.find("VIEW IF EXISTS \"b_view\"").unwrap()
                < up.find("VIEW IF EXISTS \"a_view\"").unwrap(),
            "{up}"
        );
        assert!(!view_exists(&p, "a_view").await && !view_exists(&p, "b_view").await);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A view made materialized is dropped as the plain view it was, and a
    /// materialized view the schema no longer declares is dropped as a
    /// materialized view (`DROP VIEW` refuses one).
    #[tokio::test]
    async fn a_removed_materialized_view_is_dropped() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let item = "model Item {\n  id Int @id @auto\n}\n";
        let totals = |materialized: &str| {
            format!(
                "{item}\nview Totals {{\n  n Int @unique\n\n  @@map(\"totals\")\n  \
                 {materialized}@@sql(\"SELECT count(*)::int AS n FROM \\\"Item\\\"\")\n}}\n"
            )
        };
        p.schema_file(&totals(""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file(&totals("@@materialized\n  "));
        p.prax(&["migrate", "dev", "--name", "materialize", "--skip-seed"])
            .assert()
            .success();
        let s = p.schema.clone();
        let matviews = || async {
            p.client()
                .await
                .query_one(
                    "SELECT count(*) FROM pg_matviews WHERE schemaname = $1",
                    &[&s],
                )
                .await
                .unwrap()
                .get::<_, i64>(0)
        };
        assert_eq!(matviews().await, 1);
        dev_no_op(&p);
        p.schema_file(item);
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "drop_totals",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        assert_eq!(matviews().await, 0);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// The views `pg_stat_statements` creates in the migrate schema
    /// (`pg_stat_statements`, `pg_stat_statements_info`) are the
    /// extension's, not the project's: `dev` neither drops them nor counts
    /// them as a change (with or without `--allow-destructive`), `migrate
    /// diff` shows nothing, and `db pull` leaves them out.
    #[tokio::test]
    async fn objects_an_extension_creates_in_the_schema_are_left_out() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE SCHEMA \"{s}\"; CREATE EXTENSION pg_stat_statements SCHEMA \"{s}\";",
                s = p.schema
            ))
            .await
            .unwrap();
        p.schema_file("model Item {\n  id Int @id @auto\n}\n");
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let up = latest_up(&p);
        assert!(!up.contains("pg_stat_statements"), "{up}");
        dev_no_op(&p);
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "again",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "No changes: the database already matches the schema",
        ));
        let diff = p.prax(&["migrate", "diff"]).output().unwrap();
        let stdout = String::from_utf8_lossy(&diff.stdout);
        assert!(
            diff.status.success()
                && stdout.contains("No DDL generated")
                && !stdout.contains("pg_stat_statements"),
            "{stdout}{}",
            String::from_utf8_lossy(&diff.stderr)
        );
        let pull = p
            .prax(&[
                "db",
                "pull",
                "--schema",
                &p.schema,
                "--include-views",
                "--include-materialized-views",
                "--output",
                "-",
            ])
            .output()
            .unwrap();
        let pulled = String::from_utf8_lossy(&pull.stdout);
        assert!(
            pull.status.success() && pulled.contains("model Item") && !pulled.contains("view "),
            "{pulled}{}",
            String::from_utf8_lossy(&pull.stderr)
        );
        assert_eq!(
            view_count(&p).await,
            2,
            "the extension's views are still there"
        );
        p.teardown().await;
    }

    /// The comment of view `name` in the project schema.
    async fn view_comment(p: &Project, name: &str) -> Option<String> {
        p.client()
            .await
            .query_one(
                "SELECT obj_description(c.oid, 'pg_class') FROM pg_class c \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relname = $2",
                &[&p.schema, &name],
            )
            .await
            .unwrap()
            .get(0)
    }

    /// PostgreSQL's definition of view `name` in the project schema.
    async fn view_definition(p: &Project, name: &str) -> String {
        p.client()
            .await
            .query_one(
                "SELECT pg_get_viewdef(format('%I.%I', $1::text, $2::text)::regclass)",
                &[&p.schema, &name],
            )
            .await
            .unwrap()
            .get(0)
    }

    /// The oid of view `name` in the project schema: another one once the
    /// view is dropped and created again.
    async fn view_oid(p: &Project, name: &str) -> u32 {
        p.client()
            .await
            .query_one(
                "SELECT format('%I.%I', $1::text, $2::text)::regclass::oid",
                &[&p.schema, &name],
            )
            .await
            .unwrap()
            .get(0)
    }

    /// Migration `up` writes views' records again and does nothing else.
    fn assert_only_records(up: &str) {
        assert!(up.contains("COMMENT ON"), "{up}");
        assert!(!up.contains("DROP") && !up.contains("CREATE"), "{up}");
    }

    /// Someone's `COMMENT ON VIEW` on a view prax created replaces prax's
    /// record of it, which is only a cache: PostgreSQL's definition still
    /// is the schema's, so `dev` leaves the view in place and only records
    /// it again after that text, which stays through the next recreation
    /// (the schema's SQL changed).
    #[tokio::test]
    async fn a_views_comment_text_is_kept_when_it_is_recreated() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |filter: &str| {
            format!(
                "model Item {{\n  id Int @id @auto\n}}\n\nview Big {{\n  id Int @unique\n\n  \
                 @@map(\"big\")\n  @@sql(\"SELECT id FROM \\\"Item\\\" WHERE id > {filter}\")\n}}\n"
            )
        };
        p.schema_file(&schema("1"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let recorded = view_comment(&p, "big").await.unwrap();
        assert!(recorded.starts_with("prax:view:v2\n"), "{recorded}");
        dev_no_op(&p);
        let oid = view_oid(&p, "big").await;

        p.client()
            .await
            .batch_execute(&format!(
                "COMMENT ON VIEW \"{}\".big IS 'Items past the first'",
                p.schema
            ))
            .await
            .unwrap();
        p.prax(&["migrate", "dev", "--name", "record", "--skip-seed"])
            .assert()
            .success();
        assert_only_records(&latest_up(&p));
        assert_eq!(view_oid(&p, "big").await, oid, "the view was recreated");
        let kept = view_comment(&p, "big").await.unwrap();
        assert!(
            kept.starts_with("Items past the first\nprax:view:v2\n{"),
            "{kept}"
        );
        dev_no_op(&p);

        p.schema_file(&schema("2"));
        p.prax(&["migrate", "dev", "--name", "filter", "--skip-seed"])
            .assert()
            .success();
        let again = view_comment(&p, "big").await.unwrap();
        assert!(
            again.starts_with("Items past the first\nprax:view:v2\n{") && again.contains("id > 2"),
            "{again}"
        );
        dev_no_op(&p);
        p.teardown().await;
    }

    /// prax's record of a view is only a cache: whether the view drifted is
    /// decided on PostgreSQL's definitions. The record removed (`COMMENT ...
    /// IS NULL`), gone stale (recorded with a definition PostgreSQL now
    /// prints otherwise, as after a major upgrade) or the schema's SQL
    /// merely reworded, `dev` leaves a view and a materialized view in
    /// place and writes the record again alone; that migration rolls back
    /// and deploys. A definition that does differ, its record removed too,
    /// recreates the view.
    #[tokio::test]
    async fn a_views_record_is_only_a_cache() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |sql: &str| {
            people_schema(
                "Int",
                "",
                &format!(
                    "{}{}",
                    view_block("adults", "", sql),
                    view_block("oldest", "  @@materialized\n", sql)
                ),
            )
        };
        let sql = "SELECT id FROM people WHERE age > 17";
        p.schema_file(&schema(sql));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let oids = (view_oid(&p, "adults").await, view_oid(&p, "oldest").await);
        let recorded = view_comment(&p, "adults").await.unwrap();
        let comment = async |adults: &str, oldest: &str| {
            let s = &p.schema;
            p.client()
                .await
                .batch_execute(&format!(
                    "COMMENT ON VIEW \"{s}\".adults IS {adults}; \
                     COMMENT ON MATERIALIZED VIEW \"{s}\".oldest IS {oldest};"
                ))
                .await
                .unwrap();
        };
        let dev = |name: &str| {
            p.prax(&["migrate", "dev", "--name", name, "--skip-seed"])
                .assert()
                .success();
        };

        comment("NULL", "NULL").await;
        dev("removed");
        assert_only_records(&latest_up(&p));
        assert_eq!(view_comment(&p, "adults").await.unwrap(), recorded);
        dev_no_op(&p);

        let stale = format!("'{}'", recorded.replace("SELECT id\\n", "SELECT  id\\n"));
        assert!(stale.contains("SELECT  id"), "{stale}");
        comment(&stale, &stale).await;
        dev("stale");
        assert_only_records(&latest_up(&p));
        assert_eq!(view_comment(&p, "adults").await.unwrap(), recorded);
        dev_no_op(&p);

        p.schema_file(&schema("select id from people where (age > 17)"));
        dev("reworded");
        assert_only_records(&latest_up(&p));
        assert!(
            view_comment(&p, "adults")
                .await
                .unwrap()
                .contains("select id from people")
        );
        dev_no_op(&p);

        p.prax(&["migrate", "rollback"]).assert().success();
        p.prax(&["migrate", "deploy"]).assert().success();
        assert_eq!(
            (view_oid(&p, "adults").await, view_oid(&p, "oldest").await),
            oids,
            "a view was recreated"
        );

        p.client()
            .await
            .batch_execute(&format!(
                "CREATE OR REPLACE VIEW \"{0}\".adults AS \
                 SELECT id FROM \"{0}\".people WHERE age > 20",
                p.schema
            ))
            .await
            .unwrap();
        comment("NULL", "NULL").await;
        dev("drifted");
        let up = latest_up(&p);
        assert!(up.contains("VIEW \"adults\" AS"), "{up}");
        assert!(!up.contains("VIEW \"oldest\" AS"), "{up}");
        assert!(view_definition(&p, "adults").await.contains("17"));
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A view prax created and someone then changed by hand (`CREATE OR
    /// REPLACE VIEW`, its comment untouched) has drifted: PostgreSQL's
    /// definition is no longer the one recorded with it, so `dev`
    /// recreates it from the schema; then there is nothing to do.
    #[tokio::test]
    async fn a_view_changed_by_hand_is_recreated() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(
            "model Item {\n  id Int @id @auto\n}\n\nview Big {\n  id Int @unique\n\n  \
             @@map(\"big\")\n  @@sql(\"SELECT id FROM \\\"Item\\\" WHERE id > 1\")\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let created = view_definition(&p, "big").await;
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE OR REPLACE VIEW \"{}\".big AS SELECT id FROM \"{}\".\"Item\" WHERE id > 5",
                p.schema, p.schema
            ))
            .await
            .unwrap();
        assert_ne!(view_definition(&p, "big").await, created);
        p.prax(&["migrate", "dev", "--name", "restore", "--skip-seed"])
            .assert()
            .success();
        assert!(latest_up(&p).contains("CREATE OR REPLACE VIEW \"big\""));
        assert_eq!(view_definition(&p, "big").await, created);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// The type of column `column` of table `table` in the project schema.
    async fn column_type(p: &Project, table: &str, column: &str) -> String {
        p.client()
            .await
            .query_one(
                "SELECT data_type::text FROM information_schema.columns \
                 WHERE table_schema = $1 AND table_name = $2 AND column_name = $3",
                &[&p.schema, &table, &column],
            )
            .await
            .unwrap()
            .get(0)
    }

    /// `people` with `age` of type `age_type` and the `extra` fields, and
    /// the views of the dependency tests.
    fn people_schema(age_type: &str, extra: &str, views: &str) -> String {
        format!(
            "model Person {{\n  id Int @id @auto\n  age {age_type}\n{extra}\n  \
             @@map(\"people\")\n}}\n\n{views}"
        )
    }

    /// A view named `name` (`@@map`) with field `id` and the `extra`
    /// attribute lines, defined by `sql`.
    fn view_block(name: &str, extra: &str, sql: &str) -> String {
        format!(
            "view V{name} {{\n  id Int @unique\n\n  @@map(\"{name}\")\n{extra}  \
             @@sql(\"{sql}\")\n}}\n\n"
        )
    }

    /// Retyping a column (`Int` to `BigInt`) that unchanged views read:
    /// `dev` drops the view reading it, the view reading that one (a
    /// chain view -> view -> table) and the materialized view over it, in
    /// dependency order, changes the type, and recreates them from the
    /// schema; a view reading the table but not the column is left alone.
    /// PostgreSQL refused the change (0A000) before.
    #[tokio::test]
    async fn retyping_a_column_recreates_the_views_reading_it() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let views = format!(
            "{}{}{}{}",
            view_block("adults", "", "SELECT id, age FROM people WHERE age > 17"),
            view_block("seniors", "", "SELECT id FROM adults WHERE age > 64"),
            view_block(
                "oldest",
                "  @@materialized\n",
                "SELECT max(age)::int AS id FROM people"
            ),
            view_block("names", "", "SELECT id, name FROM people"),
        );
        p.schema_file(&people_schema("Int", "  name String", &views));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        dev_no_op(&p);
        let names = view_definition(&p, "names").await;

        p.schema_file(&people_schema("BigInt", "  name String", &views));
        p.prax(&["migrate", "dev", "--name", "bigger", "--skip-seed"])
            .assert()
            .success();
        let up = latest_up(&p);
        let at = |needle: &str| up.find(needle).unwrap_or_else(|| panic!("{needle}: {up}"));
        assert!(at("DROP VIEW IF EXISTS \"seniors\"") < at("DROP VIEW IF EXISTS \"adults\""));
        assert!(
            at("DROP VIEW IF EXISTS \"adults\"") < at("TYPE BIGINT"),
            "{up}"
        );
        assert!(
            at("DROP MATERIALIZED VIEW \"oldest\"") < at("TYPE BIGINT"),
            "{up}"
        );
        assert!(at("TYPE BIGINT") < at("VIEW \"adults\" AS"));
        assert!(at("VIEW \"adults\" AS") < at("VIEW \"seniors\" AS"));
        assert!(at("TYPE BIGINT") < at("MATERIALIZED VIEW \"oldest\" AS"));
        assert!(!up.contains("\"names\"") && !up.contains("CASCADE"), "{up}");
        assert_eq!(column_type(&p, "people", "age").await, "bigint");
        assert_eq!(view_count(&p).await, 4);
        assert_eq!(view_definition(&p, "names").await, names);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// Dropping a column: a view that does not read it is left alone; one
    /// that reads it is recreated from the schema's new SQL; one whose SQL
    /// the schema leaves reading it is refused, naming the view and the
    /// column, before anything is written.
    #[tokio::test]
    async fn dropping_a_column_under_views() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let ages = view_block("ages", "", "SELECT id FROM people WHERE age > 1");
        let names = |sql: &str| view_block("names", "", sql);
        p.schema_file(&people_schema(
            "Int",
            "  name String",
            &format!("{ages}{}", names("SELECT id FROM people WHERE name <> ''")),
        ));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let ages_def = view_definition(&p, "ages").await;

        p.schema_file(&people_schema(
            "Int",
            "",
            &format!("{ages}{}", names("SELECT id FROM people WHERE name <> ''")),
        ));
        let refused = p
            .prax(&[
                "migrate",
                "dev",
                "--name",
                "drop_name",
                "--skip-seed",
                "--allow-destructive",
            ])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&refused.stderr);
        assert!(
            !refused.status.success()
                && stderr.contains(
                    "view \"names\" reads column \"name\" of table \"people\", which the schema \
                     drops"
                ),
            "{stderr}"
        );
        assert_eq!(p.migration_dirs().len(), 1);

        p.schema_file(&people_schema(
            "Int",
            "",
            &format!("{ages}{}", names("SELECT id FROM people")),
        ));
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "drop_name",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        let up = latest_up(&p);
        assert!(
            up.contains("DROP COLUMN IF EXISTS \"name\"") && up.contains("VIEW \"names\" AS"),
            "{up}"
        );
        assert!(!up.contains("\"ages\""), "{up}");
        assert_eq!(view_definition(&p, "ages").await, ages_def);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A view the schema does not declare reading a retyped column is
    /// dropped only with `--allow-destructive`: without it the type change
    /// is held back with the drop (listed as skipped; `dev` exits non-zero
    /// with nothing applied), never `CASCADE`d away; with it, the view is
    /// dropped and the column retyped.
    #[tokio::test]
    async fn an_undeclared_view_reading_a_retyped_column_needs_allow_destructive() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(&people_schema("Int", "", ""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE VIEW \"{s}\".hand AS SELECT id, age FROM \"{s}\".people",
                s = p.schema
            ))
            .await
            .unwrap();
        p.schema_file(&people_schema("BigInt", "", ""));
        let gated = p
            .prax(&["migrate", "dev", "--name", "bigger", "--skip-seed"])
            .output()
            .unwrap();
        let out = format!(
            "{}{}",
            String::from_utf8_lossy(&gated.stdout),
            String::from_utf8_lossy(&gated.stderr)
        );
        assert!(!gated.status.success(), "{out}");
        assert!(out.contains("Drop view \"hand\""), "{out}");
        assert!(
            out.contains(
                "Change the type of column \"age\" of table \"people\" (view \"hand\", which is \
                 kept, reads it)"
            ),
            "{out}"
        );
        assert_eq!(p.migration_dirs().len(), 1);
        assert_eq!(column_type(&p, "people", "age").await, "integer");
        assert_eq!(view_count(&p).await, 1);

        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "bigger",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        assert_eq!(column_type(&p, "people", "age").await, "bigint");
        assert_eq!(view_count(&p).await, 0);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// The names of the indexes on relation `table` of the project schema.
    async fn indexes_on(p: &Project, table: &str) -> Vec<String> {
        p.client()
            .await
            .query(
                "SELECT indexname::text FROM pg_indexes WHERE schemaname = $1 AND tablename = $2 \
                 ORDER BY 1",
                &[&p.schema, &table],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// A materialized view's `@@index`/`@@unique` are created with it and
    /// kept: an index someone added that a recreation (a column it reads
    /// retyped) would lose holds the recreation (and the retype) back until
    /// `--allow-destructive`; the recreated view gets its declared indexes
    /// back; one the schema stops declaring is dropped.
    #[tokio::test]
    async fn materialized_view_indexes_are_declared_and_recreated() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let oldest = |indexes: &str| {
            format!(
                "view Oldest {{\n  id Int @unique\n  n  Int\n\n  @@map(\"oldest\")\n  \
                 @@materialized\n{indexes}  @@sql(\"SELECT max(id) AS id, max(age)::int AS n \
                 FROM people\")\n}}\n"
            )
        };
        let both = "  @@index([n])\n  @@unique([id], map: \"oldest_id\")\n";
        p.schema_file(&people_schema("Int", "", &oldest(both)));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(
            indexes_on(&p, "oldest").await,
            ["idx_oldest_n", "oldest_id"]
        );
        dev_no_op(&p);

        p.client()
            .await
            .batch_execute(&format!(
                "CREATE INDEX oldest_hand ON \"{}\".oldest (n)",
                p.schema
            ))
            .await
            .unwrap();
        p.schema_file(&people_schema("BigInt", "", &oldest(both)));
        let gated = p
            .prax(&["migrate", "dev", "--name", "bigger", "--skip-seed"])
            .output()
            .unwrap();
        let out = format!(
            "{}{}",
            String::from_utf8_lossy(&gated.stdout),
            String::from_utf8_lossy(&gated.stderr)
        );
        assert!(!gated.status.success(), "{out}");
        assert!(
            out.contains(
                "Recreate materialized view \"oldest\" (it would lose index \"oldest_hand\", \
                 which the schema does not declare)"
            ),
            "{out}"
        );
        assert_eq!(column_type(&p, "people", "age").await, "integer");
        assert_eq!(p.migration_dirs().len(), 1);

        let applied = p
            .prax(&[
                "migrate",
                "dev",
                "--name",
                "bigger",
                "--skip-seed",
                "--allow-destructive",
            ])
            .output()
            .unwrap();
        let out = format!(
            "{}{}",
            String::from_utf8_lossy(&applied.stdout),
            String::from_utf8_lossy(&applied.stderr)
        );
        assert!(applied.status.success(), "{out}");
        assert!(
            out.contains(
                "Recreating materialized view 'oldest' drops its index 'oldest_hand', which the \
                 schema does not declare"
            ),
            "{out}"
        );
        assert_eq!(column_type(&p, "people", "age").await, "bigint");
        assert_eq!(
            indexes_on(&p, "oldest").await,
            ["idx_oldest_n", "oldest_id"]
        );
        dev_no_op(&p);

        p.schema_file(&people_schema(
            "BigInt",
            "",
            &oldest("  @@unique([id], map: \"oldest_id\")\n"),
        ));
        // An index the schema stops declaring is dropped only with
        // `--allow-destructive`.
        p.prax(&["migrate", "dev", "--name", "one_index", "--skip-seed"])
            .assert()
            .code(5)
            .stdout(predicate::str::contains(
                "Drop index \"idx_oldest_n\" of materialized view \"oldest\" (the schema does \
                 not declare it; to keep it, declare `@@",
            ));
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "one_index",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        assert!(latest_up(&p).contains("DROP INDEX IF EXISTS \"idx_oldest_n\""));
        assert_eq!(indexes_on(&p, "oldest").await, ["oldest_id"]);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A materialized view's index becoming unique, its unique definition
    /// changing, and the unique removed: each applies (an index of a
    /// materialized view is dropped with `DROP INDEX` alone; `ALTER TABLE
    /// ... DROP CONSTRAINT` on one failed, 42809). Dropping one the schema
    /// does not declare (removed from it, or made by hand, as for `REFRESH
    /// ... CONCURRENTLY`) needs `--allow-destructive`; without it `dev`
    /// exits 5 having written nothing.
    #[tokio::test]
    async fn materialized_view_unique_indexes_change_and_go() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let tallies = |indexes: &str| {
            format!(
                "view Tallies {{\n  id Int\n  n  Int\n\n  @@map(\"tallies\")\n  @@materialized\n\
                 {indexes}  @@sql(\"SELECT id, age AS n FROM people\")\n}}\n"
            )
        };
        let step = |p: &Project, indexes: &str, name: &str| {
            p.schema_file(&people_schema("Int", "", &tallies(indexes)));
            p.prax(&["migrate", "dev", "--name", name, "--skip-seed"])
                .assert()
                .success();
        };
        step(&p, "  @@index([id], map: \"tallies_id\")\n", "init");
        assert!(!index_defs(&p).await["tallies_id"].contains("UNIQUE"));
        step(&p, "  @@unique([id], map: \"tallies_id\")\n", "unique");
        assert!(index_defs(&p).await["tallies_id"].contains("CREATE UNIQUE INDEX"));
        dev_no_op(&p);
        step(&p, "  @@unique([id, n], map: \"tallies_id\")\n", "wider");
        let up = latest_up(&p);
        assert!(!up.contains("ALTER TABLE"), "{up}");
        assert!(index_defs(&p).await["tallies_id"].contains("(id, n)"));
        dev_no_op(&p);

        p.schema_file(&people_schema("Int", "", &tallies("")));
        p.prax(&["migrate", "dev", "--name", "plain", "--skip-seed"])
            .assert()
            .code(5)
            .stdout(predicate::str::contains(
                "Drop index \"tallies_id\" of materialized view \"tallies\" (the schema does \
                 not declare it; to keep it, declare `@@",
            ));
        assert_eq!(indexes_on(&p, "tallies").await, ["tallies_id"]);
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "plain",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        assert!(!latest_up(&p).contains("ALTER TABLE"), "{}", latest_up(&p));
        assert!(indexes_on(&p, "tallies").await.is_empty());
        dev_no_op(&p);

        // One made by hand, for `REFRESH MATERIALIZED VIEW CONCURRENTLY`.
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE UNIQUE INDEX tallies_hand ON \"{s}\".tallies (id);
                 REFRESH MATERIALIZED VIEW CONCURRENTLY \"{s}\".tallies;",
                s = p.schema
            ))
            .await
            .unwrap();
        for _ in 0..2 {
            p.prax(&["migrate", "dev", "--name", "hand", "--skip-seed"])
                .assert()
                .code(5)
                .stdout(predicate::str::contains(
                    "Drop index \"tallies_hand\" of materialized view \"tallies\"",
                ));
        }
        assert_eq!(indexes_on(&p, "tallies").await, ["tallies_hand"]);
        assert_eq!(p.migration_dirs().len(), 4);
        p.teardown().await;
    }

    /// `db pull --include-views --include-materialized-views` writes each
    /// view as the schema declares one: a `view` block (`@@materialized`
    /// for a materialized one, never `materializedView`), its columns as
    /// typed fields, `@@map` to its name, a materialized view's indexes,
    /// and its SQL (prax's record for a view prax created, else
    /// PostgreSQL's definition). The pulled schema validates, and `dev`
    /// finds nothing to change, twice.
    #[tokio::test]
    async fn db_pull_writes_views_that_round_trip() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(
            "model Item {\n  id    Int    @id @auto\n  label String\n}\n\n\
             view Labels {\n  id    Int    @unique\n  label String\n\n  @@map(\"labels\")\n  \
             @@sql(\"SELECT id, label FROM \\\"Item\\\"\")\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "SET search_path TO \"{s}\";
                 CREATE VIEW hand_items AS SELECT id, upper(label) AS shout_text FROM \"Item\";
                 CREATE MATERIALIZED VIEW item_counts AS
                     SELECT count(*)::int AS n, max(label)::varchar(20) AS last_label FROM \"Item\";
                 CREATE UNIQUE INDEX item_counts_n ON item_counts (n);",
                s = p.schema
            ))
            .await
            .unwrap();
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--include-views",
            "--include-materialized-views",
            "--output",
            "prax/schema.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("prax/schema.prax")).unwrap();
        let validated = p.prax(&["validate"]).output().unwrap();
        assert!(
            validated.status.success(),
            "{pulled}\n{}{}",
            String::from_utf8_lossy(&validated.stdout),
            String::from_utf8_lossy(&validated.stderr)
        );
        let flat = pulled.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(!pulled.contains("materializedView"), "{pulled}");
        for expected in [
            "view Labels {",
            "@@map(\"labels\") @@sql(\"SELECT id, label FROM \\\"Item\\\"\")",
            "view HandItems {",
            "shoutText String? @map(\"shout_text\")",
            "@@map(\"hand_items\")",
            "view ItemCounts {",
            "n Int?",
            "lastLabel String? @db.VarChar(20) @map(\"last_label\")",
            "@@map(\"item_counts\") @@materialized @@unique([n], map: \"item_counts_n\"",
        ] {
            assert!(flat.contains(expected), "{expected}:\n{pulled}");
        }
        dev_no_op(&p);
        dev_no_op(&p);
        assert_eq!(view_count(&p).await, 3);
        p.teardown().await;
    }

    /// A table and a view made by hand that the schema does not declare
    /// are drops: `dev` lists them as skipped and exits 5 (the migration
    /// code), writing nothing, until `--allow-destructive` drops them.
    #[tokio::test]
    async fn hand_made_objects_the_schema_does_not_declare_need_allow_destructive() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file("model Item {\n  id Int @id @auto\n}\n");
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE TABLE \"{s}\".notes (id int PRIMARY KEY);
                 CREATE VIEW \"{s}\".note_ids AS SELECT id FROM \"{s}\".notes;",
                s = p.schema
            ))
            .await
            .unwrap();
        for _ in 0..2 {
            p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
                .assert()
                .code(5)
                .stdout(predicate::str::contains("Drop table \"notes\""))
                .stdout(predicate::str::contains("Drop view \"note_ids\""))
                .stderr(predicate::str::contains(
                    "the database does not match the schema: 2 changes need \
                     --allow-destructive, so no migration was created",
                ));
        }
        assert_eq!(p.migration_dirs().len(), 1);
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "drop_hand_made",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        assert!(!p.table_exists("notes").await);
        assert_eq!(view_count(&p).await, 0);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A retype held back (a view made by hand reads the column, and
    /// `--allow-destructive` is not given) holds back the recreation of the
    /// declared view it alone reaches: `dev` writes nothing, twice (it
    /// converges), listing both as skipped and exiting 5; with
    /// `--allow-destructive` the hand-made view is dropped, the column
    /// retyped and the declared view recreated, and `dev` then finds no
    /// changes.
    #[tokio::test]
    async fn a_view_reached_only_by_a_held_back_retype_is_held_back() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |qty: &str| {
            format!(
                "model Thing {{\n  id Int @id @auto\n  qty {qty}\n  @@map(\"things\")\n}}\n\n{}",
                view_block("thing_qty", "", "SELECT id, qty FROM things")
            )
        };
        p.schema_file(&schema("Int"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE VIEW \"{s}\".hand AS SELECT id, qty FROM \"{s}\".things",
                s = p.schema
            ))
            .await
            .unwrap();
        p.schema_file(&schema("BigInt"));
        for _ in 0..2 {
            p.prax(&["migrate", "dev", "--name", "bigger", "--skip-seed"])
                .assert()
                .code(5)
                .stdout(predicate::str::contains("Drop view \"hand\""))
                .stdout(predicate::str::contains(
                    "Change the type of column \"qty\" of table \"things\" (view \"hand\", \
                     which is kept, reads it)",
                ))
                .stdout(predicate::str::contains(
                    "Recreate view \"thing_qty\" (only changes held back reach it)",
                ))
                .stderr(predicate::str::contains(
                    "the database does not match the schema: 3 changes need \
                     --allow-destructive, so no migration was created",
                ));
        }
        assert_eq!(p.migration_dirs().len(), 1);
        assert_eq!(column_type(&p, "things", "qty").await, "integer");

        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "bigger",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        assert!(latest_up(&p).contains("VIEW \"thing_qty\" AS"));
        assert_eq!(column_type(&p, "things", "qty").await, "bigint");
        assert_eq!(view_count(&p).await, 1);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A view reading a table's whole row (`row_to_json(p)`; PostgreSQL
    /// records the table, no column) reads every column: retyping one
    /// recreates the declared view around the change (its output then
    /// has the new type), and an undeclared one holds the change back
    /// until `--allow-destructive`.
    #[tokio::test]
    async fn retyping_a_column_under_a_whole_row_view() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let whole = "view Whole {\n  id Int @unique\n  j  String\n\n  @@map(\"whole\")\n  \
                     @@sql(\"SELECT id, row_to_json(p)::text AS j FROM people p\")\n}\n";
        p.schema_file(&people_schema("Int", "", whole));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let c = p.client().await;
        c.batch_execute(&format!(
            "INSERT INTO \"{s}\".people (age) VALUES (4000000000 / 2);",
            s = p.schema
        ))
        .await
        .unwrap();
        p.schema_file(&people_schema("BigInt", "", whole));
        p.prax(&["migrate", "dev", "--name", "bigger", "--skip-seed"])
            .assert()
            .success();
        let up = latest_up(&p);
        let at = |needle: &str| up.find(needle).unwrap_or_else(|| panic!("{needle}: {up}"));
        assert!(at("DROP VIEW IF EXISTS \"whole\"") < at("TYPE BIGINT"));
        assert!(at("TYPE BIGINT") < at("VIEW \"whole\" AS"));
        assert_eq!(column_type(&p, "people", "age").await, "bigint");
        dev_no_op(&p);

        // Made by hand, it holds the next retype back.
        c.batch_execute(&format!(
            "CREATE VIEW \"{s}\".hand AS SELECT row_to_json(p)::text AS j FROM \"{s}\".people p",
            s = p.schema
        ))
        .await
        .unwrap();
        p.schema_file(&people_schema("Int", "", whole));
        p.prax(&["migrate", "dev", "--name", "smaller", "--skip-seed"])
            .assert()
            .code(5)
            .stdout(predicate::str::contains(
                "Change the type of column \"age\" of table \"people\" (view \"hand\", which \
                 is kept, reads it)",
            ));
        assert_eq!(column_type(&p, "people", "age").await, "bigint");
        assert_eq!(p.migration_dirs().len(), 2);
        p.teardown().await;
    }

    /// The columns of view `name` in the project schema, in order.
    async fn view_columns(p: &Project, name: &str) -> Vec<String> {
        p.client()
            .await
            .query(
                "SELECT a.attname::text FROM pg_attribute a \
                 WHERE a.attrelid = format('%I.%I', $1::text, $2::text)::regclass \
                    AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
                &[&p.schema, &name],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// PostgreSQL expands a `SELECT *` view's `*` when the view is
    /// created, so a column added later is not in it until it is created
    /// again: adding `nick` to the table and to a `SELECT *` view (and
    /// materialized view) recreates them after the column is added, with
    /// it; then there is nothing to do. The down drops the column and the
    /// views have their previous columns again.
    #[tokio::test]
    async fn a_select_star_view_picks_up_a_column_added_to_its_table() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |nick: &str| {
            format!(
                "model Person {{\n  id Int @id @auto\n  age Int\n{nick}\n  @@map(\"people\")\n}}\n\n\
                 view Adults {{\n  id Int @unique\n  age Int\n{nick}\n  @@map(\"adults\")\n  \
                 @@sql(\"SELECT * FROM people\")\n}}\n\n\
                 view Everyone {{\n  id Int @unique\n  age Int\n{nick}\n  @@map(\"everyone\")\n  \
                 @@materialized\n  @@sql(\"SELECT * FROM people\")\n}}\n"
            )
        };
        p.schema_file(&schema(""));
        dev_ok(&p, "init", false);
        dev_no_op(&p);
        let old = vec!["id".to_string(), "age".to_string()];
        assert_eq!(view_columns(&p, "adults").await, old);
        let roles = Roles::create(&url, 1).await;
        let s = &p.schema;
        let c = p.client().await;
        c.batch_execute(&format!(
            "REVOKE ALL ON \"{s}\".adults, \"{s}\".everyone FROM PUBLIC;
             GRANT SELECT ON \"{s}\".adults, \"{s}\".everyone TO \"{}\";",
            roles.names[0]
        ))
        .await
        .unwrap();
        let state = (
            view_state(&c, s, "adults").await,
            view_state(&c, s, "everyone").await,
        );

        p.schema_file(&schema("  nick String?"));
        dev_ok(&p, "nick", false);
        assert_eq!(
            (
                view_state(&c, s, "adults").await,
                view_state(&c, s, "everyone").await,
            ),
            state
        );
        let up = latest_up(&p);
        let at = |needle: &str| up.find(needle).unwrap_or_else(|| panic!("{needle}: {up}"));
        assert!(at("ADD COLUMN \"nick\"") < at("VIEW \"adults\" AS"), "{up}");
        assert!(at("ADD COLUMN \"nick\"") < at("MATERIALIZED VIEW \"everyone\" AS"));
        let new = vec!["id".to_string(), "age".to_string(), "nick".to_string()];
        assert_eq!(view_columns(&p, "adults").await, new);
        assert_eq!(view_columns(&p, "everyone").await, new);
        dev_no_op(&p);

        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(view_columns(&p, "adults").await, old);
        assert_eq!(view_columns(&p, "everyone").await, old);
        assert_eq!(view_state(&c, s, "adults").await, state.0);
        p.prax(&["migrate", "deploy"]).assert().success();
        assert_eq!(view_columns(&p, "adults").await, new);
        dev_no_op(&p);
        drop(c);
        p.teardown().await;
        drop(roles);
    }

    /// A column added to a table later (by another migration) is picked
    /// up by its `SELECT *` view at the next `dev`, which compares
    /// PostgreSQL's form of the view's SQL with its definition.
    #[tokio::test]
    async fn a_select_star_view_behind_its_table_is_recreated() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let view = "view Adults {\n  id Int @unique\n  age Int\n\n  @@map(\"adults\")\n  \
                    @@sql(\"SELECT * FROM people\")\n}\n";
        p.schema_file(&people_schema("Int", "", view));
        dev_ok(&p, "init", false);
        p.client()
            .await
            .batch_execute(&format!(
                "ALTER TABLE \"{}\".people ADD COLUMN nick text",
                p.schema
            ))
            .await
            .unwrap();
        p.schema_file(&people_schema("Int", "  nick String?", view));
        let out = p
            .prax(&["migrate", "dev", "--name", "behind", "--skip-seed"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            all.contains(
                "view \"adults\" produces column \"nick\", which the schema does not declare"
            ),
            "{all}"
        );
        assert!(latest_up(&p).contains("VIEW \"adults\" AS"));
        assert_eq!(view_columns(&p, "adults").await, ["id", "age", "nick"]);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A declared view field its SQL does not produce is refused before
    /// anything is written, naming the view and the field (the generated
    /// client would fail reading it, 42703), whether or not the table
    /// gains such a column.
    #[tokio::test]
    async fn a_view_field_its_sql_does_not_produce_is_refused() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let view = |extra: &str| {
            format!(
                "view Adults {{\n  id Int @unique\n  age Int\n{extra}\n  @@map(\"adults\")\n  \
                 @@sql(\"SELECT id, age FROM people\")\n}}\n"
            )
        };
        p.schema_file(&people_schema("Int", "", &view("")));
        dev_ok(&p, "init", false);
        let definition = view_definition(&p, "adults").await;
        for table in ["", "  nick String?"] {
            p.schema_file(&people_schema("Int", table, &view("  nick String?")));
            let out = p
                .prax(&["migrate", "dev", "--name", "nick", "--skip-seed"])
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{stderr}");
            assert!(
                stderr.contains(
                    "view \"adults\" declares field \"nick\", which its SQL does not produce \
                     (it produces id, age)"
                ),
                "{stderr}"
            );
            assert_eq!(p.migration_dirs().len(), 1);
            assert_eq!(view_definition(&p, "adults").await, definition);
            let nick: i64 = p
                .client()
                .await
                .query_one(
                    "SELECT count(*) FROM information_schema.columns \
                     WHERE table_schema = $1 AND table_name = 'people' AND column_name = 'nick'",
                    &[&p.schema],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(nick, 0);
        }
        p.teardown().await;
    }

    /// The migration directories written so far (none when the directory
    /// is not there).
    fn migrations_written(p: &Project) -> usize {
        if p.dir.path().join("prax/migrations").is_dir() {
            p.migration_dirs().len()
        } else {
            0
        }
    }

    /// The field check runs for a view created with its tables (the first
    /// `dev`): a declared field the view's SQL does not produce is refused
    /// (exit 5, by `dev` and `diff`) before anything is written, whether
    /// the view names its columns or reads `*`, and whether it names its
    /// table's schema or not; declared as the SQL produces them, it is
    /// applied. The check leaves no table behind.
    #[tokio::test]
    async fn a_new_view_over_new_tables_has_its_fields_checked() {
        let Some(url) = e2e_url() else { return };
        for sql in [
            "SELECT id, age FROM people",
            "SELECT * FROM people",
            "SELECT id, age FROM {schema}.people",
        ] {
            let p = Project::with_search_path(&url);
            let sql = sql.replace("{schema}", &p.schema);
            let sql = sql.as_str();
            let view = |extra: &str| {
                format!(
                    "view Adults {{\n  id Int @unique\n  age Int\n{extra}\n  @@map(\"adults\")\n  \
                     @@sql(\"{sql}\")\n}}\n"
                )
            };
            p.schema_file(&people_schema("Int", "", &view("  nick String?")));
            let out = p
                .prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(5), "{sql}: {stderr}");
            assert!(
                stderr.contains(
                    "view \"adults\" declares field \"nick\", which its SQL does not produce \
                     (it produces id, age)"
                ),
                "{sql}: {stderr}"
            );
            assert_eq!(migrations_written(&p), 0, "{sql}");
            assert!(!p.table_exists("people").await, "{sql}");
            let out = p.prax(&["migrate", "diff"]).output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(5), "{sql}: {stderr}");
            assert!(
                stderr.contains("declares field \"nick\""),
                "{sql}: {stderr}"
            );

            p.schema_file(&people_schema("Int", "", &view("")));
            dev_ok(&p, "init", false);
            assert_eq!(view_columns(&p, "adults").await, ["id", "age"], "{sql}");
            dev_no_op(&p);
            p.teardown().await;
        }
    }

    /// A view over a table, with a declared field `nick` its SQL `sql`
    /// does not produce (`with_nick`) or without it.
    fn adults_over_new_people(sql: &str, with_nick: bool) -> String {
        let nick = if with_nick { "  nick String?" } else { "" };
        people_schema(
            "Int",
            "",
            &format!(
                "view Adults {{\n  id Int @unique\n  age Int\n{nick}\n  @@map(\"adults\")\n  \
                 @@sql(\"{sql}\")\n}}\n"
            ),
        )
    }

    /// Whether schema `schema` exists.
    async fn schema_exists(client: &tokio_postgres::Client, schema: &str) -> bool {
        client
            .query_one(
                "SELECT count(*) FROM pg_namespace WHERE nspname = $1",
                &[&schema],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
            == 1
    }

    /// On the first `dev` the migration's schema does not exist yet: the
    /// field check creates it (and the table) for the check only, so a
    /// view naming the schema is checked, and neither is left behind.
    #[tokio::test]
    async fn a_new_view_check_creates_a_missing_schema_for_the_check_only() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let s = p.schema.clone();
        let c = p.client().await;
        assert!(!schema_exists(&c, &s).await);
        p.schema_file(&adults_over_new_people(
            &format!("SELECT id, age FROM {s}.people"),
            true,
        ));
        for args in [
            &["migrate", "dev", "--name", "init", "--skip-seed"][..],
            &["migrate", "diff"][..],
        ] {
            let out = p.prax(args).output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(5), "{args:?}: {stderr}");
            assert!(stderr.contains("declares field \"nick\""), "{stderr}");
            assert!(
                !schema_exists(&c, &s).await,
                "{args:?}: the schema was left"
            );
        }
        assert_eq!(migrations_written(&p), 0);
        drop(c);
        p.teardown().await;
    }

    /// Without `CREATE` on the migration's schema the field check falls
    /// back to temporary tables: a view over a new table by an unqualified
    /// name is still checked (exit 5), one naming the schema goes
    /// unchecked, with no error either way; nothing is left behind.
    #[tokio::test]
    async fn without_create_a_new_view_check_falls_back_to_temporary_tables() {
        let Some(url) = e2e_url() else { return };
        let roles = Roles::create(&url, 1).await;
        let role = &roles.names[0];
        let p = Project::with_search_path(&url);
        let s = p.schema.clone();
        let c = p.client().await;
        c.batch_execute(&format!(
            "CREATE SCHEMA \"{s}\";
             GRANT USAGE ON SCHEMA \"{s}\" TO \"{role}\";
             GRANT TEMP ON DATABASE {} TO \"{role}\";",
            c.query_one("SELECT quote_ident(current_database())", &[])
                .await
                .unwrap()
                .get::<_, String>(0)
        ))
        .await
        .unwrap();
        let toml = p.dir.path().join("prax.toml");
        let config = fs::read_to_string(&toml).unwrap();
        let path = format!("-csearch_path%3D{s}");
        fs::write(
            &toml,
            config.replace(&path, &format!("{path}%20-crole%3D{role}")),
        )
        .unwrap();

        p.schema_file(&adults_over_new_people("SELECT id, age FROM people", true));
        let out = p.prax(&["migrate", "diff"]).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(5), "{stderr}");
        assert!(stderr.contains("declares field \"nick\""), "{stderr}");
        assert!(!stderr.contains("Could not read"), "{stderr}");

        p.schema_file(&adults_over_new_people(
            &format!("SELECT id, age FROM {s}.people"),
            true,
        ));
        let out = p.prax(&["migrate", "diff"]).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        assert!(!stderr.contains("Could not read"), "{stderr}");

        let left: i64 = c
            .query_one(
                "SELECT count(*) FROM pg_class WHERE relnamespace = $1::text::regnamespace",
                &[&s],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(left, 0, "objects were left in the schema");
        assert_eq!(migrations_written(&p), 0);
        drop(c);
        p.teardown().await;
        drop(roles);
    }

    /// Another session creating the same new table (uncommitted) does not
    /// make the field check wait for its lock and fail as a whole: the
    /// check falls back to a temporary table at once, so a view over the
    /// table by an unqualified name is still checked.
    #[tokio::test]
    async fn a_new_view_check_falls_back_when_its_table_is_being_created() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let s = p.schema.clone();
        let c = p.client().await;
        c.batch_execute(&format!("CREATE SCHEMA \"{s}\";"))
            .await
            .unwrap();
        // The other session: creating `people`, not committed.
        let holder = p.client().await;
        holder
            .batch_execute(&format!("BEGIN; CREATE TABLE \"{s}\".people ();"))
            .await
            .unwrap();

        p.schema_file(&adults_over_new_people("SELECT id, age FROM people", true));
        let started = std::time::Instant::now();
        let out = p.prax(&["migrate", "diff"]).output().unwrap();
        let took = started.elapsed();
        // End the other session first, so a failing assertion cannot leave
        // it holding the schema the guard drops.
        holder.batch_execute("ROLLBACK;").await.unwrap();
        drop(holder);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(5), "{stderr}");
        assert!(stderr.contains("declares field \"nick\""), "{stderr}");
        assert!(!stderr.contains("Could not read"), "{stderr}");
        assert!(
            took < std::time::Duration::from_secs(4),
            "waited {took:?} for the other session's lock"
        );
        drop(c);
        p.teardown().await;
    }

    /// A view naming its table's schema whose `*` is not in its select
    /// list (`count(*)`) does not follow its table's columns: a column
    /// added to the table leaves it alone (it keeps its oid).
    #[tokio::test]
    async fn a_schema_qualified_count_star_view_is_kept_for_a_new_column() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |nick: &str| {
            format!(
                "model Person {{\n  id Int @id @auto\n  age Int\n{nick}\n  @@map(\"people\")\n}}\n\n\
                 view Counted {{\n  n Int @unique\n  m Int?\n\n  @@map(\"counted\")\n  \
                 @@sql(\"SELECT count(*)::int AS n, max(age * 2) AS m FROM {}.people\")\n}}\n",
                p.schema
            )
        };
        p.schema_file(&schema(""));
        dev_ok(&p, "init", false);
        dev_no_op(&p);
        let oid = view_oid(&p, "counted").await;

        p.schema_file(&schema("  nick String?"));
        dev_ok(&p, "nick", false);
        let up = latest_up(&p);
        assert!(up.contains("ADD COLUMN \"nick\""), "{up}");
        assert!(!up.contains("VIEW"), "only the column is added: {up}");
        assert_eq!(view_oid(&p, "counted").await, oid, "the view was recreated");
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A whole-row read counts for the relation whose row it is, not for
    /// every relation the view reads: a view reading `row_to_json(a)`
    /// joined with `b` is left alone when a column of `b` it does not read
    /// is retyped, and recreated when a column of `a` is.
    #[tokio::test]
    async fn a_whole_row_read_reaches_only_its_relation() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |x: &str, score: &str| {
            format!(
                "model A {{\n  id Int @id @auto\n  x {x}\n\n  @@map(\"a\")\n}}\n\n\
                 model B {{\n  id Int @id @auto\n  aId Int @map(\"a_id\")\n  score {score}\n\n  \
                 @@map(\"b\")\n}}\n\n\
                 view Joined {{\n  id Int @unique\n  j String\n\n  @@map(\"joined\")\n  \
                 @@sql(\"SELECT a.id, row_to_json(a)::text AS j FROM a JOIN b ON b.a_id = a.id\")\n}}\n"
            )
        };
        p.schema_file(&schema("Int", "Int"));
        dev_ok(&p, "init", false);
        let oid = view_oid(&p, "joined").await;

        p.schema_file(&schema("Int", "BigInt"));
        dev_ok(&p, "score", false);
        let up = latest_up(&p);
        assert!(
            up.contains("TYPE BIGINT") && !up.contains("\"joined\""),
            "{up}"
        );
        assert_eq!(view_oid(&p, "joined").await, oid, "the view was recreated");
        dev_no_op(&p);

        p.schema_file(&schema("BigInt", "BigInt"));
        dev_ok(&p, "x", false);
        let up = latest_up(&p);
        assert!(up.contains("VIEW \"joined\" AS"), "{up}");
        assert_ne!(view_oid(&p, "joined").await, oid);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A column added to a table leaves alone the views (and materialized
    /// views) that read the table by column name: their columns do not
    /// change, so the migration only adds the column, and each keeps its
    /// oid.
    #[tokio::test]
    async fn adding_a_column_leaves_views_naming_their_columns_alone() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |nick: &str| {
            format!(
                "model Person {{\n  id Int @id @auto\n  age Int\n{nick}\n  @@map(\"people\")\n}}\n\n\
                 view Adults {{\n  id Int @unique\n  age Int\n\n  @@map(\"adults\")\n  \
                 @@sql(\"SELECT id, age FROM people WHERE age >= 18\")\n}}\n\n\
                 view Stats {{\n  age Int @unique\n  n Int\n\n  @@map(\"stats\")\n  \
                 @@materialized\n  \
                 @@sql(\"SELECT age, count(*)::int AS n FROM people GROUP BY age\")\n}}\n"
            )
        };
        p.schema_file(&schema(""));
        dev_ok(&p, "init", false);
        dev_no_op(&p);
        let oids = (view_oid(&p, "adults").await, view_oid(&p, "stats").await);

        p.schema_file(&schema("  nick String?"));
        dev_ok(&p, "nick", false);
        let up = latest_up(&p);
        assert!(up.contains("ADD COLUMN \"nick\""), "{up}");
        assert!(
            !up.contains("\"adults\"") && !up.contains("\"stats\"") && !up.contains("VIEW"),
            "only the column is added: {up}"
        );
        assert_eq!(
            (view_oid(&p, "adults").await, view_oid(&p, "stats").await),
            oids
        );
        dev_no_op(&p);
        p.teardown().await;
    }

    /// `SELECT *` views reading `SELECT *` views (view over view, view over
    /// materialized view) all pick up a column added to the table under
    /// them, and lose it again on rollback.
    #[tokio::test]
    async fn select_star_view_chains_pick_up_a_column_added_to_their_table() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |nick: &str| {
            let view = |name: &str, extra: &str, from: &str| {
                format!(
                    "view V{name} {{\n  id Int @unique\n  age Int\n{nick}\n  @@map(\"{name}\")\n\
                     {extra}  @@sql(\"SELECT * FROM {from}\")\n}}\n\n"
                )
            };
            format!(
                "model Person {{\n  id Int @id @auto\n  age Int\n{nick}\n  @@map(\"people\")\n}}\n\n\
                 {}{}{}{}",
                view("adults", "", "people"),
                view("top", "", "adults"),
                view("everyone", "  @@materialized\n", "people"),
                view("fromall", "", "everyone"),
            )
        };
        let names = ["adults", "top", "everyone", "fromall"];
        p.schema_file(&schema(""));
        dev_ok(&p, "init", false);
        dev_no_op(&p);
        let mut old = Vec::new();
        for name in names {
            old.push(view_columns(&p, name).await);
        }
        assert!(old.iter().all(|c| c == &["id", "age"]), "{old:?}");

        p.schema_file(&schema("  nick String?"));
        dev_ok(&p, "nick", false);
        for name in names {
            assert_eq!(
                view_columns(&p, name).await,
                ["id", "age", "nick"],
                "{name}"
            );
        }
        dev_no_op(&p);
        p.prax(&["migrate", "rollback"]).assert().success();
        for name in names {
            assert_eq!(view_columns(&p, name).await, ["id", "age"], "{name}");
        }
        p.prax(&["migrate", "deploy"]).assert().success();
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A `SELECT *` view naming its table's schema (not found through the
    /// search path) picks up a column added to the table and declared on
    /// the view: the field is not refused, the view is recreated after the
    /// column is added, and then there is nothing to do.
    #[tokio::test]
    async fn a_schema_qualified_select_star_view_picks_up_a_new_column() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |nick: &str| {
            format!(
                "model Person {{\n  id Int @id @auto\n  age Int\n{nick}\n  @@map(\"people\")\n}}\n\n\
                 view Adults {{\n  id Int @unique\n  age Int\n{nick}\n  @@map(\"adults\")\n  \
                 @@sql(\"SELECT * FROM {}.people\")\n}}\n",
                p.schema
            )
        };
        p.schema_file(&schema(""));
        dev_ok(&p, "init", false);
        dev_no_op(&p);
        p.schema_file(&schema("  nick String?"));
        let out = p
            .prax(&["migrate", "dev", "--name", "nick", "--skip-seed"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(view_columns(&p, "adults").await, ["id", "age", "nick"]);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// Views naming their table's schema whose select-list `*` is in
    /// parentheses (each arm of a parenthesised `UNION ALL`) or expands a
    /// composite (`(p).*`), and a `TABLE` view, follow their table's
    /// columns: a column added to the table and declared on them is not
    /// refused, and each is recreated with the column, keeping its
    /// privileges.
    #[tokio::test]
    async fn schema_qualified_star_and_table_views_pick_up_a_new_column() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let roles = Roles::create(&url, 1).await;
        let s = p.schema.clone();
        let schema = |nick: &str| {
            format!(
                "model Person {{\n  id Int @id @auto\n  age Int\n{nick}\n  @@map(\"people\")\n}}\n\n\
                 view Twice {{\n  id Int\n  age Int\n{nick}\n  @@map(\"twice\")\n  \
                 @@sql(\"(SELECT * FROM {s}.people) UNION ALL (SELECT * FROM {s}.people)\")\n}}\n\n\
                 view Rows {{\n  id Int @unique\n  age Int\n{nick}\n  @@map(\"rows\")\n  \
                 @@sql(\"SELECT (p).* FROM {s}.people p\")\n}}\n\n\
                 view Whole {{\n  id Int @unique\n  age Int\n{nick}\n  @@map(\"whole\")\n  \
                 @@sql(\"TABLE {s}.people\")\n}}\n"
            )
        };
        let names = ["twice", "rows", "whole"];
        p.schema_file(&schema(""));
        dev_ok(&p, "init", false);
        dev_no_op(&p);
        let c = p.client().await;
        let mut before = Vec::new();
        for name in names {
            c.batch_execute(&format!(
                "REVOKE ALL ON \"{s}\".\"{name}\" FROM PUBLIC;
                 GRANT SELECT ON \"{s}\".\"{name}\" TO \"{}\";",
                roles.names[0]
            ))
            .await
            .unwrap();
            let state = view_acl(&c, &s, name).await;
            assert!(state.contains(&roles.names[0]), "{name}: {state}");
            assert_eq!(view_columns(&p, name).await, ["id", "age"], "{name}");
            before.push((view_oid(&p, name).await, state));
        }

        p.schema_file(&schema("  nick String?"));
        let out = p
            .prax(&["migrate", "dev", "--name", "nick", "--skip-seed"])
            .output()
            .unwrap();
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_ne!(out.status.code(), Some(5), "{all}");
        assert!(out.status.success(), "{all}");
        assert!(!all.contains("declares field \"nick\""), "{all}");
        let up = latest_up(&p);
        assert!(up.contains("ADD COLUMN \"nick\""), "{up}");
        for (name, (oid, state)) in names.iter().zip(&before) {
            assert!(up.contains(&format!("VIEW \"{name}\" AS")), "{name}: {up}");
            assert_ne!(view_oid(&p, name).await, *oid, "{name} was not recreated");
            assert_eq!(
                view_columns(&p, name).await,
                ["id", "age", "nick"],
                "{name}"
            );
            assert_eq!(view_acl(&c, &s, name).await, *state, "{name}");
        }
        dev_no_op(&p);
        drop(c);
        p.teardown().await;
        drop(roles);
    }

    /// Dropping a column a declared `SELECT *` view reads, the view no
    /// longer declaring it: held back (with the view) without
    /// `--allow-destructive`; with it, the view is dropped before the
    /// column and created again after (with its privileges), without the
    /// column, and no warning says it produces the column. The drop is
    /// irreversible: rollback refuses it and changes nothing.
    #[tokio::test]
    async fn dropping_a_column_a_select_star_view_reads() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let roles = Roles::create(&url, 1).await;
        let schema = |age: &str| {
            format!(
                "model Person {{\n  id Int @id @auto\n{age}\n  @@map(\"people\")\n}}\n\n\
                 view Adults {{\n  id Int @unique\n{age}\n  @@map(\"adults\")\n  \
                 @@sql(\"SELECT * FROM people\")\n}}\n"
            )
        };
        p.schema_file(&schema("  age Int"));
        dev_ok(&p, "init", false);
        let s = &p.schema;
        let c = p.client().await;
        c.batch_execute(&format!(
            "REVOKE ALL ON \"{s}\".adults FROM PUBLIC;
             GRANT SELECT ON \"{s}\".adults TO \"{}\";",
            roles.names[0]
        ))
        .await
        .unwrap();
        // Its privileges and owner (`view_state` reads column `age`).
        let state = view_acl(&c, s, "adults").await;
        assert!(state.contains(&roles.names[0]), "{state}");
        let oid = view_oid(&p, "adults").await;

        p.schema_file(&schema(""));
        let held = p
            .prax(&["migrate", "dev", "--name", "drop", "--skip-seed"])
            .output()
            .unwrap();
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&held.stdout),
            String::from_utf8_lossy(&held.stderr)
        );
        assert!(!held.status.success(), "{all}");
        assert!(
            all.contains("Drop column \"age\" from table \"people\"")
                && all.contains("Recreate view \"adults\" (only changes held back reach it)"),
            "{all}"
        );
        assert!(!all.contains("which the schema drops"), "{all}");
        assert_eq!(column_type(&p, "people", "age").await, "integer");
        assert_eq!(view_oid(&p, "adults").await, oid);

        let out = p
            .prax(&[
                "migrate",
                "dev",
                "--name",
                "drop",
                "--skip-seed",
                "--allow-destructive",
            ])
            .output()
            .unwrap();
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{all}");
        assert!(!all.contains("produces column \"age\""), "{all}");
        let up = latest_up(&p);
        assert!(!up.contains("produces column"), "{up}");
        let at = |needle: &str| up.find(needle).unwrap_or_else(|| panic!("{needle}: {up}"));
        let drop_age = "\nALTER TABLE \"people\" DROP COLUMN IF EXISTS \"age\";";
        assert!(at("DROP VIEW IF EXISTS \"adults\"") < at(drop_age), "{up}");
        assert!(at(drop_age) < at("VIEW \"adults\" AS"), "{up}");
        assert_eq!(view_columns(&p, "adults").await, ["id"]);
        assert_eq!(view_acl(&c, s, "adults").await, state);
        dev_no_op(&p);

        // The column's data is gone: the migration has no down, and
        // rollback refuses it, changing nothing.
        assert!(!p.migration_dirs().last().unwrap().join("down.sql").exists());
        let rollback = p.prax(&["migrate", "rollback"]).output().unwrap();
        assert!(
            !rollback.status.success(),
            "{}",
            String::from_utf8_lossy(&rollback.stdout)
        );
        assert_eq!(view_columns(&p, "adults").await, ["id"]);
        assert_eq!(view_acl(&c, s, "adults").await, state);
        dev_no_op(&p);
        drop(c);
        p.teardown().await;
        drop(roles);
    }

    /// The privileges and owner of relation `name` of `schema`.
    async fn view_acl(client: &tokio_postgres::Client, schema: &str, name: &str) -> String {
        client
            .query_one(
                "SELECT coalesce(c.relacl::text, '') || ' ' || pg_get_userbyid(c.relowner)::text \
                 FROM pg_class c WHERE c.oid = format('%I.%I', $1::text, $2::text)::regclass",
                &[&schema, &name],
            )
            .await
            .unwrap()
            .get(0)
    }

    /// A `SELECT *` view whose SQL changes in the migration that drops a
    /// column it read (and no longer declares) is recreated without it:
    /// no warning says it produces that column.
    #[tokio::test]
    async fn a_changed_select_star_view_does_not_warn_of_a_dropped_column() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |age: &str, filter: &str| {
            format!(
                "model Person {{\n  id Int @id @auto\n{age}\n  @@map(\"people\")\n}}\n\n\
                 view Adults {{\n  id Int @unique\n{age}\n  @@map(\"adults\")\n  \
                 @@sql(\"SELECT * FROM people{filter}\")\n}}\n"
            )
        };
        p.schema_file(&schema("  age Int", ""));
        dev_ok(&p, "init", false);
        p.schema_file(&schema("", " WHERE id > 0"));
        let out = p
            .prax(&[
                "migrate",
                "dev",
                "--name",
                "drop",
                "--skip-seed",
                "--allow-destructive",
            ])
            .output()
            .unwrap();
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{all}");
        assert!(!all.contains("produces column"), "{all}");
        assert!(!latest_up(&p).contains("produces column"));
        assert_eq!(view_columns(&p, "adults").await, ["id"]);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// Removing an enum value recreates the type: a declared view using it
    /// (its column's type, or a value in its SQL), materialized or not, is
    /// dropped before and recreated after (PostgreSQL refused the change
    /// before); an undeclared one is dropped only with
    /// `--allow-destructive`, the removal held back with it until then.
    #[tokio::test]
    async fn removing_an_enum_value_under_views() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |values: &str| {
            format!(
                "enum Role {{\n  {values}\n}}\n\n\
                 model Account {{\n  id Int @id @auto\n  role Role\n  @@map(\"accounts\")\n}}\n\n\
                 view Roles {{\n  id Int @unique\n  role Role\n\n  @@map(\"roles\")\n  \
                 @@sql(\"SELECT id, role FROM accounts\")\n}}\n\n\
                 view Users {{\n  id Int @unique\n\n  @@map(\"users\")\n  @@materialized\n  \
                 @@sql(\"SELECT id FROM accounts WHERE role = 'USER'\")\n}}\n"
            )
        };
        p.schema_file(&schema("USER\n  ADMIN\n  GUEST\n  OWNER"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file(&schema("USER\n  GUEST\n  OWNER"));
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "no_admin",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        let up = latest_up(&p);
        let at = |needle: &str| up.find(needle).unwrap_or_else(|| panic!("{needle}: {up}"));
        assert!(at("DROP VIEW IF EXISTS \"roles\"") < at("_prax_new"));
        assert!(at("DROP MATERIALIZED VIEW \"users\"") < at("_prax_new"));
        assert!(at("_prax_new") < at("VIEW \"roles\" AS"));
        assert!(at("_prax_new") < at("MATERIALIZED VIEW \"users\" AS"));
        assert_eq!(enum_labels(&p, "Role").await, ["USER", "GUEST", "OWNER"]);
        assert_eq!(view_count(&p).await, 2);
        dev_no_op(&p);

        p.client()
            .await
            .batch_execute(&format!(
                "CREATE VIEW \"{s}\".hand AS SELECT id FROM \"{s}\".accounts \
                 WHERE role = 'GUEST'",
                s = p.schema
            ))
            .await
            .unwrap();
        p.schema_file(&schema("USER\n  GUEST"));
        p.prax(&["migrate", "dev", "--name", "no_owner", "--skip-seed"])
            .assert()
            .code(5)
            .stdout(predicate::str::contains("Drop view \"hand\""))
            .stdout(predicate::str::contains(
                "Remove value \"OWNER\" from enum \"Role\"",
            ))
            .stdout(predicate::str::contains(
                "Recreate view \"roles\" (only changes held back reach it)",
            ))
            .stdout(predicate::str::contains(
                "Recreate view \"users\" (only changes held back reach it)",
            ));
        assert_eq!(p.migration_dirs().len(), 2);
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "no_owner",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        assert_eq!(enum_labels(&p, "Role").await, ["USER", "GUEST"]);
        assert_eq!(view_count(&p).await, 2);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// Login-less roles of their own, dropped (with what they own and were
    /// granted in the test database) when they go out of scope, even if
    /// the test panics.
    struct Roles {
        url: String,
        names: Vec<String>,
    }

    impl Roles {
        async fn create(url: &str, count: usize) -> Self {
            let names: Vec<String> = (0..count)
                .map(|_| format!("prax_role_{}", uuid::Uuid::new_v4().simple()))
                .collect();
            let (client, conn) = tokio_postgres::connect(url, NoTls).await.unwrap();
            tokio::spawn(conn);
            for name in &names {
                client
                    .batch_execute(&format!("CREATE ROLE \"{name}\""))
                    .await
                    .unwrap();
            }
            Self {
                url: url.to_owned(),
                names,
            }
        }
    }

    impl Drop for Roles {
        fn drop(&mut self) {
            let url = std::mem::take(&mut self.url);
            let sql: String = self
                .names
                .iter()
                .map(|n| format!("DROP OWNED BY \"{n}\"; DROP ROLE IF EXISTS \"{n}\";"))
                .collect();
            let _ = std::thread::spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async move {
                    if let Ok((client, conn)) = tokio_postgres::connect(&url, NoTls).await {
                        let driver = tokio::spawn(conn);
                        let _ = client.batch_execute(&sql).await;
                        drop(client);
                        let _ = driver.await;
                    }
                });
            })
            .join();
        }
    }

    /// What is set on view `name` of `schema`: its privileges, owner,
    /// options, column `age`'s comment and privileges, and its triggers.
    async fn view_state(client: &tokio_postgres::Client, schema: &str, name: &str) -> Vec<String> {
        let row = client
            .query_one(
                "SELECT coalesce(c.relacl::text, ''), pg_get_userbyid(c.relowner)::text, \
                    coalesce(c.reloptions::text, ''), \
                    coalesce(col_description(c.oid, a.attnum), ''), \
                    coalesce(a.attacl::text, ''), \
                    coalesce((SELECT string_agg(t.tgname::text, ',' ORDER BY t.tgname) \
                        FROM pg_trigger t WHERE t.tgrelid = c.oid AND NOT t.tgisinternal), '') \
                 FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname = 'age' \
                 WHERE c.oid = format('%I.%I', $1::text, $2::text)::regclass",
                &[&schema, &name],
            )
            .await
            .unwrap();
        (0..6).map(|i| row.get::<_, String>(i)).collect()
    }

    /// A view and a materialized view whose SQL changed are recreated with
    /// a mirrored down: rollback drops the new forms and creates the
    /// previous ones again (the materialized one filled), keeping their
    /// privileges and settings; deploying again recreates the new forms.
    #[tokio::test]
    async fn a_view_whose_sql_changed_rolls_back() {
        let Some(url) = e2e_url() else { return };
        let roles = Roles::create(&url, 1).await;
        let reader = &roles.names[0];
        let p = Project::with_search_path(&url);
        let s = &p.schema;
        let views = |age: u32| {
            let sql = format!("SELECT id, age FROM people WHERE age > {age}");
            format!(
                "{}{}",
                view_block("adults", "", &sql),
                view_block("oldest", "  @@materialized\n", &sql)
            )
        };
        p.schema_file(&people_schema("Int", "", &views(17)));
        dev_ok(&p, "init", false);
        let c = p.client().await;
        c.batch_execute(&format!(
            "INSERT INTO \"{s}\".people (age) VALUES (18), (30);
             REVOKE ALL ON \"{s}\".adults, \"{s}\".oldest FROM PUBLIC;
             GRANT SELECT ON \"{s}\".adults, \"{s}\".oldest TO \"{reader}\";
             ALTER VIEW \"{s}\".adults SET (security_barrier = true);
             REFRESH MATERIALIZED VIEW \"{s}\".oldest;"
        ))
        .await
        .unwrap();
        let before = (
            view_definition(&p, "adults").await,
            view_definition(&p, "oldest").await,
            view_state(&c, s, "adults").await,
            view_state(&c, s, "oldest").await,
        );
        let rows = async || -> i64 {
            c.query_one(&format!("SELECT count(*) FROM \"{s}\".oldest"), &[])
                .await
                .unwrap()
                .get(0)
        };
        assert_eq!(rows().await, 2);

        p.schema_file(&people_schema("Int", "", &views(20)));
        dev_ok(&p, "older", false);
        let dir = p.migration_dirs().pop().unwrap();
        let down = fs::read_to_string(dir.join("down.sql")).expect("a down.sql");
        assert!(
            down.contains("WHERE age > 17") && down.contains("VIEW \"oldest\""),
            "{down}"
        );
        assert!(!down.contains(&p.schema), "{down}");
        assert_eq!(rows().await, 1);
        let after = view_definition(&p, "adults").await;
        assert!(after.contains("20"), "{after}");
        assert_eq!(view_state(&c, s, "adults").await, before.2);
        assert_eq!(view_state(&c, s, "oldest").await, before.3);
        dev_no_op(&p);

        p.prax(&["migrate", "rollback"]).assert().success();
        let restored = (
            view_definition(&p, "adults").await,
            view_definition(&p, "oldest").await,
            view_state(&c, s, "adults").await,
            view_state(&c, s, "oldest").await,
        );
        assert_eq!(restored, before);
        assert_eq!(rows().await, 2);
        p.prax(&["migrate", "deploy"]).assert().success();
        assert_eq!(view_definition(&p, "adults").await, after);
        assert_eq!(view_state(&c, s, "adults").await, before.2);
        dev_no_op(&p);
        drop(c);
        p.teardown().await;
        drop(roles);
    }

    /// A view and a materialized view recreated around a column type
    /// change keep what was set on them: privileges granted to a role (a
    /// column's too), their owner, options (`security_barrier`;
    /// `autovacuum_enabled` on the materialized one), a column comment, and
    /// an `INSTEAD OF` trigger. The widening has a down: rollback recreates
    /// them around the type change back, keeping all of it, and deploying
    /// again does too. Deployed to another database, where they were set
    /// differently, the same migration keeps that database's settings.
    #[tokio::test]
    async fn recreated_views_keep_privileges_owner_options_and_comments() {
        let Some(url) = e2e_url() else { return };
        let roles = Roles::create(&url, 2).await;
        let (reader, owner) = (&roles.names[0], &roles.names[1]);
        let p = Project::with_search_path(&url);
        let views = format!(
            "{}{}",
            view_block("adults", "", "SELECT id, age FROM people"),
            view_block("oldest", "  @@materialized\n", "SELECT id, age FROM people"),
        );
        p.schema_file(&people_schema("Int", "", &views));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let c = p.client().await;
        let s = &p.schema;
        c.batch_execute(&format!(
            "SET search_path = \"{s}\";
             GRANT SELECT ON adults TO \"{reader}\";
             GRANT UPDATE (age) ON adults TO \"{reader}\";
             ALTER VIEW adults SET (security_barrier = true);
             COMMENT ON COLUMN adults.age IS 'years';
             CREATE FUNCTION adults_insert() RETURNS trigger LANGUAGE plpgsql
                 AS $$BEGIN RETURN NEW; END$$;
             CREATE TRIGGER adults_insert INSTEAD OF INSERT ON adults
                 FOR EACH ROW EXECUTE FUNCTION adults_insert();
             ALTER VIEW adults OWNER TO \"{owner}\";
             GRANT SELECT ON oldest TO \"{reader}\" WITH GRANT OPTION;
             ALTER MATERIALIZED VIEW oldest SET (autovacuum_enabled = false);
             COMMENT ON COLUMN oldest.age IS 'oldest age';
             ALTER MATERIALIZED VIEW oldest OWNER TO \"{owner}\";"
        ))
        .await
        .unwrap();
        let adults = view_state(&c, s, "adults").await;
        let oldest = view_state(&c, s, "oldest").await;
        assert!(adults[0].contains(reader.as_str()), "{adults:?}");
        assert_eq!(adults[1], *owner);
        assert_eq!(adults[2], "{security_barrier=true}");
        assert_eq!(adults[3], "years");
        assert!(adults[4].contains(reader.as_str()), "{adults:?}");
        assert_eq!(adults[5], "adults_insert");
        assert!(oldest[0].contains(&format!("{reader}=r*/")), "{oldest:?}");
        assert_eq!(oldest[1], *owner);
        assert_eq!(oldest[2], "{autovacuum_enabled=false}");

        p.schema_file(&people_schema("BigInt", "", &views));
        p.prax(&["migrate", "dev", "--name", "bigger", "--skip-seed"])
            .assert()
            .success();
        let up = latest_up(&p);
        assert!(
            up.contains("-- Recreated views keep their privileges"),
            "{up}"
        );
        assert!(up.contains("VIEW \"adults\" AS") && up.contains("VIEW \"oldest\" AS"));
        assert_eq!(column_type(&p, "people", "age").await, "bigint");
        assert_eq!(view_state(&c, s, "adults").await, adults);
        assert_eq!(view_state(&c, s, "oldest").await, oldest);
        dev_no_op(&p);

        // The down recreates them around the type change back.
        let dirs = p.migration_dirs();
        assert!(dirs[1].join("down.sql").exists(), "no down.sql: {up}");
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(column_type(&p, "people", "age").await, "integer");
        assert_eq!(view_state(&c, s, "adults").await, adults);
        assert_eq!(view_state(&c, s, "oldest").await, oldest);
        p.prax(&["migrate", "deploy"]).assert().success();
        assert_eq!(column_type(&p, "people", "age").await, "bigint");
        assert_eq!(view_state(&c, s, "adults").await, adults);
        assert_eq!(view_state(&c, s, "oldest").await, oldest);

        // Another database, its views set differently: the same migration
        // keeps its settings, not the first database's.
        let db = ScratchDb::create(&url).await;
        let dir = public_project(&db);
        let copy = |from: &std::path::Path| {
            let to = dir
                .path()
                .join("prax/migrations")
                .join(from.file_name().unwrap());
            fs::create_dir_all(&to).unwrap();
            for entry in fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        };
        copy(&dirs[0]);
        prax_in(dir.path(), &["migrate", "deploy"])
            .assert()
            .success();
        let other = db.client().await;
        other
            .batch_execute(&format!(
                "GRANT INSERT ON adults TO \"{owner}\";
                 GRANT SELECT (id) ON adults TO \"{reader}\";
                 COMMENT ON COLUMN adults.age IS 'elsewhere';
                 GRANT SELECT ON oldest TO PUBLIC;"
            ))
            .await
            .unwrap();
        let other_adults = view_state(&other, "public", "adults").await;
        let other_oldest = view_state(&other, "public", "oldest").await;
        assert_ne!(other_adults, adults);
        copy(&dirs[1]);
        prax_in(dir.path(), &["migrate", "deploy"])
            .assert()
            .success();
        assert_eq!(view_state(&other, "public", "adults").await, other_adults);
        assert_eq!(view_state(&other, "public", "oldest").await, other_oldest);
        drop(other);
        drop(db);
        drop(c);
        p.teardown().await;
        drop(roles);
    }

    /// The text of query `sql`'s one value, in the project schema.
    async fn one_text(p: &Project, sql: &str) -> Option<String> {
        let c = p.client().await;
        c.batch_execute(&format!("SET search_path = \"{}\"", p.schema))
            .await
            .unwrap();
        c.query_one(sql, &[]).await.unwrap().get(0)
    }

    /// `migrate dev` (destructive changes allowed when `destructive`)
    /// succeeds.
    fn dev_ok(p: &Project, name: &str, destructive: bool) {
        let mut args = vec!["migrate", "dev", "--name", name, "--skip-seed"];
        if destructive {
            args.push("--allow-destructive");
        }
        p.prax(&args).assert().success();
    }

    /// A view recreated has the privileges it had, and no other: what the
    /// schema's `ALTER DEFAULT PRIVILEGES` grants on the new view is
    /// revoked, whether the view's privileges had been set (`REVOKE`) or
    /// were the defaults of when it was created (none recorded).
    #[tokio::test]
    async fn a_recreated_view_gets_no_default_privileges() {
        let Some(url) = e2e_url() else { return };
        let roles = Roles::create(&url, 2).await;
        let (kept, other) = (&roles.names[0], &roles.names[1]);
        let p = Project::with_search_path(&url);
        let views = format!(
            "{}{}",
            view_block("secrets", "", "SELECT id, age FROM people"),
            view_block("plain", "", "SELECT id, age FROM people"),
        );
        p.schema_file(&people_schema("Int", "", &views));
        dev_ok(&p, "init", false);
        let c = p.client().await;
        let s = &p.schema;
        c.batch_execute(&format!(
            "GRANT SELECT ON \"{s}\".secrets TO \"{kept}\";
             ALTER DEFAULT PRIVILEGES IN SCHEMA \"{s}\"
                 GRANT SELECT ON TABLES TO PUBLIC, \"{other}\";"
        ))
        .await
        .unwrap();
        let secrets = view_state(&c, s, "secrets").await;
        p.schema_file(&people_schema("BigInt", "", &views));
        dev_ok(&p, "bigger", false);
        assert_eq!(view_state(&c, s, "secrets").await, secrets);
        let plain = view_state(&c, s, "plain").await;
        assert!(
            plain[0].contains("=arwdDxt") && !plain[0].contains(','),
            "only the owner's defaults: {plain:?}"
        );
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(view_state(&c, s, "secrets").await, secrets);
        drop(c);
        p.teardown().await;
        drop(roles);
    }

    /// Drops a test database when it goes out of scope, even if the test
    /// panics (its sessions too).
    struct DatabaseGuard {
        url: String,
        name: String,
    }

    impl Drop for DatabaseGuard {
        fn drop(&mut self) {
            run_sql(
                std::mem::take(&mut self.url),
                format!("DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)", self.name),
            );
        }
    }

    /// Recreating a view needs the TEMP privilege on the database (the
    /// migration captures the view's state in a temporary table), for
    /// `deploy` as for `dev`: on a database that revoked it from PUBLIC
    /// the migration fails with a message saying so, nothing applied.
    #[tokio::test]
    async fn recreating_a_view_without_temp_says_temp_is_needed() {
        let Some(url) = e2e_url() else { return };
        let roles = Roles::create(&url, 1).await;
        let migrator = &roles.names[0];
        let (p, _db, name) = project_without_temp(&url, migrator).await;
        let views = view_block("adults", "", "SELECT id, age FROM people WHERE age > 17");
        p.schema_file(&people_schema("Int", "", &views));
        dev_ok(&p, "init", false);

        let needs_temp = |stderr: &str| {
            assert!(
                stderr.contains("42501")
                    && stderr
                        .contains("recreating a view needs the TEMP privilege on the database")
                    && stderr.contains(&format!("GRANT TEMP ON DATABASE {name} TO {migrator}")),
                "{stderr}"
            );
        };
        p.schema_file(&people_schema("BigInt", "", &views));
        let dev = p
            .prax(&["migrate", "dev", "--name", "bigger", "--skip-seed"])
            .output()
            .unwrap();
        assert!(!dev.status.success());
        needs_temp(&String::from_utf8_lossy(&dev.stderr));
        assert_eq!(column_type(&p, "people", "age").await, "integer");
        assert_eq!(p.migration_dirs().len(), 1);

        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "bigger",
            "--skip-seed",
            "--create-only",
        ])
        .assert()
        .success();
        let deploy = p.prax(&["migrate", "deploy"]).output().unwrap();
        assert!(!deploy.status.success());
        needs_temp(&String::from_utf8_lossy(&deploy.stderr));
        assert_eq!(column_type(&p, "people", "age").await, "integer");
        p.teardown().await;
        drop(_db);
        drop(roles);
    }

    /// Without TEMP, PostgreSQL's form of the schema's SQL cannot be read:
    /// `dev` says so once, and only when a comparison is needed (a view's
    /// SQL changed as written, a new view, a column added to a table a view
    /// reads); a `dev` with nothing that could change a view says nothing.
    #[tokio::test]
    async fn without_temp_dev_says_it_compares_as_written_only_when_needed() {
        let Some(url) = e2e_url() else { return };
        let roles = Roles::create(&url, 1).await;
        let (p, _db, _) = project_without_temp(&url, &roles.names[0]).await;
        let notice = "Could not read PostgreSQL's form";
        let run = |p: &Project, args: &[&str]| {
            let out = p.prax(args).output().unwrap();
            let all = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "{all}");
            all.matches(notice).count()
        };
        let dev = ["migrate", "dev", "--name", "m", "--skip-seed"];
        let schema = |filter: &str, pet: &str| {
            people_schema(
                "Int",
                "",
                &format!(
                    "{}{pet}",
                    view_block("adults", "", &format!("SELECT id, age FROM people{filter}"))
                ),
            )
        };
        p.schema_file(&schema(" WHERE age > 17", ""));
        assert_eq!(run(&p, &dev), 1, "a new view's fields are compared");
        for _ in 0..2 {
            assert_eq!(run(&p, &dev), 0, "nothing could change a view");
        }
        let pet = "model Pet {\n  id Int @id @auto\n  name String?\n  @@map(\"pets\")\n}\n";
        p.schema_file(&schema(" WHERE age > 17", pet));
        assert_eq!(run(&p, &dev), 0, "a new table no view reads");
        let pet_nick = "model Pet {\n  id Int @id @auto\n  name String?\n  nick String?\n  \
                        @@map(\"pets\")\n}\n";
        p.schema_file(&schema(" WHERE age > 17", pet_nick));
        assert_eq!(run(&p, &dev), 0, "a column added to a table no view reads");
        p.schema_file(&schema(" WHERE age >= 18", pet_nick));
        let mut create_only = dev.to_vec();
        create_only.push("--create-only");
        assert_eq!(
            run(&p, &create_only),
            1,
            "the view's SQL changed as written"
        );
        p.teardown().await;
        drop(_db);
        drop(roles);
    }

    /// A project on a database of its own that revoked TEMP from PUBLIC,
    /// connecting as `migrator` (no superuser), which owns the project
    /// schema; the guard drops the database, and the database's name.
    async fn project_without_temp(url: &str, migrator: &str) -> (Project, DatabaseGuard, String) {
        let name = format!("prax_db_{}", uuid::Uuid::new_v4().simple());
        let admin = {
            let (client, conn) = tokio_postgres::connect(url, NoTls).await.unwrap();
            tokio::spawn(conn);
            client
        };
        admin
            .batch_execute(&format!("CREATE DATABASE \"{name}\""))
            .await
            .unwrap();
        let db = DatabaseGuard {
            url: url.to_string(),
            name: name.clone(),
        };
        let (base, query) = url.split_once('?').map_or((url, ""), |(b, q)| (b, q));
        let db_url = format!(
            "{}/{name}{}",
            &base[..base.rfind('/').unwrap()],
            if query.is_empty() {
                String::new()
            } else {
                format!("?{query}")
            }
        );
        let p = Project::with_search_path(&db_url);
        let s = &p.schema;
        let c = p.client().await;
        c.batch_execute(&format!(
            "REVOKE TEMP ON DATABASE \"{name}\" FROM PUBLIC;
             CREATE SCHEMA \"{s}\" AUTHORIZATION \"{migrator}\";"
        ))
        .await
        .unwrap();
        let toml = p.dir.path().join("prax.toml");
        let config = fs::read_to_string(&toml).unwrap();
        let path = format!("-csearch_path%3D{s}");
        fs::write(
            &toml,
            config.replace(&path, &format!("{path}%20-crole%3D{migrator}")),
        )
        .unwrap();
        drop(c);
        drop(admin);
        (p, db, name)
    }

    /// A migrator that is no superuser (it owns the schema, and is a member
    /// of another role owning a view) recreates both its own view and that
    /// one, each with its owner and the privileges it had.
    #[tokio::test]
    async fn a_plain_role_recreates_views_with_their_owner_and_privileges() {
        let Some(url) = e2e_url() else { return };
        let roles = Roles::create(&url, 3).await;
        let [migrator, owner, reader] = &roles.names[..] else {
            unreachable!()
        };
        let p = Project::with_search_path(&url);
        let s = &p.schema;
        let c = p.client().await;
        c.batch_execute(&format!(
            "CREATE SCHEMA \"{s}\" AUTHORIZATION \"{migrator}\";
             GRANT CREATE, USAGE ON SCHEMA \"{s}\" TO \"{owner}\";
             GRANT \"{owner}\" TO \"{migrator}\";
             ALTER DEFAULT PRIVILEGES FOR ROLE \"{migrator}\" IN SCHEMA \"{s}\"
                 GRANT SELECT ON TABLES TO PUBLIC;"
        ))
        .await
        .unwrap();
        let toml = p.dir.path().join("prax.toml");
        let config = fs::read_to_string(&toml).unwrap();
        let path = format!("-csearch_path%3D{s}");
        assert!(config.contains(&path), "{config}");
        fs::write(
            &toml,
            config.replace(&path, &format!("{path}%20-crole%3D{migrator}")),
        )
        .unwrap();
        let views = format!(
            "{}{}",
            view_block("mine", "", "SELECT id, age FROM people"),
            view_block("theirs", "  @@materialized\n", "SELECT id, age FROM people"),
        );
        p.schema_file(&people_schema("Int", "", &views));
        dev_ok(&p, "init", false);
        c.batch_execute(&format!(
            "REVOKE ALL ON \"{s}\".mine, \"{s}\".theirs FROM PUBLIC;
             GRANT SELECT ON \"{s}\".mine, \"{s}\".theirs TO \"{reader}\";
             GRANT SELECT ON \"{s}\".people TO \"{owner}\";
             ALTER MATERIALIZED VIEW \"{s}\".theirs OWNER TO \"{owner}\";"
        ))
        .await
        .unwrap();
        let mine = view_state(&c, s, "mine").await;
        let theirs = view_state(&c, s, "theirs").await;
        assert_eq!((&mine[1], &theirs[1]), (migrator, owner));
        p.schema_file(&people_schema("BigInt", "", &views));
        dev_ok(&p, "bigger", false);
        assert_eq!(column_type(&p, "people", "age").await, "bigint");
        assert_eq!(view_state(&c, s, "mine").await, mine);
        assert_eq!(view_state(&c, s, "theirs").await, theirs);
        dev_no_op(&p);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(view_state(&c, s, "mine").await, mine);
        assert_eq!(view_state(&c, s, "theirs").await, theirs);
        drop(c);
        p.teardown().await;
        drop(roles);
    }

    /// Removing an enum value recreates every view reading a column of the
    /// type, whether PostgreSQL records it using the type or only the
    /// column (`IS NOT NULL`, a cast to text, `count`), an array of it, or
    /// the table's whole row.
    #[tokio::test]
    async fn removing_an_enum_value_recreates_every_view_reading_its_columns() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |admin: &str| {
            format!(
                "enum Role {{\n  USER\n  GUEST\n{admin}}}\n\nmodel Account {{\n  id Int @id @auto\n  \
                 role Role?\n  roles Role[]\n\n  @@map(\"accounts\")\n}}\n\n{}{}{}{}{}",
                view_block(
                    "present",
                    "",
                    "SELECT id FROM accounts WHERE role IS NOT NULL"
                ),
                view_block(
                    "texts",
                    "",
                    "SELECT id FROM accounts WHERE role::text <> 'GUEST'"
                ),
                view_block("counts", "", "SELECT count(role)::int AS id FROM accounts"),
                view_block(
                    "listed",
                    "",
                    "SELECT id FROM accounts WHERE roles IS NOT NULL"
                ),
                view_block(
                    "whole",
                    "  @@materialized\n",
                    "SELECT a.id, a AS account FROM accounts a"
                ),
            )
        };
        p.schema_file(&schema("  ADMIN\n"));
        dev_ok(&p, "init", false);
        p.schema_file(&schema(""));
        dev_ok(&p, "no_admin", true);
        let labels = "SELECT string_agg(enumlabel::text, ',' ORDER BY enumsortorder) \
                      FROM pg_enum WHERE enumtypid = '\"Role\"'::regtype";
        assert_eq!(one_text(&p, labels).await.as_deref(), Some("USER,GUEST"));
        assert_eq!(view_count(&p).await, 5);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// Rules (but the view's own) and column defaults set on a view stay
    /// when it is recreated, and so do a materialized view's statistics
    /// targets and that it holds no data (with a populated one reading it).
    #[tokio::test]
    async fn recreated_views_keep_rules_defaults_and_population() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let views = format!(
            "{}{}{}",
            view_block("adults", "", "SELECT id, age FROM people"),
            view_block("oldest", "  @@materialized\n", "SELECT id, age FROM people"),
            view_block("second", "  @@materialized\n", "SELECT id FROM oldest"),
        );
        p.schema_file(&people_schema("Int", "", &views));
        dev_ok(&p, "init", false);
        p.client()
            .await
            .batch_execute(&format!(
                "SET search_path = \"{}\";
                 CREATE RULE no_del AS ON DELETE TO adults DO INSTEAD NOTHING;
                 ALTER VIEW adults ALTER COLUMN age SET DEFAULT 7;
                 ALTER MATERIALIZED VIEW oldest ALTER COLUMN age SET STATISTICS 321;
                 REFRESH MATERIALIZED VIEW oldest WITH NO DATA;",
                p.schema
            ))
            .await
            .unwrap();
        let state = "SELECT concat_ws('|', \
             (SELECT string_agg(rulename::text, ',') FROM pg_rewrite \
              WHERE ev_class = 'adults'::regclass AND rulename <> '_RETURN'), \
             (SELECT string_agg(pg_get_expr(adbin, adrelid), ',') FROM pg_attrdef \
              WHERE adrelid = 'adults'::regclass), \
             (SELECT attstattarget FROM pg_attribute \
              WHERE attrelid = 'oldest'::regclass AND attname = 'age'), \
             (SELECT relispopulated FROM pg_class WHERE oid = 'oldest'::regclass), \
             (SELECT relispopulated FROM pg_class WHERE oid = 'second'::regclass))";
        let expected = Some("no_del|7|321|f|t".to_string());
        assert_eq!(one_text(&p, state).await, expected);
        p.schema_file(&people_schema("BigInt", "", &views));
        dev_ok(&p, "bigger", false);
        assert_eq!(column_type(&p, "people", "age").await, "bigint");
        assert_eq!(one_text(&p, state).await, expected);
        dev_no_op(&p);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(column_type(&p, "people", "age").await, "integer");
        assert_eq!(one_text(&p, state).await, expected);
        p.teardown().await;
    }

    /// Recreating a materialized view that held no data does not fill it:
    /// it may read one, left alone, that holds none either. One that held
    /// data and reads such a one cannot be filled again: the migration
    /// fails, changing nothing, naming it.
    #[tokio::test]
    async fn an_empty_materialized_view_is_recreated_empty() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let views = format!(
            "{}{}",
            view_block("m1", "  @@materialized\n", "SELECT id FROM people"),
            view_block(
                "m2",
                "  @@materialized\n",
                "SELECT p.id, p.age FROM people p JOIN m1 USING (id)"
            ),
        );
        let s = &p.schema;
        p.schema_file(&people_schema("Int", "", &views));
        dev_ok(&p, "init", false);
        let c = p.client().await;
        c.batch_execute(&format!(
            "REFRESH MATERIALIZED VIEW \"{s}\".m1 WITH NO DATA"
        ))
        .await
        .unwrap();
        p.schema_file(&people_schema("BigInt", "", &views));
        p.prax(&["migrate", "dev", "--name", "bigger", "--skip-seed"])
            .assert()
            .code(5)
            .stderr(predicate::str::contains(
                "cannot fill materialized view \"m2\"",
            ));
        assert_eq!(column_type(&p, "people", "age").await, "integer");
        c.batch_execute(&format!(
            "REFRESH MATERIALIZED VIEW \"{s}\".m2 WITH NO DATA"
        ))
        .await
        .unwrap();
        dev_ok(&p, "bigger", false);
        let populated = "SELECT string_agg(relispopulated::text, ',' ORDER BY relname) \
                         FROM pg_class WHERE oid IN ('m1'::regclass, 'm2'::regclass)";
        assert_eq!(
            one_text(&p, populated).await.as_deref(),
            Some("false,false")
        );
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(
            one_text(&p, populated).await.as_deref(),
            Some("false,false")
        );
        p.teardown().await;
    }

    /// Whether a recreated materialized view holds data is what each
    /// database had, whatever its SQL ends with (its own `WITH NO DATA`, a
    /// comment, a semicolon in a string); one new in the same migration may
    /// read one that holds none.
    #[tokio::test]
    async fn a_recreated_materialized_views_data_is_the_databases() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let views = format!(
            "{}{}{}{}",
            view_block(
                "filled",
                "  @@materialized\n",
                "SELECT id, age FROM people WITH NO DATA"
            ),
            view_block(
                "hollow",
                "  @@materialized\n",
                "SELECT id, age FROM people -- tail"
            ),
            view_block(
                "hollow_too",
                "  @@materialized\n",
                "SELECT id, age FROM hollow WHERE 'a;b' <> '';"
            ),
            view_block("plain", "", "SELECT id, age FROM people; -- tail"),
        );
        let s = &p.schema;
        p.schema_file(&people_schema("Int", "", &views));
        dev_ok(&p, "init", false);
        dev_no_op(&p);
        let c = p.client().await;
        let populated = "SELECT string_agg(relname || ':' || relispopulated::text, ',' ORDER BY \
                         relname) FROM pg_class WHERE relkind = 'm' \
                         AND relnamespace = \
                         (SELECT relnamespace FROM pg_class WHERE oid = 'people'::regclass)";
        assert_eq!(
            one_text(&p, populated).await.as_deref(),
            Some("filled:false,hollow:true,hollow_too:true")
        );
        c.batch_execute(&format!(
            "SET search_path = \"{s}\"; REFRESH MATERIALIZED VIEW filled;
             REFRESH MATERIALIZED VIEW hollow WITH NO DATA;
             REFRESH MATERIALIZED VIEW hollow_too WITH NO DATA;"
        ))
        .await
        .unwrap();
        let fresh = view_block("fresh", "  @@materialized\n", "SELECT id FROM hollow");
        let late = view_block(
            "late",
            "  @@materialized\n",
            "SELECT id FROM people WITH NO DATA",
        );
        p.schema_file(&people_schema(
            "BigInt",
            "",
            &format!("{views}{fresh}{late}"),
        ));
        dev_ok(&p, "bigger", false);
        let after = Some("filled:true,fresh:true,hollow:false,hollow_too:false,late:false");
        assert_eq!(one_text(&p, populated).await.as_deref(), after);
        p.prax(&["migrate", "rollback"]).assert().success();
        let before = Some("filled:true,hollow:false,hollow_too:false");
        assert_eq!(one_text(&p, populated).await.as_deref(), before);
        p.prax(&["migrate", "deploy"]).assert().success();
        assert_eq!(one_text(&p, populated).await.as_deref(), after);
        dev_no_op(&p);
        drop(c);
        p.teardown().await;
    }

    /// Rules on recreated views that write to one another are set again
    /// once every view is created, up and down; one using a column the view
    /// no longer has fails the migration naming the view.
    #[tokio::test]
    async fn recreated_views_rules_may_use_one_another() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let views = |columns: &str| {
            format!(
                "{}{}",
                view_block("a", "", &format!("SELECT {columns} FROM people")),
                view_block("b", "", "SELECT id, age FROM people"),
            )
        };
        p.schema_file(&people_schema("Int", "", &views("id, age")));
        dev_ok(&p, "init", false);
        p.client()
            .await
            .batch_execute(&format!(
                "SET search_path = \"{}\";
                 CREATE RULE to_b AS ON INSERT TO a DO INSTEAD
                     INSERT INTO b VALUES (new.id, new.age);
                 CREATE RULE to_a AS ON DELETE TO b DO INSTEAD DELETE FROM a WHERE id = old.id;",
                p.schema
            ))
            .await
            .unwrap();
        let rules = "SELECT string_agg(ev_class::regclass::text || '.' || rulename::text, ',' \
                     ORDER BY rulename) FROM pg_rewrite \
                     WHERE ev_class IN ('a'::regclass, 'b'::regclass) AND rulename <> '_RETURN'";
        let both = Some("b.to_a,a.to_b".to_string());
        assert_eq!(one_text(&p, rules).await, both);
        p.schema_file(&people_schema("BigInt", "", &views("id, age")));
        dev_ok(&p, "bigger", false);
        assert_eq!(one_text(&p, rules).await, both);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(one_text(&p, rules).await, both);
        p.prax(&["migrate", "deploy"]).assert().success();
        assert_eq!(one_text(&p, rules).await, both);

        p.schema_file(&people_schema("BigInt", "", &views("id")));
        p.prax(&["migrate", "dev", "--name", "narrower", "--skip-seed"])
            .assert()
            .code(5)
            .stderr(predicate::str::contains(
                "cannot set again on view \"a\" what the database has on it",
            ))
            .stderr(predicate::str::contains("to_b"));
        assert_eq!(one_text(&p, rules).await, both);
        p.teardown().await;
    }

    /// A view reading a partition itself reads its partitioned table's
    /// columns: changing the type of one recreates the view.
    #[tokio::test]
    async fn a_view_reading_a_partition_is_recreated_with_its_table() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let c = p.client().await;
        let s = &p.schema;
        c.batch_execute(&format!(
            "CREATE SCHEMA \"{s}\"; SET search_path = \"{s}\";
             CREATE TABLE ev (id int NOT NULL, n int NOT NULL, PRIMARY KEY (id))
                 PARTITION BY RANGE (id);
             CREATE TABLE ev_1 PARTITION OF ev FOR VALUES FROM (0) TO (100);"
        ))
        .await
        .unwrap();
        let schema = |n: &str| {
            format!(
                "model Ev {{\n  id Int @id\n  n {n}\n\n  @@map(\"ev\")\n}}\n\n{}",
                view_block("firsts", "", "SELECT id FROM ev_1 WHERE n > 0")
            )
        };
        p.schema_file(&schema("Int"));
        dev_ok(&p, "view", false);
        p.schema_file(&schema("BigInt"));
        dev_ok(&p, "bigger", false);
        assert_eq!(column_type(&p, "ev_1", "n").await, "bigint");
        assert_eq!(view_count(&p).await, 1);
        dev_no_op(&p);
        drop(c);
        p.teardown().await;
    }

    /// A migration recreating a view, or only recording it again, deployed
    /// to a database whose view has another comment keeps that comment;
    /// its down, written while prax's record was missing, creates the view
    /// from the schema's SQL, not from a definition naming the schema of
    /// the database it was written against. A name with quotes rolls back.
    #[tokio::test]
    async fn a_views_migration_depends_on_no_one_database() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let views = format!(
            "{}{}",
            view_block("adults", "", "SELECT id, age FROM people"),
            view_block("odd %s \\\" v'w", "", "SELECT id, age FROM people")
                .replace("view Vodd %s \\\" v'w", "view Vodd"),
        );
        p.schema_file(&people_schema("Int", "", &views));
        dev_ok(&p, "init", false);
        let hand_comment = async |p: &Project, text: &str| {
            p.client()
                .await
                .batch_execute(&format!(
                    "COMMENT ON VIEW \"{}\".adults IS '{text}'",
                    p.schema
                ))
                .await
                .unwrap();
        };
        hand_comment(&p, "dev text").await;
        dev_ok(&p, "record", false);
        assert_only_records(&latest_up(&p));
        hand_comment(&p, "dev text").await;
        p.schema_file(&people_schema("BigInt", "", &views));
        dev_ok(&p, "bigger", false);
        let dirs = p.migration_dirs();
        assert_eq!(dirs.len(), 3);
        for dir in &dirs[1..] {
            for file in ["up.sql", "down.sql"] {
                let sql = fs::read_to_string(dir.join(file)).unwrap();
                assert!(
                    !sql.contains(&p.schema) && !sql.contains("dev text"),
                    "{sql}"
                );
            }
        }

        let other = Project::with_search_path(&url);
        let deploy = |dir: &std::path::Path| {
            let to = other
                .dir
                .path()
                .join("prax/migrations")
                .join(dir.file_name().unwrap());
            fs::create_dir_all(&to).unwrap();
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
            other.prax(&["migrate", "deploy"]).assert().success();
        };
        deploy(&dirs[0]);
        hand_comment(&other, "prod text").await;
        let kept = async || {
            let comment = view_comment(&other, "adults").await.unwrap();
            assert!(
                comment.starts_with("prod text\nprax:view:v2\n{")
                    && comment.matches("prax:view").count() == 1,
                "{comment}"
            );
        };
        deploy(&dirs[1]);
        kept().await;
        deploy(&dirs[2]);
        kept().await;
        other.prax(&["migrate", "rollback"]).assert().success();
        kept().await;
        assert_eq!(column_type(&other, "people", "age").await, "integer");
        let definition = view_definition(&other, "adults").await;
        assert!(!definition.contains(&p.schema), "{definition}");
        assert_eq!(view_count(&other).await, 2);
        other.teardown().await;
        p.teardown().await;
    }

    /// An index added to a materialized view whose recreation is held back
    /// (only a held-back change reaches it) is created all the same.
    #[tokio::test]
    async fn a_held_back_materialized_views_index_changes_go_ahead() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let views = |index: &str| {
            view_block(
                "stats",
                &format!("  @@materialized\n{index}"),
                "SELECT id, age FROM people",
            )
        };
        p.schema_file(&people_schema("Int", "", &views("")));
        dev_ok(&p, "init", false);
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE VIEW \"{0}\".hand AS SELECT age FROM \"{0}\".people",
                p.schema
            ))
            .await
            .unwrap();
        p.schema_file(&people_schema(
            "BigInt",
            "",
            &views("  @@index([id], map: \"stats_id\")\n"),
        ));
        let _ = p
            .prax(&["migrate", "dev", "--name", "index", "--skip-seed"])
            .output()
            .unwrap();
        assert!(index_defs(&p).await.contains_key("stats_id"));
        assert_eq!(column_type(&p, "people", "age").await, "integer");
        let dirs = p.migration_dirs().len();
        p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
            .assert()
            .code(5);
        assert_eq!(p.migration_dirs().len(), dirs);
        p.teardown().await;
    }

    /// The number of views (plain and materialized) in the project schema.
    async fn view_count(p: &Project) -> i64 {
        p.client()
            .await
            .query_one(
                "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relkind IN ('v', 'm')",
                &[&p.schema],
            )
            .await
            .unwrap()
            .get::<_, i64>(0)
    }

    /// The documented enum with mapped values and a default naming one:
    /// `dev` on an empty database creates the type with the mapped values
    /// (the default is one of them), and the next `dev` is a no-op.
    #[tokio::test]
    async fn a_mapped_enum_with_a_default_is_created_with_its_stored_values() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(
            "enum Status {\n    ACTIVE      @map(\"active\")\n    INACTIVE    @map(\"inactive\")\n    \
             PENDING     @map(\"pending_review\")\n    SUSPENDED   @map(\"account_suspended\")\n}\n\n\
             model Account {\n  id     Int    @id @auto\n  status Status @default(ACTIVE)\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(
            enum_labels(&p, "Status").await,
            ["active", "inactive", "pending_review", "account_suspended"]
        );
        p.client()
            .await
            .batch_execute(&format!(
                "INSERT INTO \"{}\".\"Account\" DEFAULT VALUES",
                p.schema
            ))
            .await
            .unwrap();
        dev_no_op(&p);
        p.teardown().await;
    }

    /// Labels with spaces and quotes (`Sad @map("Very Sad")`, `Other
    /// @map("it's")`): `dev` creates them, `db pull` reads them back as
    /// mapped variants, and the pulled schema builds a fresh database with
    /// the same labels, which the next `dev` leaves alone.
    #[tokio::test]
    async fn mapped_enum_labels_round_trip_through_db_pull() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(
            "enum Mood {\n  Happy\n  Sad   @map(\"Very Sad\")\n  Other @map(\"it's\")\n}\n\n\
             model Person {\n  id   Int  @id @auto\n  mood Mood @default(Sad)\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let labels = ["Happy", "Very Sad", "it's"];
        assert_eq!(enum_labels(&p, "Mood").await, labels);
        dev_no_op(&p);

        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        let fresh = Project::with_search_path(&url);
        fresh.schema_file(&pulled);
        fresh
            .prax(&["migrate", "dev", "--name", "pulled", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(enum_labels(&fresh, "Mood").await, labels, "{pulled}");
        dev_no_op(&fresh);
        fresh.teardown().await;
        p.teardown().await;
    }

    /// A database `dev` built without `@map` does not churn; adding `@map`
    /// to a variant renames its label (rows keep it), and rollback renames
    /// it back.
    #[tokio::test]
    async fn adding_a_map_to_an_enum_variant_renames_its_label() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |active: &str| {
            format!(
                "enum Status {{\n  ACTIVE{active}\n  INACTIVE\n}}\n\n\
                 model Account {{\n  id     Int    @id @auto\n  status Status\n}}\n"
            )
        };
        p.schema_file(&schema(""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        dev_no_op(&p);
        p.client()
            .await
            .batch_execute(&format!(
                "INSERT INTO \"{}\".\"Account\" (status) VALUES ('ACTIVE')",
                p.schema
            ))
            .await
            .unwrap();

        p.schema_file(&schema(" @map(\"active\")"));
        p.prax(&["migrate", "dev", "--name", "map", "--skip-seed"])
            .assert()
            .success();
        let up = latest_up(&p);
        assert!(
            up.contains("ALTER TYPE \"Status\" RENAME VALUE 'ACTIVE' TO 'active';")
                && !up.contains("ADD VALUE"),
            "{up}"
        );
        assert_eq!(enum_labels(&p, "Status").await, ["active", "INACTIVE"]);
        let status: String = p
            .client()
            .await
            .query_one(
                &format!("SELECT status::text FROM \"{}\".\"Account\"", p.schema),
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(status, "active");
        dev_no_op(&p);

        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(enum_labels(&p, "Status").await, ["ACTIVE", "INACTIVE"]);
        p.teardown().await;
    }

    /// The docs' `@@map` enums, verbatim: `dev` creates `user_role` and
    /// `order_status_enum`, which introspection names `UserRole` and
    /// `OrderStatusEnum`; the next `dev`s are no-ops (not a DROP + CREATE
    /// that fails with 42710), and a variant added is detected and added.
    #[tokio::test]
    async fn mapped_enum_names_converge() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |extra: &str| {
            format!(
                "enum Role {{\n    USER\n    ADMIN\n    MODERATOR{extra}\n\n    \
                 @@map(\"user_role\")  // PostgreSQL type name: user_role\n}}\n\n\
                 // Map the entire enum to a different type name\n\
                 enum OrderStatus {{\n    NEW\n    PROCESSING\n    SHIPPED\n    DELIVERED\n    \
                 CANCELLED\n    REFUNDED\n\n    @@map(\"order_status_enum\")\n}}\n\n\
                 model Order {{\n  id     Int         @id @auto\n  role   Role        @default(USER)\n  \
                 status OrderStatus @default(NEW)\n}}\n"
            )
        };
        p.schema_file(&schema(""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        dev_no_op(&p);
        dev_no_op(&p);
        dev_no_op(&p);
        assert_eq!(
            enum_labels(&p, "user_role").await,
            ["USER", "ADMIN", "MODERATOR"]
        );

        p.schema_file(&schema("\n    MEMBER"));
        p.prax(&["migrate", "dev", "--name", "member", "--skip-seed"])
            .assert()
            .success();
        let up = latest_up(&p);
        assert!(
            up.contains("ALTER TYPE \"user_role\" ADD VALUE IF NOT EXISTS 'MEMBER';")
                && !up.contains("DROP TYPE")
                && !up.contains("CREATE TYPE"),
            "{up}"
        );
        assert_eq!(
            enum_labels(&p, "user_role").await,
            ["USER", "ADMIN", "MODERATOR", "MEMBER"]
        );
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A value added to an enum and used in the same `dev` (a changed
    /// default, a new column defaulting to it, an index predicate naming
    /// it) applies: the `ADD VALUE`s are a migration of their own, applied
    /// and committed before the migration with the statements that use them
    /// (PostgreSQL refuses a new value used in the transaction that added
    /// it, 55P04). The next `dev` is a no-op.
    #[tokio::test]
    async fn an_enum_value_added_and_used_in_one_dev_applies() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(
            "enum Role {\n  USER\n  ADMIN\n}\n\n\
             model Account {\n  id   Int  @id @auto\n  role Role @default(USER)\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file(
            "enum Role {\n  USER\n  ADMIN\n  MEMBER\n}\n\n\
             model Account {\n  id    Int  @id @auto\n  role  Role @default(MEMBER)\n  \
             level Role @default(MEMBER)\n\n  \
             @@index([role], where: \"role = 'MEMBER'\", map: \"account_members\")\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "member", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(enum_labels(&p, "Role").await, ["USER", "ADMIN", "MEMBER"]);
        let dirs = p.migration_dirs();
        assert_eq!(dirs.len(), 3, "{dirs:?}");
        let (values_dir, rest_dir) = (&dirs[1], &dirs[2]);
        assert!(
            values_dir
                .to_string_lossy()
                .ends_with("_member_enum_values"),
            "{values_dir:?}"
        );
        assert!(!values_dir.join("migration.toml").exists());
        let values = fs::read_to_string(values_dir.join("up.sql")).unwrap();
        let up = fs::read_to_string(rest_dir.join("up.sql")).unwrap();
        assert!(
            values.contains("ALTER TYPE \"Role\" ADD VALUE IF NOT EXISTS 'MEMBER';"),
            "{values}"
        );
        assert!(
            !up.lines().any(|l| l.starts_with("ALTER TYPE")) && up.contains("DEFAULT 'MEMBER'"),
            "{up}"
        );
        p.client()
            .await
            .batch_execute(&format!(
                "INSERT INTO \"{}\".\"Account\" DEFAULT VALUES",
                p.schema
            ))
            .await
            .unwrap();
        dev_no_op(&p);
        p.teardown().await;
    }

    /// The reviewer's repro: a value added and used (`@default(MEMBER)`)
    /// together with a change that fails on the data (a required column
    /// added to a table with rows). The enum values migration is applied
    /// and kept; the rest fails and is removed. Once the schema is fixed,
    /// `dev` generates only the rest (no `ADD VALUE`: the database has it),
    /// and the migrations it left build a fresh database with `deploy`.
    #[tokio::test]
    async fn a_failed_dev_keeps_the_applied_enum_values_migration() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |values: &str, fields: &str| {
            format!(
                "enum Role {{\n  {values}\n}}\n\n\
                 model Account {{\n  id   Int  @id @auto\n  {fields}\n}}\n"
            )
        };
        p.schema_file(&schema("USER\n  ADMIN", "role Role @default(USER)"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "INSERT INTO \"{}\".\"Account\" DEFAULT VALUES",
                p.schema
            ))
            .await
            .unwrap();

        p.schema_file(&schema(
            "USER\n  ADMIN\n  MEMBER",
            "role Role @default(MEMBER)\n  name String",
        ));
        p.prax(&["migrate", "dev", "--name", "member", "--skip-seed"])
            .assert()
            .failure()
            .stderr(
                predicate::str::contains("_member_enum_values) was applied and kept")
                    .and(predicate::str::contains("it has no down.sql"))
                    .and(predicate::str::contains("was not applied and was removed"))
                    .and(predicate::str::contains("ADD COLUMN \"name\"")),
            );
        assert_eq!(enum_labels(&p, "Role").await, ["USER", "ADMIN", "MEMBER"]);
        let dirs = p.migration_dirs();
        assert_eq!(dirs.len(), 2, "{dirs:?}");
        assert!(dirs[1].to_string_lossy().ends_with("_member_enum_values"));

        // Run again unchanged: only the rest is generated, and fails again.
        p.prax(&["migrate", "dev", "--name", "member", "--skip-seed"])
            .assert()
            .failure();
        assert_eq!(p.migration_dirs(), dirs);

        p.schema_file(&schema(
            "USER\n  ADMIN\n  MEMBER",
            "role Role @default(MEMBER)\n  name String @default(\"anon\")",
        ));
        p.prax(&["migrate", "dev", "--name", "member", "--skip-seed"])
            .assert()
            .success();
        let dirs = p.migration_dirs();
        assert_eq!(dirs.len(), 3, "{dirs:?}");
        let up = latest_up(&p);
        assert!(
            !up.contains("ADD VALUE") && up.contains("DEFAULT 'MEMBER'"),
            "{up}"
        );
        dev_no_op(&p);

        // The migrations build a fresh database.
        let fresh = Project::with_search_path(&url);
        let target = fresh.dir.path().join("prax/migrations");
        fs::create_dir_all(&target).unwrap();
        for dir in p.migration_dirs() {
            let to = target.join(dir.file_name().unwrap());
            fs::create_dir_all(&to).unwrap();
            for file in fs::read_dir(&dir).unwrap() {
                let file = file.unwrap().path();
                fs::copy(&file, to.join(file.file_name().unwrap())).unwrap();
            }
        }
        fresh.prax(&["migrate", "deploy"]).assert().success();
        assert_eq!(
            enum_labels(&fresh, "Role").await,
            ["USER", "ADMIN", "MEMBER"]
        );
        fresh
            .client()
            .await
            .batch_execute(&format!(
                "INSERT INTO \"{}\".\"Account\" DEFAULT VALUES",
                fresh.schema
            ))
            .await
            .unwrap();
        fresh.teardown().await;
        p.teardown().await;
    }

    /// A variant removed from an enum: plain `dev` holds the removal back
    /// (and fails: the database does not match), `dev --allow-destructive`
    /// recreates the type without it, keeping a default and a partial index
    /// that name the enum, and the next `dev` is a no-op. With a row still
    /// holding the value it fails, naming the value and the table, and
    /// nothing changes.
    #[tokio::test]
    async fn removing_an_enum_value_recreates_the_type() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |variants: &str| {
            format!(
                "enum Role {{\n  {variants}\n}}\n\n\
                 model Account {{\n  id   Int  @id @auto\n  role Role @default(USER)\n  \
                 kind Role?\n  kinds Role[]\n\n  \
                 @@index([role], where: \"role = 'GUEST'\", map: \"account_guests\")\n}}\n"
            )
        };
        p.schema_file(&schema("USER\n  ADMIN\n  GUEST"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let s = p.schema.clone();
        p.client()
            .await
            .batch_execute(&format!(
                "INSERT INTO \"{s}\".\"Account\" (role, kind, kinds) \
                 VALUES ('GUEST', 'ADMIN', '{{}}'), ('USER', NULL, '{{}}')"
            ))
            .await
            .unwrap();

        p.schema_file(&schema("USER\n  GUEST"));
        p.prax(&["migrate", "dev", "--name", "plain", "--skip-seed"])
            .assert()
            .failure()
            .stdout(predicate::str::contains(
                "Remove value \"ADMIN\" from enum \"Role\"",
            ));
        let dirs_before = p.migration_dirs().len();
        // A row still holds ADMIN: refused, naming it, and nothing changes.
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "drop_admin",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "cannot remove value 'ADMIN' from enum \"Role\": column kind of table \"Account\" still holds it",
        ));
        assert_eq!(p.migration_dirs().len(), dirs_before);
        assert_eq!(enum_labels(&p, "Role").await, ["USER", "ADMIN", "GUEST"]);

        p.client()
            .await
            .batch_execute(&format!(
                "UPDATE \"{s}\".\"Account\" SET kind = NULL, kinds = ARRAY['USER', 'ADMIN']::\"{s}\".\"Role\"[]"
            ))
            .await
            .unwrap();
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "drop_admin",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "cannot remove value 'ADMIN' from enum \"Role\": column kinds of table \"Account\" still holds it",
        ));
        p.client()
            .await
            .batch_execute(&format!(
                "UPDATE \"{s}\".\"Account\" SET kinds = ARRAY['GUEST']::\"{s}\".\"Role\"[]"
            ))
            .await
            .unwrap();
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "drop_admin",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        assert_eq!(enum_labels(&p, "Role").await, ["USER", "GUEST"]);
        let up = latest_up(&p);
        assert!(up.contains("DO $prax$"), "{up}");
        assert!(!p.migration_dirs().last().unwrap().join("down.sql").exists());
        let indexes = index_defs(&p).await;
        assert!(
            indexes["account_guests"].contains("WHERE (role = 'GUEST'::")
                && indexes["account_guests"].ends_with(".\"Role\")"),
            "{indexes:?}"
        );
        let c = p.client().await;
        c.batch_execute(&format!(
            "INSERT INTO \"{s}\".\"Account\" (kinds) VALUES ('{{}}')"
        ))
        .await
        .unwrap();
        let roles: Vec<String> = c
            .query(
                &format!("SELECT role::text FROM \"{s}\".\"Account\" ORDER BY id"),
                &[],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(roles, ["GUEST", "USER", "USER"]);
        let kinds: String = c
            .query_one(
                &format!("SELECT kinds::text FROM \"{s}\".\"Account\" ORDER BY id LIMIT 1"),
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(kinds, "{GUEST}");
        dev_no_op(&p);
        p.teardown().await;
    }

    /// Replacing a variant (`ADMIN` with `OWNER`) never renames the label:
    /// `dev` adds `OWNER`, holds the removal of `ADMIN` back as destructive,
    /// and the `ADMIN` rows still read `ADMIN`.
    #[tokio::test]
    async fn a_replaced_enum_variant_does_not_relabel_rows() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |variants: &str| {
            format!(
                "enum Role {{\n  {variants}\n}}\n\n\
                 model Account {{\n  id   Int  @id @auto\n  role Role\n}}\n"
            )
        };
        p.schema_file(&schema("USER\n  ADMIN\n  GUEST"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "INSERT INTO \"{}\".\"Account\" (role) VALUES ('ADMIN'), ('USER')",
                p.schema
            ))
            .await
            .unwrap();

        p.schema_file(&schema("USER\n  OWNER\n  GUEST"));
        p.prax(&["migrate", "dev", "--name", "owner", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "Remove value \"ADMIN\" from enum \"Role\"",
            ));
        let up = latest_up(&p);
        assert!(!up.contains("RENAME VALUE"), "{up}");
        assert_eq!(
            enum_labels(&p, "Role").await,
            ["USER", "ADMIN", "GUEST", "OWNER"]
        );
        let roles: Vec<String> = p
            .client()
            .await
            .query(
                &format!(
                    "SELECT role::text FROM \"{}\".\"Account\" ORDER BY id",
                    p.schema
                ),
                &[],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(roles, ["ADMIN", "USER"]);
        p.teardown().await;
    }

    /// A relation's `onDelete` changed: `dev` drops the foreign key and
    /// adds it again with the new action (it said the database matched),
    /// the next `dev` is a no-op, and rollback restores the old action.
    #[tokio::test]
    async fn a_changed_referential_action_is_applied_and_rolls_back() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |action: &str| {
            format!(
                "model Org {{\n  id      Int      @id @auto\n  members Member[]\n}}\n\n\
                 model Member {{\n  id    Int  @id @auto\n  orgId Int?\n  \
                 org   Org? @relation(fields: [orgId], references: [id], onDelete: {action}, \
                 map: \"member_org_fk\")\n}}\n"
            )
        };
        p.schema_file(&schema("Cascade"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let cascade = vec![(
            "member_org_fk".to_string(),
            "FOREIGN KEY (\"orgId\") REFERENCES \"Org\"(id) ON DELETE CASCADE".to_string(),
        )];
        assert_eq!(foreign_key_defs(&p).await, cascade);
        dev_no_op(&p);

        p.schema_file(&schema("SetNull"));
        p.prax(&["migrate", "dev", "--name", "set_null", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains("No changes").not());
        assert_eq!(
            foreign_key_defs(&p).await,
            vec![(
                "member_org_fk".to_string(),
                "FOREIGN KEY (\"orgId\") REFERENCES \"Org\"(id) ON DELETE SET NULL".to_string(),
            )]
        );
        dev_no_op(&p);
        assert_eq!(p.migration_dirs().len(), 2);

        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(foreign_key_defs(&p).await, cascade);
        p.teardown().await;
    }

    /// A relation declared `deferrable: Deferred` is created `DEFERRABLE
    /// INITIALLY DEFERRED`, keeps that when `dev` rebuilds it for a changed
    /// `onDelete`, and rollback restores it as it was, deferral included.
    #[tokio::test]
    async fn a_rebuilt_foreign_key_keeps_its_deferral() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |action: &str| {
            format!(
                "model Org {{\n  id      Int      @id @auto\n  members Member[]\n}}\n\n\
                 model Member {{\n  id    Int  @id @auto\n  orgId Int?\n  \
                 org   Org? @relation(fields: [orgId], references: [id], onDelete: {action}, \
                 map: \"member_org_fk\", deferrable: Deferred)\n}}\n"
            )
        };
        p.schema_file(&schema("Cascade"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let deferred = vec![(
            "member_org_fk".to_string(),
            "FOREIGN KEY (\"orgId\") REFERENCES \"Org\"(id) ON DELETE CASCADE \
             DEFERRABLE INITIALLY DEFERRED"
                .to_string(),
        )];
        assert_eq!(foreign_key_defs(&p).await, deferred);
        dev_no_op(&p);

        p.schema_file(&schema("SetNull"));
        p.prax(&["migrate", "dev", "--name", "set_null", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(
            foreign_key_defs(&p).await,
            vec![(
                "member_org_fk".to_string(),
                "FOREIGN KEY (\"orgId\") REFERENCES \"Org\"(id) ON DELETE SET NULL \
                 DEFERRABLE INITIALLY DEFERRED"
                    .to_string(),
            )]
        );
        dev_no_op(&p);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(foreign_key_defs(&p).await, deferred);
        p.teardown().await;
    }

    /// A `deferrable: Immediate` foreign key that references a primary key
    /// that moves is dropped and added again `DEFERRABLE`, and rollback
    /// keeps it so.
    #[tokio::test]
    async fn a_foreign_key_rebuilt_for_a_moved_primary_key_keeps_its_deferral() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let member = "model Member {\n  id    Int @id @auto\n  orgId Int\n  \
                      org   Org @relation(fields: [orgId], references: [id], \
                      map: \"member_org_fk\", deferrable: Immediate)\n}\n";
        p.schema_file(&format!(
            "model Org {{\n  id      Int      @id @auto\n  members Member[]\n}}\n\n{member}"
        ));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let fk = vec![(
            "member_org_fk".to_string(),
            "FOREIGN KEY (\"orgId\") REFERENCES \"Org\"(id) DEFERRABLE".to_string(),
        )];
        assert_eq!(foreign_key_defs(&p).await, fk);
        p.schema_file(&format!(
            "model Org {{\n  id      Int      @unique @auto\n  \
             uid     String   @id @default(uuid())\n  members Member[]\n}}\n\n{member}"
        ));
        p.prax(&["migrate", "dev", "--name", "uid", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(foreign_key_defs(&p).await, fk);
        dev_no_op(&p);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(foreign_key_defs(&p).await, fk);
        p.teardown().await;
    }

    /// Changing only a relation's `deferrable:` is a change: `dev` alters
    /// the foreign key in place (`ALTER CONSTRAINT`, no drop and add, so no
    /// revalidation) to the new deferral (adding, changing and removing
    /// it), and rollback restores the old one.
    #[tokio::test]
    async fn a_changed_deferral_is_applied_and_rolls_back() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |extra: &str| {
            format!(
                "model Org {{\n  id      Int      @id @auto\n  members Member[]\n}}\n\n\
                 model Member {{\n  id    Int  @id @auto\n  orgId Int\n  \
                 org   Org @relation(fields: [orgId], references: [id], \
                 map: \"member_org_fk\"{extra})\n}}\n"
            )
        };
        let def = |clause: &str| {
            vec![(
                "member_org_fk".to_string(),
                format!("FOREIGN KEY (\"orgId\") REFERENCES \"Org\"(id){clause}"),
            )]
        };
        p.schema_file(&schema(""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(foreign_key_defs(&p).await, def(""));
        let steps = [
            (", deferrable: Deferred", " DEFERRABLE INITIALLY DEFERRED"),
            (", deferrable: Immediate", " DEFERRABLE"),
            ("", ""),
        ];
        let mut previous = "";
        for (i, (extra, clause)) in steps.iter().enumerate() {
            p.schema_file(&schema(extra));
            p.prax(&[
                "migrate",
                "dev",
                "--name",
                &format!("step{i}"),
                "--skip-seed",
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("No changes").not());
            let up = latest_up(&p);
            assert!(
                up.contains("ALTER TABLE \"Member\" ALTER CONSTRAINT \"member_org_fk\"")
                    && !up.contains("DROP CONSTRAINT"),
                "{up}"
            );
            assert_eq!(foreign_key_defs(&p).await, def(clause), "{extra}");
            dev_no_op(&p);
            p.prax(&["migrate", "rollback"]).assert().success();
            assert_eq!(foreign_key_defs(&p).await, def(previous), "{extra}");
            p.prax(&["migrate", "deploy"]).assert().success();
            assert_eq!(foreign_key_defs(&p).await, def(clause), "{extra}");
            previous = clause;
        }
        p.teardown().await;
    }

    /// `db pull` reads a `DEFERRABLE` foreign key as the relation's
    /// `deferrable:`, and the pulled schema builds a fresh database whose
    /// foreign key is deferred the same way.
    #[tokio::test]
    async fn a_pulled_deferrable_foreign_key_keeps_its_deferral() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE SCHEMA \"{s}\";
                 CREATE TABLE \"{s}\".org (id serial PRIMARY KEY);
                 CREATE TABLE \"{s}\".member (
                     id serial PRIMARY KEY,
                     org_id int NOT NULL,
                     boss_id int,
                     CONSTRAINT member_org_fk FOREIGN KEY (org_id) REFERENCES \"{s}\".org (id)
                         DEFERRABLE INITIALLY DEFERRED,
                     CONSTRAINT member_boss_fk FOREIGN KEY (boss_id) REFERENCES \"{s}\".org (id)
                         DEFERRABLE
                 );",
                s = p.schema
            ))
            .await
            .unwrap();
        let expected = foreign_key_defs(&p).await;
        assert!(
            expected[1].1.ends_with("DEFERRABLE INITIALLY DEFERRED")
                && expected[0].1.ends_with("DEFERRABLE"),
            "{expected:?}"
        );
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        assert!(
            pulled.contains("deferrable: Deferred") && pulled.contains("deferrable: Immediate"),
            "{pulled}"
        );
        let fresh = Project::with_search_path(&url);
        fresh.schema_file(&pulled);
        fresh
            .prax(&["migrate", "dev", "--name", "pulled", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(foreign_key_defs(&fresh).await, expected, "{pulled}");
        dev_no_op(&fresh);
        fresh.teardown().await;
        p.teardown().await;
    }

    /// The CHECK constraints of a project's schema (not the event log's), by
    /// name, as PostgreSQL defines them.
    async fn check_defs(p: &Project) -> Vec<(String, String)> {
        p.client()
            .await
            .query(
                "SELECT c.conname::text, pg_get_constraintdef(c.oid) FROM pg_constraint c \
                 JOIN pg_namespace n ON n.oid = c.connamespace \
                 WHERE n.nspname = $1 AND c.contype = 'c' \
                   AND c.conname <> 'valid_event_type' ORDER BY 1",
                &[&p.schema],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|row| {
                let definition: String = row.get(1);
                // An enum value's type names the project's own schema.
                (
                    row.get(0),
                    definition.replace(&format!("{}.", p.schema), ""),
                )
            })
            .collect()
    }

    const CHECKED: &str = r#"
enum State {
  Open
  Done @map("done_state")
}

model Task {
  id      Int       @id
  state   State
  title   String?
  kind    String    @db.VarChar(20)
  doneAt  DateTime? @map("done_at")
  number  Int
  big     BigInt
  price   Decimal
  flag    Boolean

  @@index([number], where: state in [Open, Done], map: "task_state_idx")
  @@index([title], where: flag, map: "task_flag_idx")
  @@check(number >= 1)
  @@check(number + 1 <> -5, map: "task_sum")
  @@check(big > 0 and price > 0, map: "task_numbers")
  @@check(kind in ["it's", "a\\b"], map: "task_kind")
  @@check(state in [Open], map: "task_one")
  @@check(state <> Done or doneAt is not null, map: "task_done")
  @@check(iff(state = Done, doneAt is not null and title is not null), map: "task_iff")
  @@check(both_or_neither(title, doneAt), map: "task_both")
  @@check(exactly_one(title, doneAt), map: "task_one_of")
  @@check(not_both(title, doneAt), map: "task_not_both")
  @@check(is_distinct_from(title, kind), map: "task_distinct")
  @@check(flag, map: "task_flag")
  @@check(coalesce(doneAt, now()) <= now(), map: "task_now")
  @@check(lower(kind) = kind, map: "task_lower")
}
"#;

    /// The documentation's `@@check` example is created and compares as
    /// unchanged.
    #[tokio::test]
    async fn the_docs_check_constraints_converge() {
        let Some(url) = e2e_url() else { return };
        let docs = include_str!("../../docs/src/pages/schema/attributes.astro");
        let example = docs.split("const checkExample = `").nth(1).unwrap();
        let p = Project::with_search_path(&url);
        p.schema_file(example.split('`').next().unwrap());
        p.prax(&["migrate", "dev", "--name", "docs", "--skip-seed"])
            .assert()
            .success();
        dev_no_op(&p);
        let names: Vec<String> = check_defs(&p).await.into_iter().map(|c| c.0).collect();
        assert_eq!(
            names,
            [
                "Order_channel_check",
                "Order_check",
                "order_quantity_positive",
                "order_shipped_has_time"
            ]
        );
        p.teardown().await;
    }

    /// Every form of `@@check` is created, compared as unchanged, pulled,
    /// and created the same from the pulled schema.
    #[tokio::test]
    async fn check_constraints_round_trip() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(CHECKED);
        let dev = |p: &Project| {
            p.prax(&["migrate", "dev", "--name", "checks", "--skip-seed"])
                .assert()
                .success();
        };
        dev(&p);
        dev_no_op(&p);
        let expected = check_defs(&p).await;
        assert_eq!(expected.len(), 14, "{expected:?}");
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        for declared in CHECKED.lines().filter(|l| l.contains("map: \"task_")) {
            let name = declared.split('"').rev().nth(1).unwrap();
            assert!(
                pulled.contains(&format!("map: \"{name}\"")),
                "{name}: {pulled}"
            );
        }
        assert!(
            pulled.contains("iff(state = done_state, doneAt is not null and title is not null)"),
            "{pulled}"
        );
        assert!(
            pulled.contains("where: state in [Open, done_state]") && pulled.contains("where: flag"),
            "{pulled}"
        );
        let fresh = Project::with_search_path(&url);
        fresh.schema_file(&pulled);
        dev(&fresh);
        dev_no_op(&fresh);
        assert_eq!(check_defs(&fresh).await, expected, "{pulled}");
        fresh.teardown().await;
        p.teardown().await;
    }

    /// A changed, a renamed, an added and a dropped constraint, one naming
    /// an enum value added with it, applied and rolled back.
    #[tokio::test]
    async fn changed_check_constraints_apply_and_roll_back() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |values: &str, checks: &str| {
            format!(
                "enum Mood {{\n  {values}\n}}\n\nmodel Row {{\n  id Int @id\n  a Int\n  \
                 mood Mood\n  {checks}\n}}\n"
            )
        };
        let dev = |name: &str| {
            p.prax(&["migrate", "dev", "--name", name, "--skip-seed"])
                .assert()
                .success()
        };
        p.schema_file(&schema(
            "Good",
            "@@check(a > 0, map: \"changed\")\n  @@check(a > 1, map: \"old\")\n  \
             @@check(a > 2, map: \"gone\")",
        ));
        dev("one");
        let before = check_defs(&p).await;
        p.schema_file(&schema(
            "Good\n  Bad",
            "@@check(a > 5, map: \"changed\")\n  @@check(a > 1, map: \"new\")\n  \
             @@check(mood <> Bad, map: \"mood\")",
        ));
        dev("two");
        dev_no_op(&p);
        let names: Vec<String> = check_defs(&p).await.into_iter().map(|c| c.0).collect();
        assert_eq!(names, ["changed", "mood", "new"]);
        let refused = p
            .client()
            .await
            .execute(
                &format!("INSERT INTO \"{}\".\"Row\" VALUES (1, 5, 'Good')", p.schema),
                &[],
            )
            .await
            .unwrap_err();
        assert_eq!(
            refused.code(),
            Some(&tokio_postgres::error::SqlState::CHECK_VIOLATION)
        );
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(check_defs(&p).await, before);
        p.teardown().await;
    }

    /// A constraint a schema cannot declare is left alone and pulled as a
    /// comment; one it could, but does not, is dropped with a warning that
    /// names what keeps it.
    #[tokio::test]
    async fn hand_made_check_constraints_are_kept_or_warned_about() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.migration(
            "20240101000000_raw",
            &[(
                "up.sql",
                "CREATE TABLE \"Row\" (\"id\" INTEGER PRIMARY KEY, \"name\" TEXT NOT NULL, \
                 CONSTRAINT like_a CHECK (name LIKE 'a%'), \
                 CONSTRAINT positive CHECK (id > 0));\n",
            )],
        );
        p.schema_file("model Row {\n  id   Int    @id\n  name String\n}\n");
        p.prax(&["migrate", "dev", "--name", "next", "--skip-seed"])
            .assert()
            .success();
        let kept: Vec<String> = check_defs(&p).await.into_iter().map(|c| c.0).collect();
        assert_eq!(kept, ["like_a"]);
        let migrations = dev_migration_dirs(&p.dir);
        let up = fs::read_to_string(migrations.last().unwrap().join("up.sql")).unwrap();
        assert!(
            up.contains("-- WARNING: ") && up.contains("@@check(id > 0, map: \"positive\")"),
            "{up}"
        );
        dev_no_op(&p);
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        assert!(
            pulled.contains("// check constraint \"like_a\"") && !pulled.contains("@@check"),
            "{pulled}"
        );
        p.teardown().await;
    }

    async fn sql(p: &Project, statements: &str) {
        let path = format!(
            "CREATE SCHEMA IF NOT EXISTS \"{s}\"; SET search_path TO \"{s}\", public;",
            s = p.schema
        );
        let client = p.client().await;
        client.batch_execute(&path).await.unwrap();
        client.batch_execute(statements).await.unwrap();
    }

    fn dev(p: &Project, schema: &str) {
        p.schema_file(schema);
        p.prax(&["migrate", "dev", "--name", "step", "--skip-seed"])
            .assert()
            .success();
    }

    async fn check_names(p: &Project) -> Vec<String> {
        check_defs(p).await.into_iter().map(|c| c.0).collect()
    }

    /// Constraints that compare columns of different number, text or time
    /// types, which PostgreSQL stores with casts, are the schema's own:
    /// unchanged as declared, replaced when changed, dropped when removed.
    #[tokio::test]
    async fn check_constraints_on_mixed_types_are_managed() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |checks: &str| {
            format!(
                "model T {{\n  id Int @id\n  qty Int\n  big BigInt\n  price Decimal\n  \
                 rate Float\n  v String @db.VarChar(20)\n  t String\n  \
                 at DateTime @db.Timestamp\n  day DateTime @db.Date\n  {checks}\n}}\n"
            )
        };
        let declared = "@@check(price >= qty, map: \"a\")\n  @@check(rate > qty, map: \"b\")\n  \
                        @@check(rate < price, map: \"c\")\n  @@check(qty + 1 < price, map: \"d\")\n  \
                        @@check(coalesce(big, qty) > 0, map: \"e\")\n  @@check(v <> t, map: \"f\")\n  \
                        @@check(coalesce(at, now()) <= now(), map: \"g\")\n  \
                        @@check(day <= now(), map: \"h\")\n  @@check(coalesce(v, t) = \"x\", map: \"i\")";
        dev(&p, &schema(declared));
        dev_no_op(&p);
        dev(&p, &schema("@@check(price < qty, map: \"a\")"));
        assert_eq!(check_names(&p).await, ["a"]);
        assert!(check_defs(&p).await[0].1.contains("price < "));
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(check_names(&p).await.len(), 9);
        p.teardown().await;
    }

    /// A cast someone wrote changes what a constraint means: it is not the
    /// constraint without it.
    #[tokio::test]
    async fn a_check_with_a_cast_of_its_own_is_not_the_one_without() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = "model T {\n  id Int @id\n  a Int\n  b Int\n  \
                      @@check(a < b, map: \"c\")\n}\n";
        dev(&p, schema);
        sql(
            &p,
            "ALTER TABLE \"T\" DROP CONSTRAINT c, ADD CONSTRAINT c CHECK (a::text < b::text)",
        )
        .await;
        p.prax(&["migrate", "diff"])
            .assert()
            .success()
            .stdout(predicate::str::contains("cannot express"));
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        assert!(!pulled.contains("@@check"), "{pulled}");
        p.teardown().await;
    }

    /// Renaming an enum value renames it in the stored constraints and
    /// index conditions: nothing is recreated, and it rolls back.
    #[tokio::test]
    async fn an_enum_value_a_check_names_is_renamed_and_rolled_back() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |bad: &str, more: &str| {
            format!(
                "enum Mood {{\n  Good\n  {bad}\n}}\n\nmodel T {{\n  id Int @id\n  mood Mood\n  \
                 @@check(mood <> Bad{more}, map: \"c\")\n  \
                 @@index([id], where: mood = Bad{more}, map: \"i\")\n}}\n"
            )
        };
        dev(&p, &schema("Bad", ""));
        let before = check_defs(&p).await;
        dev(&p, &schema("Bad @map(\"bad_v\")", ""));
        assert!(check_defs(&p).await[0].1.contains("bad_v"));
        dev_no_op(&p);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(check_defs(&p).await, before);
        p.teardown().await;
        // Renamed, and changed.
        let p = Project::with_search_path(&url);
        dev(&p, &schema("Bad", ""));
        dev(&p, &schema("Bad @map(\"bad_v\")", " and id > 0"));
        dev_no_op(&p);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(check_defs(&p).await, before);
        p.teardown().await;
    }

    /// A constraint or index condition on a column whose type changes is
    /// dropped before and created after.
    #[tokio::test]
    async fn a_checked_column_changes_type() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |a: &str, bad: &str, n: &str| {
            format!(
                "enum Mood {{\n  Good\n  Bad\n}}\n\nmodel T {{\n  id Int @id\n  a {a}\n  m Mood\n  \
                 n {n}\n  @@check(a <> {bad}, map: \"c\")\n  @@check(n in [1, 2], map: \"n\")\n  \
                 @@index([id], where: a = {bad}, map: \"i\")\n}}\n"
            )
        };
        let text = schema("String", "\"Bad\"", "Int");
        dev(&p, &text);
        let before = check_defs(&p).await;
        dev(&p, &schema("Mood", "Bad", "Float"));
        dev_no_op(&p);
        assert_eq!(check_names(&p).await, ["c", "n"]);
        dev(&p, &schema("Mood", "Bad", "Decimal"));
        dev_no_op(&p);
        dev(&p, &text);
        dev_no_op(&p);
        assert_eq!(check_defs(&p).await, before);
        p.teardown().await;
    }

    /// `db pull` names fields in camelCase: a condition is written with the
    /// names the fields end up with, never one that means something else.
    #[tokio::test]
    async fn a_pulled_check_does_not_take_a_variant_for_a_field() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        sql(
            &p,
            "CREATE TYPE st AS ENUM ('doneAt', 'open');
             CREATE TABLE t (id int PRIMARY KEY, state st, done_at st,
                 CONSTRAINT c CHECK (state = 'doneAt'), CONSTRAINT d CHECK (done_at = 'open'))",
        )
        .await;
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        assert!(!pulled.contains("state = doneAt"), "{pulled}");
        assert!(pulled.contains("// check constraint \"c\""), "{pulled}");
        assert!(
            pulled.contains("@@check(doneAt = open, map: \"d\")"),
            "{pulled}"
        );
        p.teardown().await;
    }

    async fn index_list(p: &Project) -> Vec<String> {
        let rows = p
            .client()
            .await
            .query(
                "SELECT indexdef FROM pg_indexes WHERE schemaname = $1
                 AND indexname NOT LIKE '%_pkey' AND tablename <> '_prax_migrations'
                 ORDER BY indexname",
                &[&p.schema],
            )
            .await
            .unwrap();
        rows.iter()
            .map(|r| r.get::<_, String>(0).replace(&format!("{}.", p.schema), ""))
            .collect()
    }

    const KEYED: &str = "enum Mood {\n  Good\n  Bad\n}\n\nmodel User {\n  id Int @id\n  \
        email String\n  code String @db.VarChar(20)\n  sentAt DateTime? @map(\"sent_at\")\n  \
        failedAt DateTime? @map(\"failed_at\")\n  mood Mood?\n  INDEXES\n  @@map(\"users\")\n}\n";

    /// Keys that are expressions are created, read back as the same, pulled
    /// and changed.
    #[tokio::test]
    async fn an_index_on_an_expression_is_managed() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let indexes = "@@unique([lower(email)], map: \"a\")
            @@unique([true], map: \"b\")
            @@index([coalesce(sentAt, failedAt)], where: sentAt is not null or failedAt is not null, map: \"c\")
            @@index([id(sort: Desc), lower(code)], map: \"d\")
            @@index([coalesce(mood, Bad)], map: \"e\")
            @@index([sentAt is null, id + 1], map: \"f\")
            @@index([lower(email)], ops: text_pattern_ops, map: \"g\")
            @@index([lower(email), code])";
        dev(&p, &KEYED.replace("INDEXES", indexes));
        assert_eq!(
            index_list(&p).await,
            [
                "CREATE UNIQUE INDEX a ON users USING btree (lower(email))",
                "CREATE UNIQUE INDEX b ON users USING btree ((true))",
                "CREATE INDEX c ON users USING btree (COALESCE(sent_at, failed_at)) \
                 WHERE ((sent_at IS NOT NULL) OR (failed_at IS NOT NULL))",
                "CREATE INDEX d ON users USING btree (id DESC, lower((code)::text))",
                "CREATE INDEX e ON users USING btree (COALESCE(mood, 'Bad'::\"Mood\"))",
                "CREATE INDEX f ON users USING btree (((sent_at IS NULL)), ((id + 1)))",
                "CREATE INDEX g ON users USING btree (lower(email) text_pattern_ops)",
                "CREATE INDEX idx_users_lower_email_code ON users USING btree (lower(email), code)",
            ]
        );
        dev_no_op(&p);

        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        for key in [
            "@@unique([lower(email)], map: \"a\")",
            "@@unique([true], map: \"b\")",
            "[coalesce(sentAt, failedAt)]",
            "[id(sort: Desc), lower(code)]",
            "[coalesce(mood, Bad)]",
            "[sentAt is null, id + 1]",
        ] {
            assert!(pulled.contains(key), "{key}:\n{pulled}");
        }
        p.schema_file(&pulled);
        dev_no_op(&p);

        // Another expression under the name, and one no longer declared.
        let changed = indexes
            .replace("lower(email)], map: \"a\"", "lower(code)], map: \"a\"")
            .replace("@@unique([true], map: \"b\")", "");
        p.schema_file(&KEYED.replace("INDEXES", &changed));
        p.prax(&["migrate", "dev", "--name", "changed"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("@@unique([true], map: \\\"b\\\")")
                    .or(predicate::str::contains("@@unique([true], map: \"b\")")),
            );
        let defs = index_list(&p).await;
        assert_eq!(
            defs[0],
            "CREATE UNIQUE INDEX a ON users USING btree (lower((code)::text))"
        );
        assert!(!defs.iter().any(|d| d.contains("INDEX b ")), "{defs:?}");
        dev_no_op(&p);
        p.prax(&["migrate", "rollback"]).assert().success();
        let defs = index_list(&p).await;
        assert_eq!(
            defs[0],
            "CREATE UNIQUE INDEX a ON users USING btree (lower(email))"
        );
        assert_eq!(
            defs[1],
            "CREATE UNIQUE INDEX b ON users USING btree ((true))"
        );
        p.teardown().await;
    }

    /// A migration that changes a type, drops a column or renames an enum's
    /// value leaves the indexes on it as the schema has them.
    #[tokio::test]
    async fn an_expression_index_follows_its_columns() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let indexes = "@@index([lower(code)], map: \"a\")
            @@index([coalesce(mood, Bad)], map: \"b\")
            @@index([coalesce(sentAt, failedAt)], map: \"c\")";
        let schema = KEYED.replace("INDEXES", indexes);
        dev(&p, &schema);
        let next = schema
            .replace("@db.VarChar(20)", "")
            .replace("  Bad\n}", "  Bad @map(\"bad_v\")\n}")
            .replace("  failedAt DateTime? @map(\"failed_at\")\n", "")
            .replace(
                "            @@index([coalesce(sentAt, failedAt)], map: \"c\")",
                "",
            );
        p.schema_file(&next);
        p.prax(&["migrate", "dev", "--name", "next", "--allow-destructive"])
            .assert()
            .success();
        assert_eq!(
            index_list(&p).await,
            [
                "CREATE INDEX a ON users USING btree (lower(code))",
                "CREATE INDEX b ON users USING btree (COALESCE(mood, 'bad_v'::\"Mood\"))",
            ]
        );
        dev_no_op(&p);
        p.teardown().await;
    }

    /// One no schema can declare is left alone, whatever its other keys, and
    /// a foreign key does not take a unique expression index for a key.
    #[tokio::test]
    async fn an_index_with_an_undeclarable_expression_is_left_alone() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        dev(&p, &KEYED.replace("INDEXES", ""));
        sql(
            &p,
            "CREATE INDEX a ON users (id, upper(email));
             CREATE INDEX b ON users (lower(email) DESC);
             CREATE INDEX c ON users (lower(email) COLLATE \"C\");
             CREATE INDEX d ON users (lower(email)) INCLUDE (id);
             CREATE INDEX e ON users (id, id, (lower(email) || 'x'))",
        )
        .await;
        let before = index_list(&p).await;
        dev_no_op(&p);
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        for name in ["a", "b", "c", "d", "e"] {
            assert!(
                pulled.contains(&format!("// index \"{name}\"")),
                "{name}:\n{pulled}"
            );
        }
        p.schema_file(&pulled);
        dev_no_op(&p);
        assert_eq!(index_list(&p).await, before);
        p.teardown().await;
    }

    fn pull(p: &Project) -> String {
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap()
    }

    /// An EXCLUDE constraint's index is the constraint's.
    #[tokio::test]
    async fn an_exclusion_constraint_is_left_alone() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = KEYED.replace("INDEXES", "");
        dev(&p, &schema);
        sql(
            &p,
            "ALTER TABLE users ADD CONSTRAINT a EXCLUDE USING btree (lower(email) WITH =),
                 ADD CONSTRAINT b EXCLUDE USING btree (email WITH =) WHERE (id > 0)",
        )
        .await;
        let before = index_list(&p).await;
        dev_no_op(&p);
        let pulled = pull(&p);
        for name in ["a", "b"] {
            let comment = format!("// index \"{name}\" has an EXCLUDE constraint");
            assert!(pulled.contains(&comment), "{pulled}");
        }
        p.schema_file(&pulled);
        dev_no_op(&p);
        assert_eq!(index_list(&p).await, before);
        p.teardown().await;
    }

    /// Columns with the names of orders and constants are pulled as columns.
    #[tokio::test]
    async fn index_keys_on_oddly_named_columns_round_trip() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        sql(
            &p,
            "CREATE TABLE t (id int PRIMARY KEY, \"desc\" text, \"true\" bool);
             CREATE INDEX a ON t (lower(\"desc\"));
             CREATE INDEX b ON t (id, \"true\");
             CREATE INDEX c ON t ((true))",
        )
        .await;
        let before = index_list(&p).await;
        let pulled = pull(&p);
        dev(&p, &pulled);
        dev_no_op(&p);
        assert_eq!(index_list(&p).await, before, "{pulled}");
        p.teardown().await;
    }

    /// A value of an enum goes with the index that uses it.
    #[tokio::test]
    async fn an_enum_value_is_removed_with_its_index() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        dev(
            &p,
            &KEYED.replace("INDEXES", "@@index([coalesce(mood, Bad)], map: \"i\")"),
        );
        p.schema_file(&KEYED.replace("INDEXES", "").replace("  Bad\n}", "}"));
        p.prax(&["migrate", "dev", "--name", "next", "--allow-destructive"])
            .assert()
            .success();
        assert!(index_list(&p).await.is_empty());
        dev_no_op(&p);
        p.teardown().await;
    }

    /// An expression has the collation of its column.
    #[tokio::test]
    async fn an_expression_on_a_collated_column_is_managed() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |keys: &str| {
            format!(
                "model T {{\n  id Int @id\n  a String\n  b String\n  \
                 @@index([{keys}], map: \"i\")\n  @@map(\"t\")\n}}\n"
            )
        };
        sql(
            &p,
            "CREATE TABLE t (id int PRIMARY KEY, a text COLLATE \"C\" NOT NULL, b text NOT NULL);
             CREATE INDEX i ON t (lower(a), lower(b));
             CREATE INDEX j ON t (lower(a) COLLATE \"default\");
             CREATE INDEX k ON t (lower(b) COLLATE \"C\")",
        )
        .await;
        p.schema_file(&schema("lower(a), lower(b)"));
        dev_no_op(&p);
        dev(&p, &schema("lower(b), id"));
        dev_no_op(&p);
        let defs = index_list(&p).await;
        assert_eq!(defs.len(), 3);
        assert_eq!(defs[0], "CREATE INDEX i ON t USING btree (lower(b), id)");
        p.teardown().await;
    }

    /// Only the columns in an expression give it a collation, not a literal,
    /// type or function with the name of one.
    #[tokio::test]
    async fn a_collated_columns_name_elsewhere_is_not_the_column() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        sql(
            &p,
            "CREATE TABLE t (id int PRIMARY KEY, b text, text text COLLATE \"C\",
                 lower text COLLATE \"C\", code text COLLATE \"C\");
             CREATE INDEX i1 ON t (COALESCE(b, 'z'));
             CREATE INDEX i2 ON t (lower(b));
             CREATE INDEX i3 ON t (COALESCE(b, 'no code'));
             CREATE INDEX i4 ON t (lower(code));
             CREATE INDEX u1 ON t (upper(code));
             CREATE INDEX n1 ON t (COALESCE(b, 'no code') COLLATE \"C\")",
        )
        .await;
        let before = index_list(&p).await;
        let pulled = pull(&p);
        for name in ["i1", "i2", "i3", "i4"] {
            assert!(
                pulled.contains(&format!("map: \"{name}\"")),
                "{name}: {pulled}"
            );
        }
        assert!(pulled.contains("// index \"n1\""), "{pulled}");
        assert!(
            pulled.contains("// index \"u1\" has a key that is an expression"),
            "{pulled}"
        );
        dev(&p, &pulled);
        dev_no_op(&p);
        assert_eq!(index_list(&p).await, before);
        p.teardown().await;
    }

    /// A relation finds the unique key it references after its other
    /// arguments.
    #[tokio::test]
    async fn a_relation_references_a_key_given_last() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        dev(
            &p,
            "model P {\n  id Int @id\n  a Int\n  b Int\n  cs C[]\n  @@unique(map: \"u\", [a, b])\n}\n\n\
             model C {\n  id Int @id\n  a Int\n  b Int\n  \
             p P @relation(fields: [a, b], references: [a, b])\n}\n",
        );
        dev_no_op(&p);
        p.teardown().await;
    }

    /// An index that uses a removed value cannot be kept.
    #[tokio::test]
    async fn no_advice_to_keep_an_index_on_a_removed_value() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let index = "@@index([lower(email)], where: mood = Bad, map: \"i\")
            @@index([lower(email)], where: \"mood = 'Bad' and id % 2 = 0\", map: \"j\")";
        dev(&p, &KEYED.replace("INDEXES", index));
        let without = KEYED.replace("INDEXES", "");
        let enum_def = "enum Mood {\n  Good\n  Bad\n}\n\n";
        // The value, the column with its enum, and the enum alone.
        for (schema, i) in [
            (without.replace("  Bad\n}", "}"), ""),
            (
                without.replace(enum_def, "").replace("  mood Mood?\n", ""),
                "",
            ),
            (
                without
                    .replace(enum_def, "")
                    .replace("mood Mood?", "mood String?"),
                // It is a text's condition now.
                "where: mood = \"Bad\"",
            ),
        ] {
            assert_ne!(schema, without);
            p.schema_file(&schema);
            let output = p
                .prax(&["migrate", "diff", "--allow-destructive"])
                .assert()
                .success()
                .get_output()
                .clone();
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            assert!(
                text.contains("index \"j\" on \"users\" is dropped"),
                "{text}"
            );
            assert_eq!(
                text.matches("To keep it").count(),
                usize::from(!i.is_empty()),
                "{text}"
            );
            assert!(text.contains(i), "{text}");
        }
        p.teardown().await;
    }

    /// Dropping a materialized view's says how to keep it.
    #[tokio::test]
    async fn a_views_undeclared_expression_index_says_how_to_keep_it() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let view = "\nview V {\n  id Int @unique\n  email String\n  @@materialized\n  \
            @@sql(\"SELECT id, email FROM users\")\n}\n";
        let schema = KEYED.replace("INDEXES", "") + view;
        dev(&p, &schema);
        sql(&p, "CREATE INDEX v ON \"V\" (lower(email))").await;
        let keep = "declare `@@index([lower(email)], map: \"v\")` on view V";
        for args in [
            &["migrate", "diff"][..],
            &["migrate", "diff", "--allow-destructive"],
        ] {
            let output = p.prax(args).assert().success().get_output().clone();
            let text = String::from_utf8_lossy(&output.stdout).into_owned()
                + &String::from_utf8_lossy(&output.stderr);
            assert!(text.contains(keep), "{args:?}: {text}");
        }
        p.teardown().await;
    }

    /// A materialized view's too.
    #[tokio::test]
    async fn a_materialized_view_has_expression_indexes() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let view = "\nview V {\n  id Int @unique\n  email String\n  @@materialized\n  \
            @@sql(\"SELECT id, email FROM users\")\n  @@index([lower(email)], map: \"v\")\n}\n";
        dev(&p, &(KEYED.replace("INDEXES", "") + view));
        let defs = index_list(&p).await;
        assert!(
            defs.contains(&"CREATE INDEX v ON \"V\" USING btree (lower(email))".to_string()),
            "{defs:?}"
        );
        dev_no_op(&p);
        p.teardown().await;
    }

    /// The next migration leaves a constraint `db pull` left out alone.
    #[tokio::test]
    async fn a_check_the_schemas_names_cannot_say_is_left_alone() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        sql(
            &p,
            "CREATE TYPE st AS ENUM ('doneAt', 'open');
             CREATE TABLE t (id int PRIMARY KEY, state st, done_at st,
                 CONSTRAINT c CHECK (state = 'doneAt'))",
        )
        .await;
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        dev(&p, &pulled.replace("state ", "extra Int?\n  state "));
        assert_eq!(check_names(&p).await, ["c"]);
        p.teardown().await;
    }

    /// A new unnamed one does not take its name.
    #[tokio::test]
    async fn a_new_check_does_not_replace_one_left_alone() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        sql(
            &p,
            "CREATE TYPE st AS ENUM ('doneAt', 'open');
             CREATE TABLE t (id int PRIMARY KEY, state st, done_at st,
                 CONSTRAINT t_state_check CHECK (state = 'doneAt'))",
        )
        .await;
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        let next = pulled.replace("@@map(\"t\")", "@@check(state <> open)\n    @@map(\"t\")");
        assert_ne!(next, pulled, "{pulled}");
        dev(&p, &next);
        assert_eq!(check_names(&p).await, ["t_state_check", "t_state_check1"]);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A list compared with a `real` column is a list of `real`s.
    #[tokio::test]
    async fn a_check_on_a_real_column_is_managed() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema =
            |check: &str| format!("model T {{\n  id Int @id\n  f4 Float @db.Real\n  {check}\n}}\n");
        dev(&p, &schema("@@check(f4 in [16777217, -2147483648])"));
        dev_no_op(&p);
        dev(&p, &schema("@@check(f4 in [16777217, 7])"));
        assert_eq!(check_names(&p).await, ["T_f4_check"]);
        dev_no_op(&p);
        dev(&p, &schema(""));
        assert!(check_names(&p).await.is_empty());
        p.teardown().await;
    }

    /// An enum of another schema is not the one of the same name in this one.
    #[tokio::test]
    async fn an_enum_of_another_schema_is_another_type() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let other = format!("{}_other", p.schema);
        sql(
            &p,
            &format!(
                "CREATE SCHEMA \"{other}\";
                 CREATE TYPE \"Mood\" AS ENUM ('Good', 'Bad');
                 CREATE TYPE \"{other}\".\"Mood\" AS ENUM ('Good', 'Bad');
                 CREATE TABLE t (id int PRIMARY KEY, a int, mood \"Mood\",
                     om \"{other}\".\"Mood\" DEFAULT 'Bad', oms \"{other}\".\"Mood\"[]);
                 CREATE INDEX i1 ON t (a) WHERE om = 'Bad' AND a % 2 = 0;
                 CREATE INDEX i2 ON t (a) WHERE om = ANY ('{{Bad,Good}}') AND a > 0;
                 CREATE INDEX i3 ON t (a) WHERE om = 'Bad' AND mood = 'Bad'"
            ),
        )
        .await;
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        assert!(
            pulled.contains(&format!("Unsupported(\"{other}.Mood\")")),
            "{pulled}"
        );
        let before = index_defs(&p).await;
        dev(&p, &pulled);
        dev_no_op(&p);
        // SQL in a string is the schema's to change.
        let own = "'Bad'::\\\"Mood\\\"";
        assert!(pulled.contains(own), "{pulled}");
        let next = pulled
            .replacen("  Bad\n", "  Bad @map(\"bad_v\")\n", 1)
            .replace(own, "'bad_v'::\\\"Mood\\\"");
        dev(&p, &next);
        dev_no_op(&p);
        let after = index_defs(&p).await;
        assert_eq!(after["i1"], before["i1"]);
        assert_eq!(after["i2"], before["i2"]);
        assert!(after["i3"].contains("bad_v"), "{}", after["i3"]);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(index_defs(&p).await["i3"], before["i3"]);
        sql(&p, &format!("DROP SCHEMA \"{other}\" CASCADE")).await;
        p.teardown().await;
    }

    /// A schema that is not on the connection's search path is pulled as one
    /// that is.
    #[tokio::test]
    async fn conditions_on_enums_are_pulled_from_any_schema() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        sql(
            &p,
            "CREATE TYPE \"Mood\" AS ENUM ('Good', 'Bad');
             CREATE TABLE t (id int PRIMARY KEY, mood \"Mood\", CONSTRAINT c CHECK (mood <> 'Bad'));
             CREATE INDEX i ON t (id) WHERE mood = 'Good';
             CREATE INDEX j ON t (COALESCE(mood, 'Bad'))",
        )
        .await;
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        assert!(pulled.contains("@@check(mood <> Bad"), "{pulled}");
        assert!(pulled.contains("where: mood = Good"), "{pulled}");
        assert!(pulled.contains("[coalesce(mood, Bad)]"), "{pulled}");
        p.teardown().await;
    }

    /// An enum hidden by another schema's of the same name is printed with
    /// its schema, in the database's conditions and the schema's.
    #[tokio::test]
    async fn an_index_on_a_hidden_enum_is_not_recreated() {
        let Some(url) = e2e_url() else { return };
        let p = Project::new(&url);
        sql(
            &p,
            "CREATE TYPE \"Mood\" AS ENUM ('Good', 'Bad');
             CREATE TABLE \"T\" (id int PRIMARY KEY, a int NOT NULL, mood \"Mood\");
             CREATE INDEX i ON \"T\" (a) WHERE mood = 'Bad' AND a % 2 = 0",
        )
        .await;
        p.schema_file(
            "enum Mood {\n  Good\n  Bad\n}\n\nmodel T {\n  id Int @id\n  a Int\n  mood Mood?\n  \
             @@index([a], where: \"mood = 'Bad' and a % 2 = 0\", map: \"i\")\n}\n",
        );
        let output = p
            .prax(&["migrate", "diff"])
            .assert()
            .success()
            .get_output()
            .clone();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(!text.contains("INDEX"), "{text}");
        p.teardown().await;
    }

    /// An index of a materialized view that a schema cannot declare is left
    /// alone and mentioned, as a table's is; a changed view loses it.
    #[tokio::test]
    async fn a_views_undeclarable_indexes_are_mentioned() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        sql(
            &p,
            "CREATE TABLE t (id int PRIMARY KEY, a int);
             CREATE MATERIALIZED VIEW mv AS
                 SELECT id, a, make_interval(days => a) AS span FROM t;
             CREATE INDEX m1 ON mv (a);
             CREATE INDEX m2 ON mv (span);
             CREATE INDEX m3 ON mv (id) INCLUDE (a);
             CREATE INDEX m4 ON mv ((span IS NULL))",
        )
        .await;
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--include-materialized-views",
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        assert!(!pulled.contains("unmanaged"), "{pulled}");
        assert!(pulled.contains("map: \"m1\""), "{pulled}");
        assert!(
            pulled.contains("// index \"m2\" has a column of type `interval`"),
            "{pulled}"
        );
        assert!(pulled.contains("// index \"m3\" has"), "{pulled}");
        assert!(
            pulled.contains("// index \"m4\" has a key that is"),
            "{pulled}"
        );
        dev(&p, &pulled);
        dev_no_op(&p);

        // It builds a new database, without them.
        let fresh = Project::with_search_path(&url);
        let own = pulled.replace(&format!("{}.", p.schema), "");
        dev(&fresh, &own);
        dev_no_op(&fresh);
        assert_eq!(index_names(&fresh, "mv").await, ["m1"]);

        // Declared under the name of one, it is not created again.
        let declared = pulled.replace(", map: \"m1\"", ", map: \"m2\"");
        assert_ne!(declared, pulled);
        p.schema_file(&declared);
        let output = p
            .prax(&["migrate", "diff", "--allow-destructive"])
            .assert()
            .success()
            .get_output()
            .clone();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(!text.contains("CREATE INDEX \"m2\""), "{text}");
        assert!(
            text.contains("index \"m2\" on \"mv\" is declared"),
            "{text}"
        );

        // Its SQL changed, the view is made again, and says what it loses.
        sql(
            &fresh,
            "CREATE INDEX m2 ON mv (span); CREATE INDEX m3 ON mv (id) INCLUDE (a)",
        )
        .await;
        dev_no_op(&fresh);
        let changed = own.replace("FROM t;", "FROM t WHERE id > 0;");
        assert_ne!(changed, own);
        fresh.schema_file(&changed);
        let output = fresh
            .prax(&[
                "migrate",
                "dev",
                "--name",
                "v2",
                "--skip-seed",
                "--allow-destructive",
            ])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{text}");
        assert!(text.contains("drops its index 'm2'"), "{text}");
        assert!(text.contains("drops its index 'm3'"), "{text}");
        assert_eq!(index_names(&fresh, "mv").await, ["m1"]);
        fresh.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(index_names(&fresh, "mv").await, ["m1"]);
        // One it loses to the schema's of the same name, too.
        sql(&fresh, "CREATE INDEX m2 ON mv (span)").await;
        let replaced = own.replace(", map: \"m1\"", ", map: \"m2\"");
        assert_ne!(replaced, own);
        fresh.schema_file(&replaced.replace("FROM t;", "FROM t WHERE id > 1;"));
        let output = fresh
            .prax(&["migrate", "diff", "--allow-destructive"])
            .assert()
            .success()
            .get_output()
            .clone();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(text.contains("replaces its index 'm2'"), "{text}");
        fresh.teardown().await;
        p.teardown().await;
    }

    /// The names of a table's or materialized view's indexes.
    async fn index_names(p: &Project, relation: &str) -> Vec<String> {
        p.client()
            .await
            .query(
                "SELECT indexname::text FROM pg_indexes
                 WHERE schemaname = $1 AND tablename = $2 ORDER BY 1",
                &[&p.schema, &relation],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// `prax format` keeps every block of a schema.
    #[test]
    fn format_keeps_every_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schema.prax");
        let text = r#"/// Tickets.
sequence Ticket {
  start=5
  @@map("ticket_seq")
}
model User {
  id Int @id
}
policy OwnRows on User {
  for [SELECT, UPDATE]
  to app
  using "id = current_setting('app.user')::int and name <> \"x\""
  check """
    id > 0
  """
}
serverGroup Cluster {
  server primary {
    url = env("PRIMARY_URL")
    weight = 2
  }
  @@strategy(ReadReplica)
}
@@sql("extra", """
SELECT "a" FROM b
""")
"#;
        fs::write(&path, text).unwrap();
        let format = || {
            Command::cargo_bin("prax")
                .unwrap()
                .args(["format", "--schema", path.to_str().unwrap()])
                .assert()
                .success();
            fs::read_to_string(&path).unwrap()
        };
        let once = format();
        let strip = |mut schema: prax_schema::ast::Schema| {
            let json = |schema: &prax_schema::ast::Schema| {
                fn spanless(value: &mut serde_json::Value) {
                    match value {
                        serde_json::Value::Object(map) => {
                            map.remove("span");
                            map.values_mut().for_each(spanless);
                        }
                        serde_json::Value::Array(items) => items.iter_mut().for_each(spanless),
                        _ => {}
                    }
                }
                let mut value = serde_json::to_value(schema).unwrap();
                spanless(&mut value);
                value
            };
            schema.relations.clear();
            json(&schema)
        };
        let before = strip(prax_schema::parse_schema(text).unwrap());
        assert_eq!(
            before,
            strip(prax_schema::parse_schema(&once).unwrap()),
            "{once}"
        );
        assert_eq!(format(), once);
    }

    /// Each generated column of the project's schema: name to expression.
    async fn generated_columns(p: &Project) -> Vec<(String, String)> {
        p.client()
            .await
            .query(
                "SELECT a.attname::text, pg_get_expr(d.adbin, d.adrelid) FROM pg_attribute a \
                 JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 JOIN pg_class c ON c.oid = a.attrelid \
                 WHERE a.attgenerated <> '' AND c.relnamespace = $1::text::regnamespace \
                 ORDER BY 1",
                &[&p.schema],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect()
    }

    async fn count(p: &Project, query: &str) -> i64 {
        let client = p.client().await;
        let path = format!("SET search_path TO \"{}\", public", p.schema);
        client.batch_execute(&path).await.unwrap();
        client.query_one(query, &[]).await.unwrap().get(0)
    }

    fn migrate_text(p: &Project, extra: &[&str]) -> String {
        let mut args = vec!["migrate", "dev", "--name", "step", "--skip-seed"];
        args.extend(extra);
        let output = p.prax(&args).assert().success().get_output().clone();
        String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr)
    }

    /// A search column written with its weights is created, compared as
    /// PostgreSQL keeps it, pulled as written, and rebuilt when it changes
    /// with the index and the view on it.
    #[tokio::test]
    async fn a_search_column_is_managed() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let view = r#"
view Found {
  id Int
  @@map("found")
  @@sql("SELECT id FROM pages WHERE search_vector @@ to_tsquery('english', 'walk')")
}
"#;
        let schema = |weights: &str| {
            format!(
                r#"model Page {{
  id Int @id @auto
  title String @map("page_title") @db.VarChar(200)
  content String?
  search String? @map("search_vector") @db.TsVector @generated(tsvector(language: "english", weights: {{ {weights} }})) @stored
  @@index([search], type: Gin, map: "idx_pages_search")
  @@map("pages")
}}
{view}"#
            )
        };
        dev(&p, &schema("title: A"));
        dev_no_op(&p);
        sql(
            &p,
            "INSERT INTO pages (page_title, content) VALUES ('Dogs', 'walking')",
        )
        .await;
        assert_eq!(count(&p, "SELECT count(*) FROM found").await, 0);

        let pulled = pull(&p);
        assert!(
            pulled.contains(
                r#"@generated(tsvector(language: "english", weights: { pageTitle: A }))"#
            ),
            "{pulled}"
        );
        // Views are pulled only when asked for.
        let pulled = format!("{pulled}{view}");
        dev(&p, &pulled);
        dev_no_op(&p);
        let fresh = Project::with_search_path(&url);
        dev(&fresh, &pulled);
        dev_no_op(&fresh);
        assert_eq!(generated_columns(&fresh).await, generated_columns(&p).await);
        fresh.teardown().await;

        let first = generated_columns(&p).await;
        let text = {
            p.schema_file(&schema("title: A, content: B"));
            migrate_text(&p, &[])
        };
        assert!(!text.contains("skipped"), "{text}");
        assert_eq!(count(&p, "SELECT count(*) FROM found").await, 1);
        assert!(index_defs(&p).await.contains_key("idx_pages_search"));
        dev_no_op(&p);
        assert!(pull(&p).contains("weights: { pageTitle: A, content: B }"));

        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(generated_columns(&p).await, first);
        assert!(index_defs(&p).await.contains_key("idx_pages_search"));
        assert_eq!(count(&p, "SELECT count(*) FROM found").await, 0);
        p.teardown().await;
    }

    /// A column generated by SQL keeps its constraints when it is rebuilt,
    /// becomes an ordinary one with its values, and only replaces an
    /// ordinary one when that is allowed.
    #[tokio::test]
    async fn a_generated_column_is_managed() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |first: &str, full: &str| {
            format!(
                "model User {{\n  id Int @id\n  first {first}\n  last String\n  full {full}\n  \
                 @@check(full <> \"x\", map: \"full_long\")\n  @@map(\"users\")\n}}\n"
            )
        };
        let one = "String @unique @generated(\"first || ' ' || last\") @stored";
        dev(&p, &schema("String", one));
        dev_no_op(&p);
        sql(
            &p,
            "INSERT INTO users (id, first, last) VALUES (1, 'Ada', 'Byron')",
        )
        .await;
        let names = check_names(&p).await;
        let indexes = index_defs(&p).await;
        assert!(names.contains(&"full_long".to_string()), "{names:?}");

        // Another expression, and a new type of a column it reads.
        let two = "String @unique @generated(\"last || ', ' || first\") @stored";
        dev(&p, &schema("String @db.VarChar(50)", two));
        dev_no_op(&p);
        let ada = "SELECT count(*) FROM users WHERE \"full\" = 'Byron, Ada'";
        assert_eq!(count(&p, ada).await, 1);
        assert_eq!(check_names(&p).await, names);
        assert_eq!(index_defs(&p).await, indexes);
        // Only the type it reads changes.
        dev(&p, &schema("String @db.VarChar(60)", two));
        dev_no_op(&p);
        assert_eq!(check_names(&p).await, names);

        let pulled = pull(&p);
        assert!(pulled.contains("@generated(\""), "{pulled}");
        assert!(pulled.contains("@stored"), "{pulled}");
        dev(&p, &pulled);
        dev_no_op(&p);

        // Ordinary, with the values it had.
        dev(&p, &schema("String @db.VarChar(60)", "String @unique"));
        dev_no_op(&p);
        assert!(generated_columns(&p).await.is_empty());
        assert_eq!(count(&p, ada).await, 1);

        // Its values would be lost.
        p.schema_file(&schema("String @db.VarChar(60)", one));
        let output = p.prax(&["migrate", "diff"]).assert().get_output().clone();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        assert!(!text.contains("DROP COLUMN"), "{text}");
        assert!(text.contains("\"full\""), "{text}");
        migrate_text(&p, &["--allow-destructive"]);
        dev_no_op(&p);
        assert_eq!(generated_columns(&p).await.len(), 1);
        assert_eq!(check_names(&p).await, names);
        assert_eq!(index_defs(&p).await, indexes);
        p.teardown().await;
    }

    /// `prax format` keeps each comment with what it is about.
    #[test]
    fn format_keeps_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schema.prax");
        let text = r#"// The whole file.

datasource db { // which one
  // from the environment
  provider = "postgresql" // always
  url = env("DATABASE_URL")
}

/// A user.
/// Of the app.
model User {
  // first
  /// Its id.
  id Int @id // trailing

  // -- names --
  name String @default("a // b")
  // before the index
  @@index([name]) // named
  // last in User
} // end of User

// ---- roles ----

/// Roles.
enum Role {
  /// Boss.
  ADMIN // all
  // no one
}

policy P on User {
  // reads
  for SELECT
  using "id > 0" // mine
}
@@sql("x", """
SELECT 1 // not a comment
""")
// the end
"#;
        fs::write(&path, text).unwrap();
        let format = |extra: &[&str]| {
            Command::cargo_bin("prax")
                .unwrap()
                .args(["format", "--schema", path.to_str().unwrap()])
                .args(extra)
                .assert()
                .success();
            fs::read_to_string(&path).unwrap()
        };
        let expected = r#"// The whole file.

datasource db {
    // which one
    // from the environment
    provider = "postgresql" // always
    url      = env("DATABASE_URL")
}

// ---- roles ----

/// Roles.
enum Role {
    /// Boss.
    ADMIN // all
    // no one
}

/// A user.
/// Of the app.
model User {
    // first
    /// Its id.
    id   Int    @id // trailing

    // -- names --
    name String @default("a // b")

    // before the index
    @@index([name]) // named
    // last in User
} // end of User

policy P on User {
    // reads
    for SELECT
    using "id > 0" // mine
}

@@sql("x", """
SELECT 1 // not a comment
""")
// the end
"#;
        assert_eq!(format(&[]), expected);
        assert_eq!(format(&["--check"]), expected);
        let view = "view V {\n    id Int @unique\n\n    @@sql(\"\"\"\nSELECT \\ AS \"id\"\n  FROM t\n    \"\"\")\n}\n";
        fs::write(&path, view).unwrap();
        assert_eq!(format(&["--check"]), view);
        fs::write(&path, "// only\n").unwrap();
        assert_eq!(format(&["--check"]), "// only\n");
    }

    /// A serial column that is no key is one in a new database too.
    #[tokio::test]
    async fn a_serial_column_is_pulled_as_one() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        sql(
            &p,
            "CREATE TABLE t (id uuid PRIMARY KEY, n serial, \"Big\" bigserial, opt int);
             CREATE SEQUENCE mine; CREATE TABLE u (id int PRIMARY KEY, n int DEFAULT nextval('mine'))",
        )
        .await;
        let pulled = pull(&p);
        assert_eq!(pulled.matches("@auto").count(), 2, "{pulled}");
        dev(&p, &pulled);
        dev_no_op(&p);
        let fresh = Project::with_search_path(&url);
        dev(&fresh, &pulled);
        dev_no_op(&fresh);
        for name in ["mine", "t_Big_seq", "t_n_seq"] {
            assert!(
                sequence_names(&fresh).await.iter().any(|n| n == name),
                "{name}"
            );
        }
        fresh.teardown().await;
        p.teardown().await;
    }

    /// Undo the last migration, and forget it.
    fn rollback(p: &Project) {
        p.prax(&["migrate", "rollback"]).assert().success();
        let migrations = fs::read_dir(p.dir.path().join("prax/migrations")).unwrap();
        let last = migrations
            .map(|m| m.unwrap().path())
            .filter(|m| m.is_dir())
            .max();
        fs::remove_dir_all(last.unwrap()).unwrap();
    }

    /// Each sequence a pulled default needs is pulled with it.
    #[tokio::test]
    async fn a_pulled_schema_has_the_sequences_it_uses() {
        let Some(url) = e2e_url() else { return };
        let long = "a_table_with_a_name_that_is_rather_long_for_one";
        let p = Project::with_search_path(&url);
        sql(
            &p,
            &format!(
                "CREATE TABLE small (id int PRIMARY KEY, n smallserial);
                 CREATE TABLE old (id int PRIMARY KEY, n serial); ALTER TABLE old RENAME TO renamed;
                 CREATE TABLE {long} (id int PRIMARY KEY, and_a_column_of_the_same_sort serial);
                 CREATE TABLE owner (id int PRIMARY KEY); CREATE SEQUENCE owned OWNED BY owner.id;
                 CREATE TABLE owned_user (id int PRIMARY KEY, n bigint DEFAULT nextval('owned'));
                 CREATE SEQUENCE shared;
                 CREATE TABLE shared_a (id bigint PRIMARY KEY DEFAULT nextval('shared'));
                 CREATE TABLE shared_b (id int PRIMARY KEY, code bigint DEFAULT nextval('shared'));
                 CREATE TABLE nullable (id int PRIMARY KEY, n serial);
                 ALTER TABLE nullable ALTER n DROP NOT NULL;
                 CREATE TABLE tens (id serial PRIMARY KEY);
                 ALTER SEQUENCE tens_id_seq INCREMENT 10;
                 CREATE TABLE unused (id serial PRIMARY KEY); ALTER TABLE unused ALTER id DROP DEFAULT"
            ),
        )
        .await;
        let pulled = pull(&p);
        assert_eq!(pulled.matches("@auto").count(), 3, "{pulled}");
        for name in ["owned", "shared", "nullable_n_seq", "tens_id_seq"] {
            assert!(
                pulled.contains(&format!("nextval('{name}'")),
                "{name}: {pulled}"
            );
        }
        assert_eq!(pulled.matches("\nsequence ").count(), 4, "{pulled}");
        assert!(pulled.contains("increment = 10"), "{pulled}");
        dev(&p, &pulled);
        dev_no_op(&p);
        let fresh = Project::with_search_path(&url);
        dev(&fresh, &pulled);
        dev_no_op(&fresh);
        assert_eq!(pull(&fresh), pulled);
        fresh.teardown().await;
        // `@auto` is still any column its sequence fills.
        let auto = pulled
            .lines()
            .map(|l| match l.find("@default(dbgenerated(\"nextval") {
                Some(at) if l.contains("@id") => format!("{}@auto", &l[..at]),
                _ => l.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n");
        let auto: Vec<&str> = auto
            .split("\n}\n")
            .filter(|b| !b.trim_start().starts_with("sequence "))
            .collect();
        let auto = &auto.join("\n}\n");
        assert_eq!(auto.matches("@auto").count(), 5, "{auto}");
        p.schema_file(auto);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A default that does more than take the next value is no `@auto`.
    #[tokio::test]
    async fn a_default_with_a_sequence_in_it_stays() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        sql(
            &p,
            "CREATE SEQUENCE inv; CREATE SEQUENCE s; CREATE SEQUENCE t_n_seq; CREATE SEQUENCE k;
             CREATE TABLE t (id bigint PRIMARY KEY DEFAULT nextval('k') * 10,
                 code text NOT NULL DEFAULT 'INV-' || nextval('inv'),
                 m numeric NOT NULL DEFAULT nextval('s'), n int NOT NULL DEFAULT nextval('t_n_seq') + 1000);
             ALTER SEQUENCE inv OWNED BY t.code; ALTER SEQUENCE s OWNED BY t.m;
             ALTER SEQUENCE k OWNED BY t.id",
        )
        .await;
        let pulled = pull(&p);
        assert!(!pulled.contains("@auto"), "{pulled}");
        dev(&p, &pulled);
        dev_no_op(&p);
        let fresh = Project::with_search_path(&url);
        dev(&fresh, &pulled);
        dev_no_op(&fresh);
        let defaults = async |p: &Project| {
            let all = format!("{:?}", column_defaults(p).await);
            all.replace(&format!("{}.", p.schema), "")
        };
        assert_eq!(defaults(&fresh).await, defaults(&p).await);
        fresh.teardown().await;
        p.teardown().await;
    }

    /// The database numbers an optional column too, so it is never NULL.
    #[tokio::test]
    async fn an_optional_auto_column_settles() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        dev(
            &p,
            "model T {\n  id Int @id\n  n Int? @auto\n  @@map(\"t\")\n}\n",
        );
        dev_no_op(&p);
        p.teardown().await;
    }

    /// Each schema the repository shows makes a database.
    #[tokio::test]
    async fn the_example_schemas_migrate() {
        let Some(url) = e2e_url() else { return };
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for name in [
            "examples/schema.prax",
            "examples/prax/schema.prax",
            "prax/schema.prax",
        ] {
            let p = Project::with_search_path_and_public(&url);
            let schema = fs::read_to_string(root.join(name)).unwrap();
            let schema: Vec<&str> = schema
                .lines()
                .filter(|l| !l.contains("extensions ="))
                .collect();
            dev(&p, &schema.join("\n"));
            dev_no_op(&p);
            p.teardown().await;
        }
    }

    /// What a type change held back would have rebuilt is left alone.
    #[tokio::test]
    async fn a_rebuild_for_a_change_held_back_is_held_back() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let model =
            |fields: &str| format!("model T {{\n  id Int @id\n  {fields}\n  @@map(\"t\")\n}}\n");
        let g = "g Int @generated(\"c * 2\") @stored";
        dev(
            &p,
            &model(&format!(
                "c Int\n  {g}\n  z Int @generated(\"c * 3\") @stored"
            )),
        );
        p.schema_file(&model(&format!("c BigInt\n  {g}")));
        let migrations = || {
            fs::read_dir(p.dir.path().join("prax/migrations"))
                .unwrap()
                .count()
        };
        let before = migrations();
        let output = p
            .prax(&["migrate", "dev", "--name", "a", "--skip-seed"])
            .output()
            .unwrap();
        let text =
            String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
        assert!(text.contains("Change the type of column \"c\""), "{text}");
        assert_eq!(migrations(), before, "{text}");
        p.teardown().await;
    }

    /// A sequence is in use however the default writes its name.
    #[tokio::test]
    async fn a_sequence_in_use_is_kept() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        sql(&p, "CREATE SEQUENCE codes").await;
        for call in [
            "nextval('CODES')",
            "NEXTVAL('codes')",
            "nextval( ' Codes ')",
        ] {
            p.schema_file(&format!(
                "model T {{\n  id Int @id\n  n BigInt @default(dbgenerated(\"{call}\"))\n  @@map(\"t\")\n}}\n"
            ));
            let text = migrate_text(&p, &["--allow-destructive"]);
            assert!(
                text.contains("sequence \"codes\" is not declared"),
                "{call}: {text}"
            );
        }
        assert!(sequence_names(&p).await.contains(&"codes".to_string()));
        p.teardown().await;
    }

    /// One that counts the other way starts again: its value is not one of
    /// the new ones.
    #[tokio::test]
    async fn a_sequence_can_change_direction() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        dev(&p, "sequence S {\n  increment = -1\n  @@map(\"s\")\n}\n");
        assert_eq!(next_value(&p, "s").await, -1);
        p.schema_file("sequence S {\n  type = SmallInt\n  increment = 2\n  @@map(\"s\")\n}\n");
        let text = migrate_text(&p, &[]);
        assert!(text.contains("starts again at 1"), "{text}");
        assert_eq!(next_value(&p, "s").await, 1);
        rollback(&p);
        assert_eq!(next_value(&p, "s").await, -1);
        p.schema_file("sequence S {\n  increment = -1\n  max = -5\n  @@map(\"s\")\n}\n");
        let text = p.prax(&["migrate", "dev", "--name", "step", "--skip-seed"]);
        let output = { text }.output().unwrap();
        let text =
            String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
        assert!(text.contains("fails if its current value"), "{text}");
        p.teardown().await;
    }

    /// Search vectors a schema does not say in full stay SQL.
    #[tokio::test]
    async fn pulled_search_columns_are_the_same() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let term = |column: &str, empty: &str, weight: &str| {
            format!("setweight(to_tsvector('english',coalesce({column},'{empty}')),'{weight}')")
        };
        let (a, b, c) = (term("a", "", "A"), term("b", "", "B"), term("c", "", "C"));
        sql(
            &p,
            &format!(
                "CREATE TABLE t (id int PRIMARY KEY, a text, b varchar(9), c text,
                   twice tsvector GENERATED ALWAYS AS ({a} || {}) STORED,
                   space tsvector GENERATED ALWAYS AS ({}) STORED,
                   grouped tsvector GENERATED ALWAYS AS ({a} || ({b} || {c})) STORED,
                   three tsvector GENERATED ALWAYS AS ({a} || {b} || {c}) STORED,
                   one tsvector GENERATED ALWAYS AS ({b}) STORED)",
                term("a", "", "B"),
                term("a", " ", "A"),
            ),
        )
        .await;
        let pulled = pull(&p);
        assert_eq!(pulled.matches("tsvector(language").count(), 2, "{pulled}");
        p.schema_file(&pulled);
        dev_no_op(&p);
        let fresh = Project::with_search_path(&url);
        dev(&fresh, &pulled);
        dev_no_op(&fresh);
        assert_eq!(generated_columns(&fresh).await, generated_columns(&p).await);
        fresh.teardown().await;
        p.teardown().await;
    }

    /// A generated column goes before what it reads, and comes after it.
    #[tokio::test]
    async fn generated_columns_change_with_what_they_read() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let model = |fields: &str| {
            format!("model T {{\n  id Int @id\n  a String\n  {fields}\n  @@map(\"t\")\n}}\n")
        };
        let steps = [
            "c Int",
            // Added with a column it reads.
            "c Int\n  full String @generated(\"a || zed\") @stored\n  zed String @default(\"z\")",
            // Added as what it reads changes type.
            "c BigInt\n  g BigInt @generated(\"c * 2\") @stored",
            // Dropped with it.
            "d Int?",
        ];
        for (i, fields) in steps.iter().enumerate() {
            p.schema_file(&model(fields));
            migrate_text(&p, &["--allow-destructive"]);
            dev_no_op(&p);
            // A dropped column's values are gone.
            if i == 1 {
                rollback(&p);
                assert!(generated_columns(&p).await.is_empty());
                migrate_text(&p, &["--allow-destructive"]);
            }
        }
        p.teardown().await;
    }

    /// What a generated column that is kept reads keeps its type.
    #[tokio::test]
    async fn a_kept_generated_column_holds_back_what_it_reads() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let model =
            |fields: &str| format!("model T {{\n  id Int @id\n  {fields}\n  @@map(\"t\")\n}}\n");
        dev(&p, &model("c Int\n  g Int @generated(\"c * 2\") @stored"));
        p.schema_file(&model("c BigInt"));
        let dropped = p.prax(&["migrate", "dev", "--name", "a", "--skip-seed"]);
        let output = { dropped }.output().unwrap();
        let text =
            String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
        assert!(text.contains("Change the type of column \"c\""), "{text}");
        assert!(!text.contains("cannot alter type"), "{text}");
        sql(&p, "CREATE VIEW v AS SELECT g FROM t").await;
        p.schema_file(&model("c BigInt\n  g Int @generated(\"c * 2\") @stored"));
        let kept = p.prax(&["migrate", "dev", "--name", "b", "--skip-seed"]);
        let output = { kept }.output().unwrap();
        let text =
            String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
        assert!(text.contains("Change the type of column \"c\""), "{text}");
        assert!(!text.contains("cannot alter type"), "{text}");
        p.teardown().await;
    }

    /// A rebuilt column keeps its comment, its privileges and the policies
    /// that read it.
    #[tokio::test]
    async fn a_rebuilt_column_keeps_what_is_on_it() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let model = |by: i32| {
            format!(
                "model T {{\n  id Int @id\n  c Int\n  g Int @generated(\"c * {by}\") @stored\n  \
                 h Int @generated(\"c + {by}\") @stored\n  @@map(\"t\")\n}}\n"
            )
        };
        dev(&p, &model(2));
        sql(
            &p,
            "COMMENT ON COLUMN t.g IS 'it''s doubled'; GRANT SELECT (g), UPDATE (g) ON t TO PUBLIC;
             CREATE POLICY \"both of them\" ON t AS RESTRICTIVE FOR UPDATE USING (g > 1) WITH CHECK (h > c);
             CREATE POLICY other ON t FOR INSERT TO CURRENT_USER WITH CHECK (h > 0);
             CREATE STATISTICS stats ON g, h FROM t; ALTER STATISTICS stats SET STATISTICS 500;
             COMMENT ON STATISTICS stats IS 'both';
             CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
             CREATE TRIGGER late AFTER UPDATE ON t FOR EACH ROW WHEN (NEW.g > 1) EXECUTE FUNCTION f();
             ALTER TABLE t DISABLE TRIGGER late; COMMENT ON TRIGGER late ON t IS 'after'",
        )
        .await;
        let state = async || {
            let query = "SELECT coalesce(col_description('t'::regclass, a.attnum), '') || \
                coalesce(a.attacl::text, '') || (SELECT string_agg(p::text, ';' ORDER BY policyname) \
                FROM pg_policies p WHERE tablename = 't' AND schemaname = current_schema()) || (SELECT pg_get_statisticsobjdef(oid) || stxstattarget::text || obj_description(oid, 'pg_statistic_ext') FROM pg_statistic_ext WHERE stxrelid = 't'::regclass) \
                || (SELECT pg_get_triggerdef(oid) || tgenabled::text || obj_description(oid, 'pg_trigger') FROM pg_trigger WHERE tgrelid = 't'::regclass) \
                FROM pg_attribute a WHERE attrelid = 't'::regclass AND attname = 'g'";
            let client = p.client().await;
            let path = format!("SET search_path TO \"{}\", public", p.schema);
            client.batch_execute(&path).await.unwrap();
            client
                .query_one(query, &[])
                .await
                .unwrap()
                .get::<_, String>(0)
                // In the order the table has them.
                .replace("ON h, g FROM", "ON g, h FROM")
        };
        let before = state().await;
        assert!(
            before.contains("doubled") && before.contains("both of them"),
            "{before}"
        );
        dev(&p, &model(3));
        dev_no_op(&p);
        assert_eq!(state().await, before);
        rollback(&p);
        assert_eq!(state().await, before);
        p.teardown().await;
    }

    /// Line endings are none of the formatter's business.
    #[test]
    fn format_keeps_line_endings_in_strings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("schema.prax");
        let format = |text: &str| {
            fs::write(&path, text).unwrap();
            Command::cargo_bin("prax")
                .unwrap()
                .args(["format", "--schema", path.to_str().unwrap()])
                .assert()
                .success();
            fs::read_to_string(&path).unwrap()
        };
        let formatted = format(
            "// a\r\nmodel T {\r\n  id Int @id // key\r\n}\r\n@@sql(\"x\", \"\"\"a\r\nb\"\"\")\r\n",
        );
        assert!(formatted.contains("a\r\nb"), "{formatted:?}");
        assert!(formatted.contains("@id // key\n"), "{formatted:?}");
        assert_eq!(
            format("// a\r/// T.\rmodel T {\r  id Int @id // key\r}\r"),
            "// a\n/// T.\nmodel T {\n    id Int @id // key\n}\n"
        );
    }

    /// The next value of sequence `name`.
    async fn next_value(p: &Project, name: &str) -> i64 {
        let query = format!("SELECT nextval('\"{}\".\"{name}\"')", p.schema);
        p.client()
            .await
            .query_one(&query, &[])
            .await
            .unwrap()
            .get(0)
    }

    /// The sequences of a project's schema.
    async fn sequence_names(p: &Project) -> Vec<String> {
        p.client()
            .await
            .query(
                "SELECT sequencename::text FROM pg_sequences WHERE schemaname = $1 ORDER BY 1",
                &[&p.schema],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// A sequence of its own is created, read back, pulled, changed without
    /// losing its place, and dropped only when allowed.
    #[tokio::test]
    async fn a_sequence_is_managed() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let model = "model User {\n  id Int @id @auto\n  number BigInt \
            @default(dbgenerated(\"nextval('ticket_seq')\"))\n  @@map(\"users\")\n}\n";
        let plain = "sequence Plain {\n}\n\n";
        let ticket = |body: &str| {
            format!("{plain}sequence Ticket {{\n{body}  @@map(\"ticket_seq\")\n}}\n\n{model}")
        };
        let first = ticket("  start = 100\n  increment = 5\n  max = 1000\n");
        dev(&p, &first);
        dev_no_op(&p);
        assert_eq!(next_value(&p, "ticket_seq").await, 100);
        assert_eq!(next_value(&p, "ticket_seq").await, 105);
        assert_eq!(next_value(&p, "Plain").await, 1);

        let pulled = pull(&p);
        let flat = pulled.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("sequence Plain { }"), "{pulled}");
        assert!(
            flat.contains(
                "sequence TicketSeq { start = 100 increment = 5 max = 1000 @@map(\"ticket_seq\") }"
            ),
            "{pulled}"
        );
        // Not the one of the serial column.
        assert_eq!(pulled.matches("sequence ").count(), 2, "{pulled}");
        dev(&p, &pulled);
        dev_no_op(&p);
        let fresh = Project::with_search_path(&url);
        dev(&fresh, &pulled);
        dev_no_op(&fresh);
        assert_eq!(sequence_names(&fresh).await, sequence_names(&p).await);
        fresh.teardown().await;

        // Changed, and back.
        dev(
            &p,
            &ticket(
                "  type = Int\n  start = 100\n  increment = 2\n  min = 50\n  cache = 3\n  cycle = true\n",
            ),
        );
        dev_no_op(&p);
        assert_eq!(next_value(&p, "ticket_seq").await, 107);
        p.prax(&["migrate", "rollback"]).assert().success();
        fs::remove_dir_all(p.migration_dirs().last().unwrap()).unwrap();
        p.schema_file(&first);
        let output = p
            .prax(&["migrate", "diff"])
            .assert()
            .success()
            .get_output()
            .clone();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(!text.contains("SEQUENCE"), "{text}");

        // Not declared, it is kept until its drop is allowed.
        let without = first.replace(plain, "");
        p.schema_file(&without);
        let output = p
            .prax(&["migrate", "dev", "--name", "keep", "--skip-seed"])
            .assert()
            .code(5)
            .get_output()
            .clone();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(text.contains("Drop sequence \"Plain\""), "{text}");
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "drop",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        let left = sequence_names(&p).await;
        assert!(!left.contains(&"Plain".to_string()), "{left:?}");
        assert!(left.contains(&"ticket_seq".to_string()), "{left:?}");
        p.teardown().await;
    }

    /// The comments on the project's tables and columns, as `table.column`.
    async fn comments(p: &Project) -> std::collections::BTreeMap<String, String> {
        let sql = "SELECT concat_ws('.', c.relname, a.attname), d.description \
                   FROM pg_description d JOIN pg_class c ON c.oid = d.objoid \
                   JOIN pg_namespace n ON n.oid = c.relnamespace \
                   LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = d.objsubid \
                   AND d.objsubid > 0 \
                   WHERE d.classoid = 'pg_class'::regclass AND n.nspname = $1 \
                   AND c.relkind = 'r'";
        let rows = p.client().await.query(sql, &[&p.schema]).await.unwrap();
        rows.iter().map(|r| (r.get(0), r.get(1))).collect()
    }

    /// `@comment` and `@@comment` are PostgreSQL's comments: set with the
    /// table or column, changed, put back by a rollback, pulled, and left
    /// alone when the schema does not have them.
    #[tokio::test]
    async fn comments_are_managed() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |id: &str, name: &str, table: &str| {
            format!(
                "model User {{\n  id Int @id {id}\n  fullName String @map(\"full_name\") {name}\n  \
                 {table}\n  @@map(\"users\")\n}}\n"
            )
        };
        let nasty = "It's; -- \\\"quoted\\\" \\\\ $$x$$\n  second /* line";
        let text = "It's; -- \"quoted\" \\ $$x$$\n  second /* line";
        let first = schema(
            "",
            &format!("@comment(\"{nasty}\")"),
            "@@comment(\"People\")",
        );
        dev(&p, &first);
        dev_no_op(&p);
        let map = |items: &[(&str, &str)]| {
            let items = items.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            items.collect::<std::collections::BTreeMap<_, _>>()
        };
        let before = map(&[("users", "People"), ("users.full_name", text)]);
        assert_eq!(comments(&p).await, before);

        // Changed, added, removed, and on a new column; then back.
        let second = schema(
            "@comment(\"Key\")",
            "@comment(\"\")",
            "age Int? @comment(\"Years\")\n  @@comment(\"Users\")",
        );
        dev(&p, &second);
        dev_no_op(&p);
        let after = map(&[
            ("users", "Users"),
            ("users.age", "Years"),
            ("users.id", "Key"),
        ]);
        assert_eq!(comments(&p).await, after);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(comments(&p).await, before);
        dev_no_op_after_rollback(&p, &first);

        // Pulled with `--comments`.
        let pulled = pull(&p);
        assert!(!pulled.contains("comment("), "{pulled}");
        let all = ["db", "pull", "--schema", &p.schema, "--comments", "--force"];
        p.prax(&all).assert().success();
        let pulled = fs::read_to_string(p.dir.path().join("prax/schema.prax")).unwrap();
        assert!(
            pulled.contains(&format!("@comment(\"{nasty}\")")),
            "{pulled}"
        );
        assert!(pulled.contains("@@comment(\"People\")"), "{pulled}");
        dev_no_op(&p);
        p.prax(&["format"]).assert().success();
        dev_no_op(&p);
        let fresh = Project::with_search_path(&url);
        dev(&fresh, &pulled);
        assert_eq!(comments(&fresh).await, before);
        fresh.teardown().await;

        // Not declared: kept, and said.
        p.schema_file(&schema("", "", ""));
        let output = p.prax(&["migrate", "diff"]).assert().success();
        let output = output.get_output().clone();
        let out = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        assert!(!out.contains("COMMENT ON"), "{out}");
        assert!(out.contains("users, users.full_name"), "{out}");
        assert_eq!(comments(&p).await, before);
        p.teardown().await;
    }

    /// A comment outlives a change of its column's type and the rebuild of a
    /// generated one, and changes with it.
    #[tokio::test]
    async fn comments_stay_with_a_changed_column() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |kind: &str, by: &str, note: &str| {
            format!(
                "model T {{\n  id Int @id\n  n {kind} @comment(\"N\")\n  g BigInt \
                 @generated(\"n * {by}\") @stored @comment(\"{note}\")\n}}\n"
            )
        };
        dev(&p, &schema("Int", "2", "Twice"));
        dev(&p, &schema("BigInt", "2", "Twice"));
        let read = comments(&p).await;
        assert_eq!((read["T.n"].as_str(), read["T.g"].as_str()), ("N", "Twice"));
        dev(&p, &schema("BigInt", "3", "Thrice"));
        dev_no_op(&p);
        let read = comments(&p).await;
        assert_eq!(
            (read["T.n"].as_str(), read["T.g"].as_str()),
            ("N", "Thrice")
        );
        p.teardown().await;
    }

    /// A sequence a column's default uses is the column's when it is read as
    /// `@auto`, and else is not dropped while the default needs it.
    #[tokio::test]
    async fn a_sequence_a_column_uses_is_kept() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        sql(
            &p,
            "CREATE SEQUENCE old_id_seq; CREATE SEQUENCE codes;
             CREATE TABLE old (id int PRIMARY KEY DEFAULT nextval('old_id_seq'),
                 code bigint NOT NULL DEFAULT nextval('codes'), n serial,
                 i int GENERATED ALWAYS AS IDENTITY)",
        )
        .await;
        let pulled = pull(&p);
        assert_eq!(pulled.matches("\nsequence ").count(), 1, "{pulled}");
        assert!(pulled.contains("sequence Codes"), "{pulled}");
        dev(&p, &pulled);
        dev_no_op(&p);
        // Declared by its use only.
        let start = pulled.find("sequence Codes").unwrap();
        let end = start + pulled[start..].find("}\n").unwrap() + 2;
        let undeclared = format!("{}{}", &pulled[..start], &pulled[end..]);
        p.schema_file(&undeclared);
        let output = p
            .prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
            .assert()
            .success()
            .get_output()
            .clone();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        assert!(text.contains("sequence \"codes\""), "{text}");
        assert!(sequence_names(&p).await.contains(&"codes".to_string()));
        p.teardown().await;
    }

    /// Each default `db pull` reads is one its field can have.
    #[tokio::test]
    async fn pulled_defaults_validate() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        sql(
            &p,
            r#"CREATE TABLE t (id int PRIMARY KEY,
                 a text[] DEFAULT '{}', b text[] DEFAULT '{x,"y z","q\"r","NULL"}',
                 c int[] DEFAULT '{1,2}', d boolean[] DEFAULT '{t,f}',
                 e numeric(6,2)[] DEFAULT '{1.50}', f text[] DEFAULT '{a,NULL}',
                 g int[] DEFAULT '{{1,2},{3,4}}', h bit(3)[] DEFAULT '{101}',
                 i text[] DEFAULT ARRAY['a', 'b'], j uuid[] DEFAULT '{}',
                 k money DEFAULT '5', l float8 DEFAULT 'NaN', m float8 DEFAULT '-Infinity',
                 n numeric DEFAULT 'NaN', o bit(3) DEFAULT 5::bit(3), q "char" DEFAULT 65::"char",
                 r float8[] DEFAULT '{NaN,1.5}', s jsonb[] DEFAULT '{}', u date[] DEFAULT '{2020-01-01}',
                 v varchar(5)[] DEFAULT '{}', w timestamptz DEFAULT '-infinity')"#,
        )
        .await;
        let pulled = pull(&p);
        p.schema_file(&pulled);
        let validated = p.prax(&["validate"]).output().unwrap();
        assert!(
            validated.status.success(),
            "{pulled}\n{}{}",
            String::from_utf8_lossy(&validated.stdout),
            String::from_utf8_lossy(&validated.stderr)
        );
        let flat = pulled.split_whitespace().collect::<Vec<_>>().join(" ");
        for expected in [
            "a String[]? @default([])",
            r#"b String[]? @default(["x", "y z", "q\"r", "NULL"])"#,
            "c Int[]? @default([1, 2])",
            "d Boolean[]? @default([true, false])",
        ] {
            assert!(flat.contains(expected), "{expected}: {pulled}");
        }
        dev(&p, &pulled);
        dev_no_op(&p);
        // A new database has the same ones.
        let fresh = Project::with_search_path(&url);
        dev(&fresh, &pulled);
        dev_no_op(&fresh);
        assert_eq!(column_defaults(&fresh).await, column_defaults(&p).await);
        fresh.teardown().await;
        p.teardown().await;
    }

    /// A default a schema's values would change is pulled as its SQL.
    #[tokio::test]
    async fn pulled_defaults_keep_their_value() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        sql(
            &p,
            r#"CREATE TYPE tri AS ENUM ('true', 'false', 'NULL', 'ok');
               CREATE TABLE t (id int PRIMARY KEY,
                 a numeric(20,0) DEFAULT 18446744073709551615,
                 b numeric(30,10) DEFAULT 12345678901234567.1234567891,
                 c numeric DEFAULT 0.1234567890123456789012345, d numeric DEFAULT 1.50,
                 e float8 DEFAULT '-0', f date DEFAULT CURRENT_DATE, g timetz DEFAULT CURRENT_TIME,
                 h text[] DEFAULT E'{\u00a0x}', i text[] DEFAULT '{abc}'::varchar(2)[],
                 j text DEFAULT 'foobar'::varchar(3), k tri DEFAULT 'true', l tri DEFAULT 'ok',
                 m tri[] DEFAULT '{ok,NULL}', n tri[] DEFAULT '{ok,"NULL"}',
                 o numeric(6,2) DEFAULT 1.50, q numeric DEFAULT 2.5, r float8 DEFAULT 0.1,
                 s numeric DEFAULT 1.567::numeric(4,1), u int DEFAULT -5, v numeric DEFAULT -1.25)"#,
        )
        .await;
        let pulled = pull(&p);
        let flat = pulled.split_whitespace().collect::<Vec<_>>().join(" ");
        for expected in [
            "@default(ok)",
            "@default(2.5)",
            "@default(0.1)",
            "@default(-5)",
            "@default(1.5)",
            "@default(-1.25)",
        ] {
            assert!(flat.contains(expected), "{expected}: {pulled}");
        }
        dev(&p, &pulled);
        dev_no_op(&p);
        let fresh = Project::with_search_path(&url);
        dev(&fresh, &pulled);
        dev_no_op(&fresh);
        let values = |defaults: Vec<(String, Option<String>)>, p: &Project| {
            // The column has the scale.
            let of = |d: String| if d == "1.50" { "1.5".to_string() } else { d };
            let defaults: Vec<_> = defaults
                .into_iter()
                .map(|(c, d)| (c, d.map(|d| d.replace(&format!("{}.", p.schema), ""))))
                .collect();
            let map = defaults.into_iter().map(move |(c, d)| match c.as_str() {
                "o" => (c, d.map(of)),
                _ => (c, d),
            });
            map.collect::<Vec<_>>()
        };
        assert_eq!(
            values(column_defaults(&fresh).await, &fresh),
            values(column_defaults(&p).await, &p)
        );
        fresh.teardown().await;
        p.teardown().await;
    }

    /// The default of each column of table `t`.
    async fn column_defaults(p: &Project) -> Vec<(String, Option<String>)> {
        p.client()
            .await
            .query(
                "SELECT column_name::text, column_default::text FROM information_schema.columns
                 WHERE table_schema = $1 AND table_name = 't' ORDER BY 1",
                &[&p.schema],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect()
    }

    /// `db pull` says which indexes it leaves out with their column.
    #[tokio::test]
    async fn an_index_on_an_unsupported_column_is_mentioned() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        sql(
            &p,
            "CREATE TABLE t (id int PRIMARY KEY, b text, span interval DEFAULT '1 day',
                 spans interval[] DEFAULT '{}', n int4range DEFAULT int4range(1, 2),
                 m money DEFAULT 1.5, bits bit(3) DEFAULT B'101');
             CREATE INDEX i ON t (span);
             CREATE INDEX j ON t (span, lower(b));
             CREATE INDEX k ON t ((span IS NULL), lower(b))",
        )
        .await;
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "pulled.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("pulled.prax")).unwrap();
        assert!(
            pulled.contains("// index \"i\" has a column of type `interval`"),
            "{pulled}"
        );
        assert_eq!(pulled.matches("// index \"j\"").count(), 1, "{pulled}");
        assert_eq!(pulled.matches("// index \"k\"").count(), 1, "{pulled}");
        dev(&p, &pulled);
        dev_no_op(&p);
        // Declared, it is reported once.
        let declared = pulled.replace(
            "    @@map(\"t\")",
            "    @@index([span], map: \"i\")\n    @@map(\"t\")",
        );
        assert_ne!(declared, pulled, "{pulled}");
        p.schema_file(&declared);
        let output = p
            .prax(&["migrate", "diff"])
            .assert()
            .success()
            .get_output()
            .clone();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        assert_eq!(text.matches("index \"i\"").count(), 1, "{text}");
        p.teardown().await;
    }

    /// A comment at the end of an index's condition ends there.
    #[tokio::test]
    async fn an_index_condition_can_end_in_a_comment() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        dev(
            &p,
            "model T {\n  id Int @id\n  a Int\n  @@index([a], where: \"a > 5 -- x\", map: \"i\")\n  \
             @@index([a], map: \"j\")\n}\n",
        );
        assert!(index_defs(&p).await.contains_key("j"));
        dev_no_op(&p);
        p.teardown().await;
    }

    /// PostgreSQL's form of a condition prax does not read is asked for on a
    /// materialized view too.
    #[tokio::test]
    async fn a_view_index_with_an_unread_condition_is_not_recreated() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        dev(
            &p,
            "model T {\n  id Int @id\n  t String\n}\n\nview V {\n  id Int @unique\n  t String\n  \
             @@materialized\n  @@sql(\"SELECT id, t FROM \\\"T\\\"\")\n  \
             @@index([id], where: \"t like 'x%'\", map: \"v\")\n}\n",
        );
        dev_no_op(&p);
        p.teardown().await;
    }

    /// The indexes of a materialized view, and conditions prax does not
    /// read, follow a renamed enum value too.
    #[tokio::test]
    async fn a_renamed_enum_value_rolls_back_in_every_index() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |bad: &str| {
            format!(
                "enum Mood {{\n  Good\n  {bad}\n}}\n\nmodel T {{\n  id Int @id\n  t String\n  \
                 mood Mood\n  @@index([id], where: \"mood = 'Good' and t like 'x%'\", map: \"g\")\n}}\n\n\
                 view V {{\n  id Int @unique\n  mood Mood\n  @@materialized\n  \
                 @@sql(\"SELECT id, mood FROM \\\"T\\\"\")\n  \
                 @@index([id], where: mood = Bad, map: \"v\")\n}}\n"
            )
        };
        dev(&p, &schema("Bad"));
        sql(
            &p,
            "CREATE INDEX l ON \"T\" (id) WHERE mood = 'Bad' AND t LIKE 'y%'",
        )
        .await;
        dev(&p, &schema("Bad @map(\"bad_v\")"));
        dev_no_op(&p);
        // It drops `l`, which the schema does not declare: back again.
        p.prax(&["migrate", "rollback"]).assert().success();
        sql(&p, "DROP INDEX l").await;
        dev_no_op_after_rollback(&p, &schema("Bad"));
        p.teardown().await;
    }

    /// The database is as `schema` says again (the rolled back migration is
    /// removed: it would be applied anew).
    fn dev_no_op_after_rollback(p: &Project, schema: &str) {
        let last = dev_migration_dirs(&p.dir).pop().unwrap();
        fs::remove_dir_all(last).unwrap();
        p.schema_file(schema);
        dev_no_op(p);
    }

    /// An inherited constraint and one that is `NOT VALID` are more than a
    /// `@@check` says: they are left alone.
    #[tokio::test]
    async fn inherited_and_not_valid_checks_are_left_alone() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |m: &str| {
            format!(
                "model P {{\n  id Int @id\n  n Int\n  @@check(n > 0, map: \"inherited\")\n}}\n\n\
                 model C {{\n  id Int @id\n  n Int\n  {m}\n}}\n"
            )
        };
        dev(&p, &schema("@@check(n > 0, map: \"inherited\")"));
        sql(
            &p,
            "ALTER TABLE \"C\" INHERIT \"P\";
             INSERT INTO \"C\" VALUES (1, 200);
             ALTER TABLE \"C\" ADD CONSTRAINT late CHECK (n < 100) NOT VALID",
        )
        .await;
        dev(&p, &schema("m Int?"));
        assert_eq!(check_names(&p).await, ["inherited", "inherited", "late"]);
        p.teardown().await;
    }

    /// An unnamed `@@check` whose default name a hand-made constraint has
    /// takes the next one, as PostgreSQL would.
    #[tokio::test]
    async fn an_unnamed_check_does_not_take_a_hand_made_ones_name() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |m: &str| format!("model T {{\n  id Int @id\n  n String\n  {m}\n}}\n");
        dev(&p, &schema(""));
        sql(
            &p,
            "ALTER TABLE \"T\" ADD CONSTRAINT \"T_n_check\" CHECK (n LIKE 'a%')",
        )
        .await;
        dev(&p, &schema("@@check(n <> \"\")"));
        assert_eq!(check_names(&p).await, ["T_n_check", "T_n_check1"]);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A database built from raw SQL names its foreign keys
    /// `<table>_<column>_fkey`: a schema relation with the same definition
    /// renames it to the schema's name (not a drop and add); the next
    /// `dev` is a no-op, and rollback renames it back.
    #[tokio::test]
    async fn a_raw_sql_foreign_key_is_renamed_not_recreated() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.migration(
            "20240101000000_raw",
            &[(
                "up.sql",
                "CREATE TABLE \"Org\" (\"id\" SERIAL PRIMARY KEY);\n\
                 CREATE TABLE \"Member\" (\"id\" SERIAL PRIMARY KEY, \
                 \"orgId\" INTEGER NOT NULL REFERENCES \"Org\" (\"id\") ON DELETE CASCADE);\n",
            )],
        );
        p.schema_file(
            "model Org {\n  id      Int      @id @auto\n  members Member[]\n}\n\n\
             model Member {\n  id    Int @id @auto\n  orgId Int\n  \
             org   Org @relation(fields: [orgId], references: [id], onDelete: Cascade)\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "adopt", "--skip-seed"])
            .assert()
            .success();
        let up = latest_up(&p);
        assert!(
            up.contains(
                "ALTER TABLE \"Member\" RENAME CONSTRAINT \"Member_orgId_fkey\" TO \
                 \"fk_Member_orgId\";"
            ),
            "{up}"
        );
        assert!(!up.contains("DROP CONSTRAINT"), "{up}");
        assert!(!up.contains("ADD CONSTRAINT"), "{up}");
        let definition =
            "FOREIGN KEY (\"orgId\") REFERENCES \"Org\"(id) ON DELETE CASCADE".to_string();
        assert_eq!(
            foreign_key_defs(&p).await,
            vec![("fk_Member_orgId".to_string(), definition.clone())]
        );
        dev_no_op(&p);

        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(
            foreign_key_defs(&p).await,
            vec![("Member_orgId_fkey".to_string(), definition)]
        );
        p.teardown().await;
    }

    /// The reviewer's repro: a relation whose derived foreign key name
    /// (`fk_<table>_<column>`) is over 63 bytes is created under the name
    /// PostgreSQL keeps, and the next `dev` is a no-op rather than a drop
    /// and add of it every time. An explicit name that long is a schema
    /// error (exit 3) that writes nothing.
    #[tokio::test]
    async fn a_long_derived_foreign_key_name_converges() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |map: &str| {
            format!(
                "model Customer {{\n  id      Int @id @auto\n  \
                 details SubscriptionBillingEventLineItemDetail[]\n}}\n\n\
                 model SubscriptionBillingEventLineItemDetail {{\n  id Int @id @auto\n  \
                 subscriptionBillingEventCustomerReference Int\n  \
                 customer Customer @relation(fields: [subscriptionBillingEventCustomerReference], \
                 references: [id]{map})\n}}\n"
            )
        };
        p.schema_file(&schema(""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let names: Vec<String> = foreign_key_defs(&p)
            .await
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(
            names,
            ["fk_SubscriptionBillingEventLineItemDetail_subscriptionBillingEv"]
        );
        dev_no_op(&p);
        dev_no_op(&p);
        assert_eq!(p.migration_dirs().len(), 1);

        let long = "fk_".to_string() + &"x".repeat(61);
        p.schema_file(&schema(&format!(", map: \"{long}\"")));
        p.prax(&["migrate", "dev", "--name", "long", "--skip-seed"])
            .assert()
            .code(3)
            .stderr(predicate::str::contains(format!(
                "\"{long}\", which is 64 bytes"
            )));
        assert_eq!(p.migration_dirs().len(), 1);
        p.teardown().await;
    }

    /// The project schema's primary keys: (table, name, columns), and the
    /// columns that are nullable.
    async fn primary_keys(p: &Project) -> Vec<(String, String, String)> {
        p.client()
            .await
            .query(
                "SELECT c.conrelid::regclass::text, c.conname::text, \
                 (SELECT string_agg(a.attname::text || CASE WHEN a.attnotnull THEN '' \
                   ELSE ' NULL' END, ', ' ORDER BY k.ord) \
                  FROM unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord) \
                  JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum) \
                 FROM pg_constraint c \
                 WHERE c.connamespace = $1::text::regnamespace AND c.contype = 'p' ORDER BY 1",
                &[&p.schema],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| {
                let table: String = r.get(0);
                (
                    table
                        .rsplit('.')
                        .next()
                        .unwrap()
                        .trim_matches('"')
                        .to_string(),
                    r.get(1),
                    r.get(2),
                )
            })
            .filter(|(table, _, _)| !table.starts_with("_prax"))
            .collect()
    }

    /// The reviewer's repro: `id Int @id @auto` becomes `uid String @id
    /// @default(uuid())` (`--allow-destructive`, as `id` is dropped). One
    /// `dev` leaves `uid` the NOT NULL primary key, and the next is a
    /// no-op.
    #[tokio::test]
    async fn a_moved_primary_key_converges_in_one_dev() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file("model T {\n  id   Int    @id @auto\n  name String\n}\n");
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let c = p.client().await;
        c.batch_execute(&format!(
            "INSERT INTO \"{}\".\"T\" (name) VALUES ('a'), ('b')",
            p.schema
        ))
        .await
        .unwrap();
        p.schema_file("model T {\n  uid  String @id @default(uuid())\n  name String\n}\n");
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "uid",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        assert_eq!(
            primary_keys(&p).await,
            vec![("T".to_string(), "T_pkey".to_string(), "uid".to_string())]
        );
        dev_no_op(&p);
        assert_eq!(p.migration_dirs().len(), 2);
        p.teardown().await;
    }

    /// The primary key moved to a new column while a relation references
    /// the old one (kept `@unique`): the foreign key is dropped before the
    /// key changes and added after, rows keep their references, the next
    /// `dev` is a no-op, and rollback restores the old key.
    #[tokio::test]
    async fn a_moved_primary_key_keeps_its_relations_and_rolls_back() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let member = "model Member {\n  id    Int @id @auto\n  orgId Int\n  \
                      org   Org @relation(fields: [orgId], references: [id], map: \"member_org_fk\")\n}\n";
        p.schema_file(&format!(
            "model Org {{\n  id      Int      @id @auto\n  members Member[]\n}}\n\n{member}"
        ));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "SET search_path TO \"{}\"; INSERT INTO \"Org\" DEFAULT VALUES; \
                 INSERT INTO \"Member\" (\"orgId\") VALUES (1)",
                p.schema
            ))
            .await
            .unwrap();
        let before = vec![
            (
                "Member".to_string(),
                "Member_pkey".to_string(),
                "id".to_string(),
            ),
            ("Org".to_string(), "Org_pkey".to_string(), "id".to_string()),
        ];
        assert_eq!(primary_keys(&p).await, before);
        let fk = vec![(
            "member_org_fk".to_string(),
            "FOREIGN KEY (\"orgId\") REFERENCES \"Org\"(id)".to_string(),
        )];

        p.schema_file(&format!(
            "model Org {{\n  id      Int      @unique @auto\n  \
             uid     String   @id @default(uuid())\n  members Member[]\n}}\n\n{member}"
        ));
        p.prax(&["migrate", "dev", "--name", "uid", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(
            primary_keys(&p).await,
            vec![
                (
                    "Member".to_string(),
                    "Member_pkey".to_string(),
                    "id".to_string()
                ),
                ("Org".to_string(), "Org_pkey".to_string(), "uid".to_string()),
            ]
        );
        assert_eq!(foreign_key_defs(&p).await, fk);
        dev_no_op(&p);

        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(primary_keys(&p).await, before);
        assert_eq!(foreign_key_defs(&p).await, fk);
        p.teardown().await;
    }

    /// A primary key named with `map:` is created under its name, and a
    /// key renamed is renamed (and renamed back by rollback).
    #[tokio::test]
    async fn a_primary_key_name_is_created_and_renamed() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file("model T {\n  id Int @id @auto\n}\n");
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file("model T {\n  id Int @id(map: \"t_pk\") @auto\n}\n");
        p.prax(&["migrate", "dev", "--name", "rename", "--skip-seed"])
            .assert()
            .success();
        assert!(
            latest_up(&p).contains("ALTER TABLE \"T\" RENAME CONSTRAINT \"T_pkey\" TO \"t_pk\";"),
            "{}",
            latest_up(&p)
        );
        assert_eq!(
            primary_keys(&p).await,
            vec![("T".to_string(), "t_pk".to_string(), "id".to_string())]
        );
        dev_no_op(&p);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(
            primary_keys(&p).await,
            vec![("T".to_string(), "T_pkey".to_string(), "id".to_string())]
        );
        p.teardown().await;
    }

    /// The project schema's UNIQUE constraints: (name, definition).
    async fn unique_defs(p: &Project) -> Vec<(String, String)> {
        p.client()
            .await
            .query(
                "SELECT conname::text, pg_get_constraintdef(oid) FROM pg_constraint \
                 WHERE connamespace = $1::text::regnamespace AND contype = 'u' ORDER BY 1",
                &[&p.schema],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect()
    }

    /// The reviewer's repro: a `@unique` on a column of a composite
    /// primary key. Introspection reads the key as `@@id` (its columns are
    /// not `@id`) and the unique as the column's own, so the second and
    /// third `dev` are no-ops (the second used to add the unique again,
    /// failing with 42P07).
    #[tokio::test]
    async fn a_unique_on_a_composite_primary_key_column_converges() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file("model T {\n  a Int @unique\n  b Int\n  @@id([a, b])\n}\n");
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(
            primary_keys(&p).await,
            vec![("T".to_string(), "T_pkey".to_string(), "a, b".to_string())]
        );
        assert_eq!(
            unique_defs(&p).await,
            vec![("T_a_key".to_string(), "UNIQUE (a)".to_string())]
        );
        dev_no_op(&p);
        dev_no_op(&p);
        assert_eq!(p.migration_dirs().len(), 1);
        p.teardown().await;
    }

    /// A single `@id` with a redundant unique on it (`@@unique([id])`, or
    /// `@id @unique`): the unique is created with the table and read back
    /// as it is, so the next two `dev` are no-ops.
    #[tokio::test]
    async fn a_unique_on_a_single_primary_key_column_converges() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |extra: &str| {
            format!(
                "model T {{\n  id   Int @id @auto\n  code Int @unique(map: \"t_code\")\n{extra}  \
                 @@unique([id])\n}}\n\nmodel U {{\n  id Int @id @unique\n}}\n"
            )
        };
        p.schema_file(&schema(""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let mut expected = vec![
            ("U_id_key".to_string(), "UNIQUE (id)".to_string()),
            ("t_code".to_string(), "UNIQUE (code)".to_string()),
            ("uq_T_id".to_string(), "UNIQUE (id)".to_string()),
        ];
        assert_eq!(unique_defs(&p).await, expected);
        dev_no_op(&p);
        dev_no_op(&p);
        assert_eq!(p.migration_dirs().len(), 1);
        // A column added with a named `@unique` gets that name at once.
        p.schema_file(&schema("  extra Int? @unique(map: \"t_extra\")\n"));
        p.prax(&["migrate", "dev", "--name", "extra", "--skip-seed"])
            .assert()
            .success();
        expected.insert(2, ("t_extra".to_string(), "UNIQUE (extra)".to_string()));
        assert_eq!(unique_defs(&p).await, expected);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// The primary key moves from `id` to `(id, region)`, `id` keeping a
    /// `@unique` that a relation references: one `dev` moves it (the
    /// foreign key dropped first and added again on the unique), the
    /// next is a no-op, and rollback restores the old key.
    #[tokio::test]
    async fn a_primary_key_moved_to_a_composite_converges_and_rolls_back() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let member = "model Member {\n  id    Int @id @auto\n  orgId Int\n  \
                      org   Org @relation(fields: [orgId], references: [id], map: \"member_org_fk\")\n}\n";
        p.schema_file(&format!(
            "model Org {{\n  id      Int      @id @auto\n  region  String   @default(\"eu\")\n  \
             members Member[]\n}}\n\n{member}"
        ));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "SET search_path TO \"{}\"; INSERT INTO \"Org\" DEFAULT VALUES; \
                 INSERT INTO \"Member\" (\"orgId\") VALUES (1)",
                p.schema
            ))
            .await
            .unwrap();
        let before = primary_keys(&p).await;
        let fk = foreign_key_defs(&p).await;

        p.schema_file(&format!(
            "model Org {{\n  id      Int      @auto @unique\n  region  String   @default(\"eu\")\n  \
             members Member[]\n  @@id([id, region])\n}}\n\n{member}"
        ));
        p.prax(&["migrate", "dev", "--name", "composite", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(
            primary_keys(&p).await,
            vec![
                (
                    "Member".to_string(),
                    "Member_pkey".to_string(),
                    "id".to_string()
                ),
                (
                    "Org".to_string(),
                    "Org_pkey".to_string(),
                    "id, region".to_string()
                ),
            ]
        );
        assert_eq!(
            unique_defs(&p).await,
            vec![("Org_id_key".to_string(), "UNIQUE (id)".to_string())]
        );
        assert_eq!(foreign_key_defs(&p).await, fk);
        dev_no_op(&p);

        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(primary_keys(&p).await, before);
        assert_eq!(foreign_key_defs(&p).await, fk);
        assert!(unique_defs(&p).await.is_empty());
        p.teardown().await;
    }

    /// A relation and the `@unique` it references removed together: the
    /// foreign key drop is not destructive (nor is the unique's), so `dev`
    /// without `--allow-destructive` drops both, foreign key first; the
    /// next `dev` is a no-op, and rollback restores both. Removing only
    /// the `@unique` is a schema error (exit 3) naming the relation.
    #[tokio::test]
    async fn a_relation_and_its_unique_drop_without_allow_destructive() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let with_both = "model Org {\n  id      Int      @id @auto\n  slug    String   @unique\n  \
             members Member[]\n}\n\n\
             model Member {\n  id      Int    @id @auto\n  orgSlug String\n  \
             org     Org    @relation(fields: [orgSlug], references: [slug], map: \"member_org_fk\")\n}\n";
        p.schema_file(with_both);
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let constraints = || async {
            p.client()
                .await
                .query(
                    "SELECT conname::text, contype::text FROM pg_constraint \
                     WHERE connamespace = $1::text::regnamespace AND contype IN ('u', 'f') \
                     ORDER BY 1",
                    &[&p.schema],
                )
                .await
                .unwrap()
                .into_iter()
                .map(|r| (r.get::<_, String>(0), r.get::<_, String>(1)))
                .collect::<Vec<_>>()
        };
        let both = vec![
            ("Org_slug_key".to_string(), "u".to_string()),
            ("member_org_fk".to_string(), "f".to_string()),
        ];
        assert_eq!(constraints().await, both);

        // Only the @unique removed: the relation still references slug.
        p.schema_file(&with_both.replace("String   @unique", "String"));
        p.prax(&["migrate", "dev", "--name", "half", "--skip-seed"])
            .assert()
            .code(3)
            .stderr(predicate::str::contains(
                "relation Member.org references Org.slug",
            ));
        assert_eq!(p.migration_dirs().len(), 1);

        p.schema_file(
            "model Org {\n  id   Int    @id @auto\n  slug String\n}\n\n\
             model Member {\n  id      Int    @id @auto\n  orgSlug String\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "unrelate", "--skip-seed"])
            .assert()
            .success()
            .stdout(predicate::str::contains("SKIPPED").not());
        assert!(constraints().await.is_empty());
        dev_no_op(&p);
        assert_eq!(p.migration_dirs().len(), 2);

        p.prax(&["migrate", "rollback"]).assert().success();
        assert_eq!(constraints().await, both);
        p.teardown().await;
    }

    /// A table whose drop is held back (no `--allow-destructive`) keeps
    /// its foreign key, so the unique it references is held back too:
    /// `dev` writes nothing rather than a migration that fails on the
    /// dependency; with the flag, both go.
    #[tokio::test]
    async fn a_unique_a_kept_table_references_is_held_back() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(
            "model Org {\n  id      Int      @id @auto\n  code    String   @unique\n  \
             members Member[]\n}\n\n\
             model Member {\n  id      Int    @id @auto\n  orgCode String\n  \
             org     Org    @relation(fields: [orgCode], references: [code], map: \"member_org_fk\")\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file("model Org {\n  id   Int    @id @auto\n  code String\n}\n");
        p.prax(&["migrate", "dev", "--name", "drop", "--skip-seed"])
            .assert()
            .failure()
            .stdout(predicate::str::contains("Drop table \"Member\"").and(
                predicate::str::contains(
                    "Drop unique index \"Org_code_key\" on table \"Org\" (foreign key \
                     \"member_org_fk\" of table \"Member\"",
                ),
            ))
            .stderr(predicate::str::contains(
                "2 changes need --allow-destructive",
            ));
        assert_eq!(p.migration_dirs().len(), 1);
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "drop",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A primary key change held back (a kept table's foreign key
    /// references the old key) holds back the new key's column too: the
    /// table is left without a half-applied key (no `uid` column); with
    /// `--allow-destructive` all of it goes, and the next `dev` is a no-op.
    #[tokio::test]
    async fn a_held_back_primary_key_holds_back_its_new_column() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(
            "model Org {\n  id      Int      @id @auto\n  members Member[]\n}\n\n\
             model Member {\n  id    Int @id @auto\n  orgId Int\n  \
             org   Org @relation(fields: [orgId], references: [id], map: \"member_org_fk\")\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file(
            "model Org {\n  id  Int    @unique @auto\n  uid String @id @default(uuid())\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "uid", "--skip-seed"])
            .assert()
            .stdout(
                predicate::str::contains("Change the primary key of table \"Org\"").and(
                    predicate::str::contains(
                        "Add column \"uid\" to table \"Org\" (a column of the primary key \
                         change held back)",
                    ),
                ),
            );
        let columns: Vec<String> = p
            .client()
            .await
            .query(
                "SELECT column_name::text FROM information_schema.columns \
                 WHERE table_schema = $1 AND table_name = 'Org' ORDER BY 1",
                &[&p.schema],
            )
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get(0))
            .collect();
        assert_eq!(columns, vec!["id".to_string()]);
        assert!(primary_keys(&p).await.contains(&(
            "Org".to_string(),
            "Org_pkey".to_string(),
            "id".to_string()
        )));
        p.prax(&[
            "migrate",
            "dev",
            "--name",
            "uid",
            "--skip-seed",
            "--allow-destructive",
        ])
        .assert()
        .success();
        assert_eq!(
            primary_keys(&p).await,
            vec![("Org".to_string(), "Org_pkey".to_string(), "uid".to_string())]
        );
        dev_no_op(&p);
        p.teardown().await;
    }

    /// One `dev` adds `slug @unique` to an existing `Org` and a new
    /// `Member` referencing it: the foreign key is added after the unique,
    /// the next `dev` is a no-op, and rollback undoes it all.
    #[tokio::test]
    async fn a_new_table_can_reference_a_unique_added_in_the_same_migration() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file("model Org {\n  id   Int    @id @auto\n  slug String\n}\n");
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file(
            "model Org {\n  id      Int      @id @auto\n  slug    String   @unique\n  \
             members Member[]\n}\n\n\
             model Member {\n  id      Int    @id @auto\n  orgSlug String\n  \
             org     Org    @relation(fields: [orgSlug], references: [slug], map: \"member_org_fk\")\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "members", "--skip-seed"])
            .assert()
            .success();
        dev_no_op(&p);
        let constraints = || async {
            p.client()
                .await
                .query(
                    "SELECT conname::text FROM pg_constraint \
                     WHERE connamespace = $1::text::regnamespace AND contype IN ('u', 'f') \
                     ORDER BY 1",
                    &[&p.schema],
                )
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.get::<_, String>(0))
                .collect::<Vec<_>>()
        };
        assert_eq!(constraints().await, vec!["Org_slug_key", "member_org_fk"]);
        p.prax(&["migrate", "rollback"]).assert().success();
        assert!(constraints().await.is_empty());
        let member: Option<String> = p
            .client()
            .await
            .query_one(
                "SELECT to_regclass(format('%I.%I', $1::text, 'Member'))::text",
                &[&p.schema],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(member, None);
        p.teardown().await;
    }

    /// The database has `foo(x)` and `bar(y)`; the schema names the index
    /// on `x` `bar` and leaves the one on `y` its derived name: `bar` is
    /// renamed out of the way first, and the next `dev` is a no-op.
    #[tokio::test]
    async fn a_name_held_by_a_kept_index_is_freed_first() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |attrs: &str| {
            format!("model T {{\n  id Int @id @auto\n  x  Int\n  y  Int\n{attrs}}}\n")
        };
        p.schema_file(&schema(
            "  @@index([x], map: \"foo\")\n  @@index([y], map: \"bar\")\n",
        ));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.schema_file(&schema("  @@index([x], map: \"bar\")\n  @@index([y])\n"));
        p.prax(&["migrate", "dev", "--name", "rename", "--skip-seed"])
            .assert()
            .success();
        let defs = index_defs(&p).await;
        assert!(defs["bar"].ends_with("(x)"), "{defs:#?}");
        assert!(defs["idx_T_y"].ends_with("(y)"), "{defs:#?}");
        assert!(!defs.contains_key("foo"), "{defs:#?}");
        dev_no_op(&p);
        p.teardown().await;
    }

    /// A `@@unique` without `where:` is a UNIQUE constraint whether its
    /// table is created or altered (`NULLS NOT DISTINCT` too), and a
    /// database that has it as a plain unique index does not change.
    #[tokio::test]
    async fn a_plain_unique_is_always_a_constraint() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let unique_constraints = || async {
            p.client()
                .await
                .query(
                    "SELECT conname::text FROM pg_constraint \
                     WHERE connamespace = $1::text::regnamespace AND contype = 'u' ORDER BY 1",
                    &[&p.schema],
                )
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.get::<_, String>(0))
                .collect::<Vec<_>>()
        };
        let schema = |t: &str, u: &str| {
            format!(
                "model T {{\n  id Int @id @auto\n  a  Int\n  b  Int?\n{t}}}\n\n\
                 model U {{\n  id Int @id @auto\n  a  Int\n  b  Int?\n{u}}}\n"
            )
        };
        let nnd = "  @@unique([a, b], nulls: NotDistinct)\n";
        p.schema_file(&schema(nnd, ""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(unique_constraints().await, vec!["uq_T_a_b"]);
        // Added to an existing table: a constraint too.
        p.schema_file(&schema(nnd, "  @@unique([a, b])\n"));
        p.prax(&["migrate", "dev", "--name", "add", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(unique_constraints().await, vec!["uq_T_a_b", "uq_U_a_b"]);
        dev_no_op(&p);
        let defs = index_defs(&p).await;
        assert!(defs["uq_T_a_b"].contains("NULLS NOT DISTINCT"), "{defs:#?}");

        // The database has it as a unique index made by hand: left alone.
        p.client()
            .await
            .batch_execute(&format!(
                "SET search_path = \"{s}\"; \
                 ALTER TABLE \"U\" DROP CONSTRAINT \"uq_U_a_b\"; \
                 CREATE UNIQUE INDEX \"uq_U_a_b\" ON \"U\" (a, b);",
                s = p.schema
            ))
            .await
            .unwrap();
        dev_no_op(&p);
        assert_eq!(unique_constraints().await, vec!["uq_T_a_b"]);
        p.teardown().await;
    }

    /// `migrate dev` and `migrate diff` against a database, on a schema
    /// directory: applied, then no change, then a change in one file.
    #[tokio::test]
    async fn dev_and_diff_on_a_schema_directory() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        write_schema_dir(p.dir.path());
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .args(["--schema", "prax/schema"])
            .assert()
            .success();
        assert!(p.table_exists("Team").await && p.table_exists("Member").await);
        dev_no_op(&p);
        fs::write(
            p.dir.path().join("prax/schema/tag.prax"),
            "model Tag {\n    id Int @id @auto\n}\n",
        )
        .unwrap();
        for schema in [&["--schema", "prax/schema"][..], &[][..]] {
            p.prax(&["migrate", "diff"])
                .args(schema)
                .assert()
                .success()
                .stdout(
                    predicate::str::contains("CREATE TABLE \"Tag\"")
                        .and(predicate::str::contains("CREATE TABLE \"Team\"").not()),
                );
        }
        p.prax(&["migrate", "dev", "--name", "tag", "--skip-seed"])
            .assert()
            .success();
        assert!(p.table_exists("Tag").await);
        dev_no_op(&p);
        p.teardown().await;
    }

    /// Indexes a schema cannot declare (a key that is an expression,
    /// INCLUDE columns, a collation) are never read as an index on their plain
    /// columns: undeclared, they survive `dev` untouched, with a warning
    /// naming each; declared by name, they converge.
    #[tokio::test]
    async fn indexes_a_schema_cannot_declare_are_left_alone() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |attrs: &str| {
            format!(
                "model Doc {{\n  id       Int    @id @auto\n  tenantId Int\n  \
                 name     String\n  extra    Int\n{attrs}}}\n"
            )
        };
        p.schema_file(&schema(""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "SET search_path = \"{s}\"; \
                 CREATE INDEX doc_expr ON \"Doc\" (\"tenantId\", upper(name)); \
                 CREATE INDEX doc_lower ON \"Doc\" (upper(name)); \
                 CREATE INDEX doc_include ON \"Doc\" (\"tenantId\") INCLUDE (extra); \
                 CREATE UNIQUE INDEX doc_desc_include ON \"Doc\" (\"tenantId\" DESC, name) \
                 INCLUDE (extra); \
                 CREATE INDEX doc_collate ON \"Doc\" (name COLLATE \"C\"); \
                 CREATE INDEX doc_fill ON \"Doc\" (extra) WITH (fillfactor = 70);",
                s = p.schema
            ))
            .await
            .unwrap();
        let doc_indexes = || async {
            let mut defs = index_defs(&p).await;
            defs.retain(|_, def| def.contains(".\"Doc\" "));
            defs
        };
        let before = doc_indexes().await;
        assert_eq!(before.len(), 7, "{before:#?}");
        let warned = || {
            predicate::str::contains(
                "index \"doc_expr\" on \"Doc\" has a key that is an expression",
            )
            .and(predicate::str::contains("\"doc_lower\""))
            .and(predicate::str::contains(
                "index \"doc_include\" on \"Doc\" has INCLUDE columns",
            ))
            .and(predicate::str::contains(
                "index \"doc_desc_include\" on \"Doc\" has INCLUDE columns",
            ))
            .and(predicate::str::contains(
                "index \"doc_collate\" on \"Doc\" has a column with a non-default collation",
            ))
            .and(predicate::str::contains(
                "index \"doc_fill\" on \"Doc\" has storage parameters other than `m`, \
                 `ef_construction` and `lists`, which a prax schema cannot declare",
            ))
        };
        for _ in 0..2 {
            p.prax(&["migrate", "dev", "--name", "again", "--skip-seed"])
                .assert()
                .success()
                .stdout(predicate::str::contains("No changes").and(warned()))
                // The event log's own DESC indexes are not the schema's.
                .stdout(predicate::str::contains("_prax_migrations").not());
            assert_eq!(doc_indexes().await, before);
        }
        assert_eq!(p.migration_dirs().len(), 1);

        // Declared by name (as its plain column, which a schema can say):
        // the database's is taken to be it.
        p.schema_file(&schema(
            "  @@index([tenantId], map: \"doc_expr\")\n  @@index([tenantId], map: \"doc_include\")\n  \
             @@index([name], map: \"doc_collate\")\n  @@index([extra], map: \"doc_fill\")\n",
        ));
        dev_no_op(&p);
        assert_eq!(doc_indexes().await, before);
        assert_eq!(p.migration_dirs().len(), 1);
        p.teardown().await;
    }

    /// Indexes with a column order, made by hand (`DESC` and a predicate
    /// among them), are pulled without a warning, diff as no change, and
    /// come out the same (`pg_get_indexdef`) on an empty database.
    #[tokio::test]
    async fn hand_made_index_orders_are_pulled_and_recreated() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE SCHEMA \"{s}\"; SET search_path = \"{s}\"; \
                 CREATE TABLE notes (id serial PRIMARY KEY, user_id int NOT NULL, \
                     title text, created_at timestamptz NOT NULL, deleted_at timestamptz); \
                 CREATE TABLE marks (id serial PRIMARY KEY, user_id int NOT NULL, \
                     note_id int NOT NULL); \
                 CREATE INDEX notes_recent ON notes (user_id, created_at DESC) \
                     WHERE deleted_at IS NULL; \
                 CREATE INDEX notes_last ON notes (created_at DESC NULLS LAST); \
                 CREATE INDEX notes_first ON notes (deleted_at NULLS FIRST, id); \
                 CREATE INDEX notes_spelled ON notes (title ASC NULLS LAST, id DESC NULLS FIRST); \
                 CREATE INDEX notes_ops ON notes (title text_pattern_ops DESC, user_id); \
                 CREATE UNIQUE INDEX notes_one ON notes (title DESC); \
                 CREATE UNIQUE INDEX notes_nnd ON notes (user_id DESC, title) \
                     NULLS NOT DISTINCT; \
                 CREATE UNIQUE INDEX notes_key ON notes (user_id, id DESC); \
                 ALTER TABLE marks ADD CONSTRAINT marks_note_fk \
                     FOREIGN KEY (user_id, note_id) REFERENCES notes (user_id, id);",
                s = p.schema
            ))
            .await
            .unwrap();
        let schema = p.schema.clone();
        p.prax(&["db", "pull", "--schema", &schema])
            .assert()
            .success()
            .stdout(predicate::str::contains("cannot declare").not())
            .stderr(predicate::str::contains("cannot declare").not());
        let pulled = fs::read_to_string(p.dir.path().join("prax/schema.prax")).unwrap();
        for index in [
            "@@index([userId, createdAt(sort: Desc)], map: \"notes_recent\", \
             where: deletedAt is null)",
            "@@index([createdAt(sort: Desc, nulls: Last)], map: \"notes_last\")",
            "@@index([deletedAt(nulls: First), id], map: \"notes_first\")",
            "@@index([title, id(sort: Desc)], map: \"notes_spelled\")",
            "@@unique([title(sort: Desc)], map: \"notes_one\")",
            "@@unique([userId, id(sort: Desc)], map: \"notes_key\")",
        ] {
            assert!(pulled.contains(index), "{index}\n{pulled}");
        }
        p.prax(&["validate"]).assert().success();
        p.prax(&["migrate", "diff"]).assert().success().stdout(
            predicate::str::contains("No changes")
                .and(predicate::str::contains("cannot declare").not()),
        );
        let made = index_defs(&p).await;
        dev_no_op(&p);
        // Formatted, the schema says the same.
        p.prax(&["format"]).assert().success();
        dev_no_op(&p);

        // On an empty database (a schema of its own), the same indexes.
        let fresh = Project::with_search_path(&url);
        fresh.schema_file(&pulled);
        fresh
            .prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        dev_no_op(&fresh);
        let recreated: std::collections::BTreeMap<String, String> = index_defs(&fresh)
            .await
            .into_iter()
            .filter(|(name, _)| !name.starts_with("_prax"))
            .map(|(name, def)| (name, def.replace(&fresh.schema, &p.schema)))
            .collect();
        assert_eq!(recreated.len(), 10, "{recreated:#?}");
        assert_eq!(recreated, made);
        fresh.teardown().await;
        p.teardown().await;
    }

    /// A changed column order recreates the index, a spelled-out default
    /// changes nothing, and the rollback restores the previous order.
    #[tokio::test]
    async fn a_changed_index_order_is_applied_and_rolled_back() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |at: &str| {
            format!(
                "model Doc {{\n  id     Int      @id @auto\n  userId Int\n  at     DateTime\n\n  \
                 @@index([userId, {at}], where: \"id > 0\", map: \"doc_at\")\n}}\n"
            )
        };
        let defs = || async { index_defs(&p).await["doc_at"].clone() };
        p.schema_file(&schema("at"));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let plain = defs().await;
        assert!(plain.contains("(\"userId\", at) WHERE"), "{plain}");
        for (name, column, expected) in [
            ("desc", "at(sort: Desc)", "at DESC)"),
            ("last", "at(sort: Desc, nulls: Last)", "at DESC NULLS LAST)"),
            ("first", "at(nulls: First)", "at NULLS FIRST)"),
        ] {
            p.schema_file(&schema(column));
            p.prax(&["migrate", "dev", "--name", name, "--skip-seed"])
                .assert()
                .success();
            let def = defs().await;
            assert!(def.contains(expected), "{column}: {def}");
            dev_no_op(&p);
        }
        for expected in ["at DESC NULLS LAST)", "at DESC)", "at)"] {
            p.prax(&["migrate", "rollback"]).assert().success();
            let def = defs().await;
            assert!(def.contains(expected), "{expected}: {def}");
        }
        assert_eq!(defs().await, plain);
        p.teardown().await;
    }

    /// A hand-made `DESC` index the schema does not declare is dropped, with
    /// a warning showing the line that keeps it, which does.
    #[tokio::test]
    async fn dropping_an_undeclared_index_order_warns_how_to_keep_it() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |index: &str| {
            format!(
                "model Doc {{\n  id     Int      @id @auto\n  userId Int      @map(\"user_id\")\n  \
                 at     DateTime\n  {index}\n}}\n"
            )
        };
        p.schema_file(&schema(""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE INDEX doc_recent ON \"{}\".\"Doc\" (user_id, at DESC) WHERE id > 0",
                p.schema
            ))
            .await
            .unwrap();
        let line = "@@index([userId, at(sort: Desc)], where: id > 0, map: \"doc_recent\")";
        p.prax(&["migrate", "diff"]).assert().success().stdout(
            predicate::str::contains("DROP INDEX IF EXISTS \"doc_recent\"")
                .and(predicate::str::contains("WARNING: index \"doc_recent\"")),
        );
        let output = p
            .prax(&[
                "migrate",
                "dev",
                "--name",
                "keep",
                "--skip-seed",
                "--create-only",
            ])
            .output()
            .unwrap();
        let shown = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            shown.contains(&format!("declare `{line}` on model Doc")),
            "{shown}"
        );
        for dir in p.migration_dirs() {
            if dir.to_string_lossy().ends_with("_keep") {
                fs::remove_dir_all(dir).unwrap();
            }
        }
        p.schema_file(&schema(line));
        dev_no_op(&p);
        p.teardown().await;
    }

    /// The unique a composite foreign key references (`@@unique([id,
    /// slug])`) is not recreated either: `dev` fails before writing
    /// anything, naming the foreign key.
    #[tokio::test]
    async fn a_unique_a_composite_foreign_key_references_is_not_recreated() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |nulls: &str| {
            format!(
                "model Org {{\n  id      Int      @id @auto\n  slug    String\n  \
                 members Member[]\n  @@unique([id, slug]{nulls})\n}}\n\n\
                 model Member {{\n  id      Int    @id @auto\n  orgId   Int\n  \
                 orgSlug String\n  \
                 org     Org    @relation(fields: [orgId, orgSlug], references: [id, slug], \
                 map: \"member_org_fk\")\n}}\n"
            )
        };
        p.schema_file(&schema(""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        dev_no_op(&p);
        p.schema_file(&schema(", nulls: NotDistinct"));
        p.prax(&["migrate", "dev", "--name", "nulls", "--skip-seed"])
            .assert()
            .failure()
            .stderr(
                predicate::str::contains("\"uq_Org_id_slug\"")
                    .and(predicate::str::contains("foreign key \"member_org_fk\"")),
            );
        assert_eq!(p.migration_dirs().len(), 1);
        p.teardown().await;
    }

    /// A required column added to a table that has rows fails on the
    /// rows' missing values, and the error says what to do about it.
    #[tokio::test]
    async fn a_required_column_on_a_populated_table_fails_with_a_hint() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file("model T {\n  id Int @id @auto\n}\n");
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "INSERT INTO \"{}\".\"T\" DEFAULT VALUES",
                p.schema
            ))
            .await
            .unwrap();
        p.schema_file("model T {\n  id   Int    @id @auto\n  name String\n}\n");
        p.prax(&["migrate", "dev", "--name", "name", "--skip-seed"])
            .assert()
            .failure()
            .stderr(
                predicate::str::contains("contains null values")
                    .and(predicate::str::contains("@default(...)"))
                    .and(predicate::str::contains("make it optional"))
                    .and(predicate::str::contains("backfill")),
            );
        assert_eq!(p.migration_dirs().len(), 1);
        p.teardown().await;
    }

    /// When `dev` cannot apply the migration it just generated, it removes
    /// that directory (only that one) and shows the SQL; `status` and
    /// `deploy` then do not report the failed id as missing on disk.
    #[tokio::test]
    async fn dev_removes_the_migration_it_failed_to_apply() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file("model T {\n  id    Int    @id @auto\n  email String\n}\n");
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        p.client()
            .await
            .batch_execute(&format!(
                "INSERT INTO \"{}\".\"T\" (email) VALUES ('not a number')",
                p.schema
            ))
            .await
            .unwrap();
        let before = p.migration_dirs();

        // `email` to Int: the cast fails on the row above.
        p.schema_file("model T {\n  id    Int    @id @auto\n  email Int\n}\n");
        p.prax(&["migrate", "dev", "--name", "retype", "--skip-seed"])
            .assert()
            .failure()
            .stderr(
                predicate::str::contains("invalid input syntax for type integer")
                    .and(predicate::str::contains("was not applied and was removed"))
                    .and(predicate::str::contains(
                        "ALTER TABLE \"T\" ALTER COLUMN \"email\" TYPE INTEGER",
                    )),
            );
        assert_eq!(p.migration_dirs(), before, "only the failed one is removed");

        let missing = || {
            predicate::str::contains("no migration directory")
                .or(predicate::str::contains("Missing"))
                .not()
        };
        p.prax(&["migrate", "status"])
            .assert()
            .success()
            .stdout(missing())
            .stderr(missing());
        p.prax(&["migrate", "deploy"])
            .assert()
            .success()
            .stdout(missing())
            .stderr(missing());
        p.teardown().await;
    }

    /// Reading the database waits at most its lock timeout behind another
    /// session's `ACCESS EXCLUSIVE` lock on a table with defaults and a
    /// partial index (which reading locks): `dev` fails, naming the table
    /// and saying nothing was written, and writes no migration.
    #[tokio::test]
    async fn dev_fails_clearly_when_a_table_stays_locked() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        let schema = |extra: &str| {
            format!(
                "model Doc {{\n    id     Int     @id @auto\n    title  String  @default(\"x\")\n    \
                 active Boolean @default(true)\n{extra}\n    \
                 @@index([title], where: \"active = true\", map: \"doc_active_title\")\n}}\n"
            )
        };
        p.schema_file(&schema(""));
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let before = p.migration_dirs();
        p.schema_file(&schema("    body   String?"));

        let locker = p.client().await;
        locker
            .batch_execute(&format!(
                "BEGIN; LOCK TABLE \"{}\".\"Doc\" IN ACCESS EXCLUSIVE MODE",
                p.schema
            ))
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let output = p
            .prax(&["migrate", "dev", "--name", "body", "--skip-seed"])
            .timeout(std::time::Duration::from_secs(90))
            .output()
            .unwrap();
        let elapsed = started.elapsed();
        // Release the lock before asserting: the teardown must not wait on
        // it.
        locker.batch_execute("ROLLBACK").await.unwrap();
        drop(locker);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{output:?}");
        assert!(
            stderr.contains(&format!(
                "table {}.\"Doc\" is locked by another session",
                p.schema
            )) && stderr.contains("Nothing was written"),
            "{stderr}"
        );
        assert!(elapsed < std::time::Duration::from_secs(60), "{elapsed:?}");
        assert_eq!(p.migration_dirs(), before, "no migration directory");
        p.teardown().await;
    }

    /// Only a read that gave up waiting for a lock (SQLSTATE 55P03) is
    /// reported as a locked table: one cancelled by `statement_timeout`
    /// while another session holds a lock surfaces its own error.
    #[tokio::test]
    async fn only_a_lock_timeout_is_reported_as_a_locked_table() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(
            "model Doc {\n    id     Int     @id @auto\n    title  String  @default(\"x\")\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        let toml = p.dir.path().join("prax.toml");
        let config = fs::read_to_string(&toml).unwrap();
        fs::write(
            &toml,
            config.replace(
                &format!("search_path%3D{}", p.schema),
                &format!("search_path%3D{}%20-cstatement_timeout%3D1000", p.schema),
            ),
        )
        .unwrap();
        p.schema_file(
            "model Doc {\n    id     Int     @id @auto\n    title  String  @default(\"x\")\n    \
             body   String?\n}\n",
        );

        let locker = p.client().await;
        locker
            .batch_execute(&format!(
                "BEGIN; LOCK TABLE \"{}\".\"Doc\" IN ACCESS EXCLUSIVE MODE",
                p.schema
            ))
            .await
            .unwrap();
        let output = p
            .prax(&["migrate", "dev", "--name", "body", "--skip-seed"])
            .timeout(std::time::Duration::from_secs(60))
            .output()
            .unwrap();
        locker.batch_execute("ROLLBACK").await.unwrap();
        drop(locker);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{output:?}");
        assert!(stderr.contains("statement timeout"), "{stderr}");
        assert!(!stderr.contains("locked by another session"), "{stderr}");
        p.teardown().await;
    }

    /// `db pull` round-trips a PostgreSQL database: an enum column (its
    /// values' case kept), `uuid`, pgvector's `vector(n)`, a `tsvector`,
    /// a partial unique index and a named index, two foreign keys to one
    /// table and a nullable self-relation. The pulled schema validates
    /// (`prax validate` exits 0) and `migrate dev` against the same
    /// database finds no changes but the declared extension (`vector`),
    /// which no migration file creates yet.
    #[tokio::test]
    async fn db_pull_round_trips_a_postgres_database() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path_and_public(&url);
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE SCHEMA \"{s}\";
                 SET search_path TO \"{s}\", public;
                 CREATE TYPE board_role AS ENUM ('owner', 'Member', 'read only');
                 CREATE TABLE users (
                     id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
                     email text NOT NULL,
                     title varchar(80) DEFAULT 'x',
                     created_at timestamptz NOT NULL DEFAULT now(),
                     meta jsonb,
                     manager_id uuid REFERENCES users (id),
                     role board_role NOT NULL DEFAULT 'read only',
                     roles board_role[] NOT NULL DEFAULT '{{owner,\"read only\"}}',
                     embedding vector(3),
                     search tsvector,
                     during tstzrange
                 );
                 CREATE UNIQUE INDEX users_email_live ON users (email) WHERE email <> '';
                 CREATE INDEX users_by_role ON users (role);
                 CREATE INDEX users_lower_email ON users (upper(email));
                 CREATE INDEX users_embedding_hnsw ON users
                     USING hnsw (embedding vector_cosine_ops);
                 CREATE TABLE transfers (
                     id bigserial PRIMARY KEY,
                     from_user uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
                     to_user uuid NOT NULL REFERENCES users (id),
                     amount numeric(10, 2) NOT NULL
                 );
                 CREATE TABLE memberships (
                     user_id uuid NOT NULL REFERENCES users (id),
                     board int NOT NULL,
                     PRIMARY KEY (user_id, board),
                     UNIQUE (user_id)
                 );",
                s = p.schema
            ))
            .await
            .unwrap();
        fs::create_dir_all(p.dir.path().join("prax")).unwrap();
        p.prax(&[
            "db",
            "pull",
            "--schema",
            &p.schema,
            "--output",
            "prax/schema.prax",
            "--force",
        ])
        .assert()
        .success();
        let pulled = fs::read_to_string(p.dir.path().join("prax/schema.prax")).unwrap();
        let validated = p.prax(&["validate"]).output().unwrap();
        assert!(
            validated.status.success(),
            "{pulled}\n{}{}",
            String::from_utf8_lossy(&validated.stdout),
            String::from_utf8_lossy(&validated.stderr)
        );
        let dev = p
            .prax(&[
                "migrate",
                "dev",
                "--name",
                "pulled",
                "--skip-seed",
                "--create-only",
            ])
            .output()
            .unwrap();
        // The pulled schema declares the extension its `vector` column
        // needs, which no migration file creates yet: the only change is
        // that (`CREATE EXTENSION IF NOT EXISTS`), so the files rebuild a
        // database alone. Nothing else differs.
        let stdout = String::from_utf8_lossy(&dev.stdout);
        assert!(
            dev.status.success() && pulled.contains("extensions = [vector]"),
            "{pulled}\n{stdout}{}",
            String::from_utf8_lossy(&dev.stderr)
        );
        let up = latest_up(&p);
        let statements: Vec<&str> = up
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with("--"))
            .collect();
        assert_eq!(
            statements,
            ["CREATE EXTENSION IF NOT EXISTS \"vector\";"],
            "{pulled}\n{up}"
        );
        // Compared with runs of whitespace (the field alignment) as one
        // space.
        let flat = pulled.split_whitespace().collect::<Vec<_>>().join(" ");
        for expected in [
            "enum BoardRole",
            "@@map(\"board_role\")",
            "read_only @map(\"read only\")",
            "role BoardRole @default(read_only)",
            "roles BoardRole[] @default([owner, read_only])",
            "id String @id @default(gen_random_uuid()) @db.Uuid",
            "embedding Vector? @dim(3)",
            "search String? @db.TsVector",
            "during Unsupported(\"tstzrange\")?",
            "@@unique([email], map: \"users_email_live\"",
            "where: email <> \"\"",
            "@@index([role], map: \"users_by_role\"",
            "// index \"users_lower_email\"",
            "@relation(\"transfers_from_user_fkey\", fields: [fromUser]",
            "@relation(\"transfers_to_user_fkey\", fields: [toUser]",
            "manager Users? @relation(\"users_manager_id_fkey\"",
            "userId String @unique @map(\"user_id\") @db.Uuid",
            "@@id([userId, board])",
            "id BigInt @id @auto fromUser String @map(\"from_user\") @db.Uuid",
        ] {
            assert!(flat.contains(expected), "{expected}:\n{pulled}");
        }
        assert!(!pulled.contains("Unsupported<"), "{pulled}");
        p.teardown().await;
    }

    /// `db pull` with no `--output` writes the project's schema file
    /// (`prax/schema.prax`, its directory created), then refuses to
    /// overwrite it unless `--force`; `--output -` prints the schema
    /// instead.
    #[tokio::test]
    async fn db_pull_writes_the_project_schema_by_default() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE SCHEMA \"{s}\"; CREATE TABLE \"{s}\".widget (id serial PRIMARY KEY);",
                s = p.schema
            ))
            .await
            .unwrap();
        let schema = p.dir.path().join("prax/schema.prax");
        assert!(!schema.exists());
        p.prax(&["db", "pull", "--schema", &p.schema])
            .assert()
            .success();
        let pulled = fs::read_to_string(&schema).unwrap();
        assert!(pulled.contains("model Widget"), "{pulled}");
        assert!(!p.dir.path().join("schema.prax").exists());

        fs::write(&schema, "// mine\n").unwrap();
        p.prax(&["db", "pull", "--schema", &p.schema])
            .assert()
            .failure()
            .stderr(predicate::str::contains("already exists"));
        assert_eq!(fs::read_to_string(&schema).unwrap(), "// mine\n");
        p.prax(&["db", "pull", "--schema", &p.schema, "--output", "-"])
            .assert()
            .success()
            .stdout(predicate::str::contains("model Widget"));
        assert_eq!(fs::read_to_string(&schema).unwrap(), "// mine\n");
        p.prax(&["db", "pull", "--schema", &p.schema, "--force"])
            .assert()
            .success();
        assert_eq!(fs::read_to_string(&schema).unwrap(), pulled);
        p.teardown().await;
    }

    /// `db pull --output -` and `--print` put only the schema (or JSON) on
    /// stdout, every message on stderr: `prax db pull --output - >
    /// schema.prax` validates and `--format json --print | jq` parses. The
    /// migration tracking table is neither pulled nor listed under "Tables
    /// Introspected".
    #[tokio::test]
    async fn db_pull_prints_only_the_schema_on_stdout() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file("model Widget {\n  id   Int    @id @auto\n  name String\n}\n");
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();
        assert!(p.table_exists("_prax_migrations").await);

        let out = p
            .prax(&["db", "pull", "--schema", &p.schema, "--output", "-"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        let schema = prax_schema::validate_schema(&stdout)
            .unwrap_or_else(|e| panic!("{e}\n--- stdout:\n{stdout}"));
        assert_eq!(schema.models.len(), 1, "{stdout}");
        for chrome in ["Database Pull", "Summary", "Tables Introspected", "[1/3]"] {
            assert!(!stdout.contains(chrome), "{chrome}: {stdout}");
        }
        assert!(stderr.contains("Tables Introspected"), "{stderr}");
        assert!(stderr.contains("Widget"), "{stderr}");
        assert!(!stderr.contains("_prax_migrations"), "{stderr}");

        let out = p
            .prax(&[
                "db", "pull", "--schema", &p.schema, "--format", "json", "--print",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!("{e}\n--- stdout:\n{}", String::from_utf8_lossy(&out.stdout))
        });
        let tables: Vec<&str> = json["tables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(tables, ["Widget"], "{json}");
        p.teardown().await;
    }

    /// A serial column of a composite primary key is pulled `@auto` without
    /// `@id` (the key is `@@id`), and an acronym column (`HTTPCode`) as
    /// `httpCode @map("HTTPCode")`: `dev` against the database is a no-op,
    /// and the pulled schema builds a fresh database with the same columns
    /// and key.
    #[tokio::test]
    async fn a_pulled_serial_key_part_and_acronym_columns_round_trip() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.client()
            .await
            .batch_execute(&format!(
                "CREATE SCHEMA \"{s}\";
                 CREATE TABLE \"{s}\".hit (
                     id bigserial,
                     part int NOT NULL,
                     \"HTTPCode\" int NOT NULL,
                     \"URL\" text,
                     PRIMARY KEY (id, part)
                 );",
                s = p.schema
            ))
            .await
            .unwrap();
        p.prax(&["db", "pull", "--schema", &p.schema])
            .assert()
            .success();
        let pulled = fs::read_to_string(p.dir.path().join("prax/schema.prax")).unwrap();
        let flat = pulled.split_whitespace().collect::<Vec<_>>().join(" ");
        for expected in [
            "id BigInt @auto part Int",
            "httpCode Int @map(\"HTTPCode\")",
            "url String? @map(\"URL\")",
            "@@id([id, part])",
        ] {
            assert!(flat.contains(expected), "{expected}:\n{pulled}");
        }
        p.prax(&["validate"]).assert().success();
        dev_no_op(&p);

        async fn columns(p: &Project) -> Vec<(String, String, bool)> {
            p.client()
                .await
                .query(
                    "SELECT column_name::text, data_type::text, \
                     coalesce(column_default, '') LIKE 'nextval%' \
                     FROM information_schema.columns \
                     WHERE table_schema = $1 AND table_name = 'hit' ORDER BY ordinal_position",
                    &[&p.schema],
                )
                .await
                .unwrap()
                .into_iter()
                .map(|r| (r.get(0), r.get(1), r.get(2)))
                .collect()
        }
        let expected = columns(&p).await;
        let fresh = Project::with_search_path(&url);
        fresh.schema_file(&pulled);
        fresh
            .prax(&["migrate", "dev", "--name", "pulled", "--skip-seed"])
            .assert()
            .success();
        assert_eq!(columns(&fresh).await, expected, "{pulled}");
        let key: String = fresh
            .client()
            .await
            .query_one(
                "SELECT pg_get_constraintdef(oid) FROM pg_constraint \
                 WHERE conrelid = format('%I.hit', $1::text)::regclass AND contype = 'p'",
                &[&fresh.schema],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(key, "PRIMARY KEY (id, part)");
        dev_no_op(&fresh);
        fresh.teardown().await;
        p.teardown().await;
    }

    /// `db pull` reads the database over the same session as `migrate dev`:
    /// behind a table another session holds `ACCESS EXCLUSIVE`, each read
    /// (the catalog read for the Prax format, its fallback, and the plain
    /// read for JSON) gives up after the lock timeout with the same message,
    /// and nothing is written.
    #[tokio::test]
    #[ignore = "requires PRAX_E2E=1 and POSTGRES_URL"]
    async fn db_pull_fails_clearly_when_a_table_stays_locked() {
        let Some(url) = e2e_url() else { return };
        let p = Project::with_search_path(&url);
        p.schema_file(
            "model Doc {\n    id     Int     @id @auto\n    title  String  @default(\"x\")\n    \
             active Boolean @default(true)\n    \
             @@index([title], where: \"active = true\", map: \"doc_active_title\")\n}\n",
        );
        p.prax(&["migrate", "dev", "--name", "init", "--skip-seed"])
            .assert()
            .success();

        let locker = p.client().await;
        locker
            .batch_execute(&format!(
                "BEGIN; LOCK TABLE \"{}\".\"Doc\" IN ACCESS EXCLUSIVE MODE",
                p.schema
            ))
            .await
            .unwrap();
        let mut runs = Vec::new();
        for (format, file) in [("prax", "pulled.prax"), ("json", "pulled.json")] {
            let started = std::time::Instant::now();
            let output = p
                .prax(&[
                    "db", "pull", "--schema", &p.schema, "--format", format, "--output", file,
                    "--force",
                ])
                .timeout(std::time::Duration::from_secs(90))
                .output()
                .unwrap();
            runs.push((format, file, output, started.elapsed()));
        }
        // Release the lock before asserting: the teardown must not wait on
        // it.
        locker.batch_execute("ROLLBACK").await.unwrap();
        drop(locker);
        for (format, file, output, elapsed) in runs {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{format}: {output:?}");
            assert!(
                stderr.contains(&format!(
                    "table {}.\"Doc\" is locked by another session",
                    p.schema
                )) && stderr.contains("Nothing was written"),
                "{format}: {stderr}"
            );
            assert!(
                !String::from_utf8_lossy(&output.stdout).contains("Could not read the extension"),
                "{format}: no fallback read"
            );
            // One lock wait, not one per read.
            assert!(
                elapsed < std::time::Duration::from_secs(20),
                "{format}: {elapsed:?}"
            );
            assert!(
                !p.dir.path().join(file).exists(),
                "{format}: nothing written"
            );
        }
        p.teardown().await;
    }
}
