//! Tests for multi-step migrations and the `migration.toml` manifest.

use prax_migrate::file::{MigrationFile, MigrationFileManager};
use prax_migrate::{LegacyObject, MigrationError, MigrationStep};
use std::path::Path;

fn write(dir: &Path, name: &str, content: &str) {
    std::fs::write(dir.join(name), content).unwrap();
}

fn migration_dir(root: &Path) -> std::path::PathBuf {
    let dir = root.join("20240101000000_test");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn load(root: &Path) -> Vec<MigrationFile> {
    MigrationFileManager::new(root)
        .list_migrations()
        .await
        .unwrap()
}

#[tokio::test]
async fn no_manifest_is_single_sql_step() {
    let temp = tempfile::tempdir().unwrap();
    let dir = migration_dir(temp.path());
    write(&dir, "up.sql", "SELECT 1;");

    let migrations = load(temp.path()).await;
    assert_eq!(migrations.len(), 1);
    let m = &migrations[0];
    assert_eq!(
        m.steps,
        vec![MigrationStep::Sql {
            name: "up.sql".to_string(),
            sql: "SELECT 1;".to_string(),
            transactional: true,
        }]
    );
    assert!(!m.baseline);
    assert!(m.snapshot.is_none());
    assert_eq!(m.up_sql, "SELECT 1;");
    assert_eq!(
        m.checksum,
        prax_migrate::file::compute_checksum("SELECT 1;")
    );
}

#[tokio::test]
async fn manifest_orders_steps() {
    let temp = tempfile::tempdir().unwrap();
    let dir = migration_dir(temp.path());
    write(&dir, "up.sql", "CREATE TABLE a();");
    write(
        &dir,
        "migration.toml",
        r#"
[[steps]]
sql = "up.sql"

[[steps]]
rust = "seed_singletons"

[[steps]]
drop_legacy = [
  { trigger = "trg", table = "t" },
  { function = "fn_x", args = "" },
]
"#,
    );

    let m = &load(temp.path()).await[0];
    assert_eq!(m.steps.len(), 3);
    assert!(matches!(&m.steps[0], MigrationStep::Sql { .. }));
    assert_eq!(m.steps[0].name(), "up.sql");
    assert!(matches!(&m.steps[1], MigrationStep::Rust { .. }));
    assert_eq!(m.steps[1].name(), "seed_singletons");
    match &m.steps[2] {
        MigrationStep::DropLegacy { objects, .. } => {
            assert_eq!(objects.len(), 2);
            assert!(matches!(&objects[0], LegacyObject::Trigger { .. }));
            assert!(matches!(&objects[1], LegacyObject::Function { .. }));
        }
        other => panic!("expected DropLegacy, got {other:?}"),
    }
    assert_eq!(m.up_sql, "CREATE TABLE a();");
}

#[tokio::test]
async fn non_transactional_flag_parsed() {
    let temp = tempfile::tempdir().unwrap();
    let dir = migration_dir(temp.path());
    write(&dir, "up.sql", "CREATE INDEX CONCURRENTLY i ON t(c);");
    write(
        &dir,
        "migration.toml",
        "[[steps]]\nsql = \"up.sql\"\ntransactional = false\n\n[[steps]]\nrust = \"x\"\n",
    );

    let m = &load(temp.path()).await[0];
    assert!(!m.steps[0].transactional());
    assert!(m.steps[1].transactional());
}

#[test]
fn drop_legacy_renders_quoted_sql() {
    let trigger = LegacyObject::Trigger {
        name: "a\"b".to_string(),
        table: "t".to_string(),
        schema: Some("s".to_string()),
    };
    assert_eq!(
        trigger.drop_sql(),
        r#"DROP TRIGGER IF EXISTS "a""b" ON "s"."t""#
    );

    let unqualified = LegacyObject::Trigger {
        name: "a".to_string(),
        table: "t".to_string(),
        schema: None,
    };
    assert_eq!(
        unqualified.drop_sql(),
        r#"DROP TRIGGER IF EXISTS "a" ON "t""#
    );

    let function = LegacyObject::Function {
        name: "f".to_string(),
        args: "integer".to_string(),
        schema: Some("s".to_string()),
    };
    assert_eq!(
        function.drop_sql(),
        r#"DROP FUNCTION IF EXISTS "s"."f"(integer)"#
    );
}

#[tokio::test]
async fn checksum_changes_when_step_added() {
    let temp = tempfile::tempdir().unwrap();
    let dir = migration_dir(temp.path());
    write(&dir, "up.sql", "SELECT 1;");
    write(&dir, "migration.toml", "[[steps]]\nsql = \"up.sql\"\n");
    let before = load(temp.path()).await[0].clone();

    write(&dir, "more.sql", "SELECT 2;");
    write(
        &dir,
        "migration.toml",
        "[[steps]]\nsql = \"up.sql\"\n\n[[steps]]\nsql = \"more.sql\"\n",
    );
    let after = load(temp.path()).await[0].clone();

    assert_ne!(before.checksum, after.checksum);
    // A manifest never matches the legacy form of up.sql alone.
    assert!(!after.checksum_matches(&prax_migrate::file::legacy_checksum("SELECT 1;")));
    assert!(after.checksum_matches(&after.checksum));
}

#[tokio::test]
async fn baseline_and_snapshot_parsed() {
    let temp = tempfile::tempdir().unwrap();
    let dir = migration_dir(temp.path());
    write(&dir, "up.sql", "SELECT 1;");
    write(&dir, "snapshot.json", r#"{"models": ["User"]}"#);
    write(
        &dir,
        "migration.toml",
        "baseline = true\nsnapshot = \"snapshot.json\"\n\n[[steps]]\nsql = \"up.sql\"\n",
    );

    let m = &load(temp.path()).await[0];
    assert!(m.baseline);
    assert_eq!(m.snapshot, Some(serde_json::json!({"models": ["User"]})));
}

#[tokio::test]
async fn missing_sql_file_is_error() {
    let temp = tempfile::tempdir().unwrap();
    let dir = migration_dir(temp.path());
    write(&dir, "up.sql", "SELECT 1;");
    write(&dir, "migration.toml", "[[steps]]\nsql = \"gone.sql\"\n");

    let err = MigrationFileManager::new(temp.path())
        .list_migrations()
        .await
        .unwrap_err();
    assert!(matches!(err, MigrationError::InvalidMigration(_)));
    assert!(err.to_string().contains("gone.sql"), "got: {err}");
}
