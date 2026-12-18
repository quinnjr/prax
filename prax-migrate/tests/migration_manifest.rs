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

async fn load_err(root: &Path) -> String {
    let err = MigrationFileManager::new(root)
        .list_migrations()
        .await
        .unwrap_err();
    assert!(
        matches!(err, MigrationError::InvalidMigration(_)),
        "got: {err:?}"
    );
    err.to_string()
}

fn setup(manifest: &str) -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let dir = migration_dir(temp.path());
    write(&dir, "up.sql", "SELECT 1;");
    write(&dir, "migration.toml", manifest);
    temp
}

#[tokio::test]
async fn absolute_step_path_rejected() {
    let temp = setup("[[steps]]\nsql = \"/etc/passwd\"\n");
    assert!(load_err(temp.path()).await.contains("/etc/passwd"));
}

#[tokio::test]
async fn parent_dir_step_path_rejected() {
    let temp = setup("[[steps]]\nsql = \"../x.sql\"\n");
    assert!(load_err(temp.path()).await.contains("../x.sql"));
}

#[tokio::test]
async fn parent_dir_snapshot_path_rejected() {
    let temp = setup("snapshot = \"../s.json\"\n[[steps]]\nsql = \"up.sql\"\n");
    assert!(load_err(temp.path()).await.contains("../s.json"));
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_escaping_directory_rejected() {
    let temp = setup("[[steps]]\nsql = \"link.sql\"\n");
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("evil.sql"), "DROP TABLE x;").unwrap();
    let dir = temp.path().join("20240101000000_test");
    std::os::unix::fs::symlink(outside.path().join("evil.sql"), dir.join("link.sql")).unwrap();
    let msg = load_err(temp.path()).await;
    assert!(
        msg.contains("link.sql") && msg.contains("outside"),
        "got: {msg}"
    );
}

#[tokio::test]
async fn unknown_top_level_key_rejected() {
    let temp = setup("basline = true\n[[steps]]\nsql = \"up.sql\"\n");
    assert!(load_err(temp.path()).await.contains("basline"));
}

#[tokio::test]
async fn unknown_step_key_rejected() {
    let temp = setup("[[steps]]\nsql = \"up.sql\"\ntransactionl = false\n");
    assert!(load_err(temp.path()).await.contains("transactionl"));
}

#[tokio::test]
async fn misspelled_steps_table_rejected() {
    let temp = setup("[[step]]\nsql = \"up.sql\"\n");
    load_err(temp.path()).await;
}

#[tokio::test]
async fn empty_or_missing_steps_rejected() {
    let temp = setup("baseline = true\n");
    assert!(load_err(temp.path()).await.contains("steps"));
    let temp = setup("steps = []\n");
    assert!(load_err(temp.path()).await.contains("steps"));
}

#[tokio::test]
async fn step_with_zero_or_two_kinds_rejected() {
    let temp = setup("[[steps]]\ntransactional = true\n");
    assert!(load_err(temp.path()).await.contains("exactly one"));
    let temp = setup("[[steps]]\nsql = \"up.sql\"\nrust = \"x\"\n");
    assert!(load_err(temp.path()).await.contains("exactly one"));
}

#[tokio::test]
async fn empty_drop_legacy_rejected() {
    let temp = setup("[[steps]]\ndrop_legacy = []\n");
    let msg = load_err(temp.path()).await;
    assert!(
        msg.contains("`drop_legacy` must list at least one object"),
        "got: {msg}"
    );
}

#[tokio::test]
async fn trigger_without_table_rejected() {
    let temp = setup("[[steps]]\ndrop_legacy = [{ trigger = \"t\" }]\n");
    assert!(load_err(temp.path()).await.contains("table"));
}

#[tokio::test]
async fn malformed_toml_rejected() {
    let temp = setup("[[steps\nsql = ");
    assert!(load_err(temp.path()).await.contains("migration.toml"));
}

#[tokio::test]
async fn missing_snapshot_file_rejected() {
    let temp = setup("snapshot = \"nope.json\"\n[[steps]]\nsql = \"up.sql\"\n");
    assert!(load_err(temp.path()).await.contains("nope.json"));
}

#[tokio::test]
async fn function_args_validated() {
    for bad in [
        "integer); DROP TABLE x; --",
        "a /* c */",
        "int -- x",
        "\"unbalanced",
        "(int",
        "int)",
        "text'x",
    ] {
        let manifest = format!(
            "[[steps]]\ndrop_legacy = [{{ function = \"f\", args = {} }}]\n",
            serde_json::to_string(bad).unwrap()
        );
        let temp = setup(&manifest);
        assert!(
            load_err(temp.path()).await.contains("args"),
            "accepted: {bad}"
        );
    }

    let temp = setup(
        "[[steps]]\ndrop_legacy = [{ function = \"f\", args = \"integer, numeric(10,2), text[], \\\"My Type\\\", public.t\" }]\n",
    );
    let m = &load(temp.path()).await[0];
    assert!(matches!(&m.steps[0], MigrationStep::DropLegacy { .. }));
}
