//! PRAX_E2E-gated tests for adopting a legacy tracking table.
#![cfg(feature = "postgres")]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use prax_migrate::adopt::AdoptionConfig;
use prax_migrate::event::{EventData, EventType};
use prax_migrate::postgres::{AdoptionVerifier, PgMigrator, PgMigratorBuilder};
use prax_migrate::{LockRetryPolicy, MigrateResult, MigrationError, MigrationFile};
use prax_postgres::{PgEngine, PgPoolBuilder};
use prax_query::traits::QueryEngine;
use tempfile::TempDir;

mod common;
use common::DropGuard;

/// `None` unless `PRAX_E2E=1`; otherwise `POSTGRES_URL`, defaulting to the
/// docker-compose Postgres.
fn e2e_url() -> Option<String> {
    if std::env::var("PRAX_E2E").ok().as_deref() != Some("1") {
        return None;
    }
    Some(std::env::var("POSTGRES_URL").unwrap_or_else(|_| {
        "postgres://prax:prax_test_password@localhost:5432/prax_test".to_owned()
    }))
}

const BASELINE_ID: &str = "20260101000000";
const M2_ID: &str = "20260102000000";
const LEGACY_FILES: [&str; 3] = ["001_init.sql", "002_users.sql", "003_o'brien.sql"];

/// Per-test schema(s), migrations directory and lock key, so tests can run
/// in parallel against one database.
struct Env {
    url: String,
    admin: PgEngine,
    schema: String,
    extra_schemas: Vec<String>,
    dir: TempDir,
    lock_key: i64,
    /// Drop the schemas even if the test panics.
    guards: Vec<DropGuard>,
}

impl Env {
    async fn new(url: &str) -> Self {
        let pool = PgPoolBuilder::new()
            .url(url)
            .max_connections(4)
            .connection_timeout(Duration::from_secs(10))
            .build()
            .await
            .expect("connect to postgres");
        let schema = new_schema_name();
        let env = Self {
            url: url.to_owned(),
            admin: PgEngine::new(pool),
            guards: vec![DropGuard::schema(url, &schema)],
            schema,
            extra_schemas: Vec::new(),
            dir: tempfile::tempdir().expect("tempdir"),
            lock_key: uuid::Uuid::new_v4().as_u64_pair().0 as i64,
        };
        env.exec(&format!("CREATE SCHEMA \"{}\"", env.schema)).await;
        env
    }

    fn migrator(&self) -> PgMigratorBuilder {
        PgMigrator::builder()
            .url(self.url.clone())
            .migrations_dir(self.dir.path())
            .schema(self.schema.clone())
            .lock_key(self.lock_key)
    }

    fn t(&self, table: &str) -> String {
        format!("\"{}\".\"{}\"", self.schema, table)
    }

    async fn exec(&self, sql: &str) {
        self.admin.batch_execute(sql).await.expect(sql);
    }

    async fn count(&self, sql: &str) -> i64 {
        let rows = self
            .admin
            .aggregate_query(sql, Vec::new())
            .await
            .expect(sql);
        match rows[0].get("n") {
            Some(prax_query::filter::FilterValue::Int(n)) => *n,
            other => panic!("unexpected count value {other:?} for {sql}"),
        }
    }

    async fn table_exists_in(&self, schema: &str, table: &str) -> bool {
        self.count(&format!(
            "SELECT count(*)::bigint AS n FROM information_schema.tables \
             WHERE table_schema = '{schema}' AND table_name = '{table}'"
        ))
        .await
            == 1
    }

    async fn table_exists(&self, table: &str) -> bool {
        self.table_exists_in(&self.schema, table).await
    }

    /// A condukt-style legacy tracking table holding `filenames`.
    async fn legacy_table_in(&self, schema: &str, table: &str, filenames: &[&str]) {
        self.exec(&format!(
            "CREATE TABLE \"{schema}\".\"{table}\" (\
                 filename TEXT PRIMARY KEY, \
                 applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW())"
        ))
        .await;
        for f in filenames {
            self.exec(&format!(
                "INSERT INTO \"{schema}\".\"{table}\" (filename) VALUES ('{}')",
                f.replace('\'', "''")
            ))
            .await;
        }
    }

    async fn legacy_table(&self, filenames: &[&str]) {
        let schema = self.schema.clone();
        self.legacy_table_in(&schema, "_prax_migrations", filenames)
            .await;
    }

    /// `baseline` (a step that fails if run) and `m2` (creates `m2_t`).
    fn write_migrations(&self) {
        write_manifest(
            self.dir.path(),
            &format!("{BASELINE_ID}_baseline"),
            "baseline = true\n\n[[steps]]\nsql = \"up.sql\"\n",
            &[("up.sql", "SELECT 1/0;")],
        );
        write_simple(
            self.dir.path(),
            &format!("{M2_ID}_m2"),
            &format!("CREATE TABLE {} (id INT);", self.t("m2_t")),
        );
    }

    fn adoption(&self) -> AdoptionConfig {
        let mut config = AdoptionConfig::new(
            "_prax_migrations",
            "filename",
            LEGACY_FILES.iter().map(|s| s.to_string()).collect(),
            BASELINE_ID,
        );
        // Compared in `postgres_catalog.rs`.
        config.verify_catalog = false;
        config
    }

    /// Give both migrations a `down.sql`; the baseline's would drop
    /// `sentinel`, a table prax never created.
    fn write_down_sql(&self) {
        std::fs::write(
            self.dir
                .path()
                .join(format!("{BASELINE_ID}_baseline"))
                .join("down.sql"),
            format!("DROP TABLE {};", self.t("sentinel")),
        )
        .unwrap();
        std::fs::write(
            self.dir.path().join(format!("{M2_ID}_m2")).join("down.sql"),
            format!("DROP TABLE {};", self.t("m2_t")),
        )
        .unwrap();
    }

    async fn teardown(self) {
        for schema in std::iter::once(&self.schema).chain(self.extra_schemas.iter()) {
            self.exec(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
                .await;
        }
    }
}

fn new_schema_name() -> String {
    format!("prax_t_{}", uuid::Uuid::new_v4().simple())
}

fn write_simple(dir: &Path, dir_name: &str, up: &str) {
    let d = dir.join(dir_name);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("up.sql"), up).unwrap();
}

fn write_manifest(dir: &Path, dir_name: &str, manifest: &str, files: &[(&str, &str)]) {
    let d = dir.join(dir_name);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("migration.toml"), manifest).unwrap();
    for (name, content) in files {
        std::fs::write(d.join(name), content).unwrap();
    }
}

fn expect_invalid(result: MigrateResult<impl std::fmt::Debug>) -> String {
    match result {
        Err(MigrationError::InvalidMigration(msg)) => msg,
        other => panic!("expected InvalidMigration, got {other:?}"),
    }
}

/// The database is exactly as the legacy runner left it.
async fn assert_untouched(env: &Env, table: &str) {
    assert!(env.table_exists(table).await, "legacy table must remain");
    assert!(
        !env.table_exists("_prax_migrations_legacy").await,
        "legacy table must not be renamed"
    );
    if table != "_prax_migrations" {
        assert!(
            !env.table_exists("_prax_migrations").await,
            "no event log may be created"
        );
    }
    assert_eq!(
        env.count(&format!(
            "SELECT count(*)::bigint AS n FROM information_schema.columns \
             WHERE table_schema = '{}' AND table_name = '_prax_migrations' \
               AND column_name = 'event_type'",
            env.schema
        ))
        .await,
        0,
        "no event log may be created"
    );
    assert!(!env.table_exists("m2_t").await, "nothing may be applied");
}

struct StubVerifier(Vec<String>);

#[async_trait]
impl AdoptionVerifier for StubVerifier {
    async fn verify(
        &self,
        _engine: &PgEngine,
        _config: &AdoptionConfig,
        _baseline: &MigrationFile,
    ) -> MigrateResult<Vec<String>> {
        Ok(self.0.clone())
    }
}

/// A verifier that tries to write: adoption verifiers run read-only.
struct WritingVerifier;

#[async_trait]
impl AdoptionVerifier for WritingVerifier {
    async fn verify(
        &self,
        engine: &PgEngine,
        _config: &AdoptionConfig,
        _baseline: &MigrationFile,
    ) -> MigrateResult<Vec<String>> {
        engine
            .batch_execute("CREATE TABLE verifier_wrote (id INT)")
            .await
            .map_err(MigrationError::from)?;
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn legacy_detection_is_schema_scoped() {
    let Some(url) = e2e_url() else {
        return;
    };
    let mut env = Env::new(&url).await;
    let other = new_schema_name();
    env.exec(&format!("CREATE SCHEMA \"{other}\"")).await;
    env.guards.push(DropGuard::schema(&env.url, &other));
    env.extra_schemas.push(other.clone());
    env.legacy_table_in(&other, "_prax_migrations", &LEGACY_FILES)
        .await;
    env.write_migrations();
    // No legacy table in this schema: the baseline is a normal migration
    // here, so make it runnable.
    std::fs::write(
        env.dir
            .path()
            .join(format!("{BASELINE_ID}_baseline"))
            .join("up.sql"),
        "SELECT 1;",
    )
    .unwrap();

    // Unconfigured: a legacy table elsewhere must not trip the refusal.
    let unconfigured = env.migrator().dry_run(true).build().await.unwrap();
    unconfigured.status().await.unwrap();
    unconfigured.deploy().await.unwrap();

    // Configured: nothing to adopt in this schema, so a fresh event log.
    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .build()
        .await
        .unwrap();
    let result = migrator.deploy().await.unwrap();
    assert_eq!(
        result.applied_migrations,
        vec![BASELINE_ID.to_string(), M2_ID.to_string()]
    );
    assert!(env.table_exists("_prax_migrations").await);
    assert!(env.table_exists("m2_t").await);
    assert!(
        migrator
            .history()
            .await
            .unwrap()
            .iter()
            .all(|e| e.event_type != EventType::Resolved)
    );
    // The other schema's table is untouched.
    assert!(env.table_exists_in(&other, "_prax_migrations").await);
    assert!(!env.table_exists_in(&other, "_prax_migrations_legacy").await);

    env.teardown().await;
}

#[tokio::test]
async fn unconfigured_legacy_table_refuses() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.legacy_table(&LEGACY_FILES).await;
    env.write_migrations();

    let migrator = env.migrator().build().await.unwrap();
    let msg = expect_invalid(migrator.deploy().await);
    assert!(msg.contains("_prax_migrations"), "{msg}");
    assert!(msg.contains("adoption"), "{msg}");
    assert_untouched(&env, "_prax_migrations").await;

    // Read-only paths refuse too.
    expect_invalid(migrator.status().await);

    env.teardown().await;
}

#[tokio::test]
async fn entry_set_mismatch_refuses_and_changes_nothing() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    // One expected filename missing, one unexpected present.
    env.legacy_table(&["001_init.sql", "003_o'brien.sql", "999_stray.sql"])
        .await;
    env.write_migrations();

    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .build()
        .await
        .unwrap();
    let msg = expect_invalid(migrator.deploy().await);
    assert!(msg.contains("002_users.sql"), "{msg}");
    assert!(msg.contains("999_stray.sql"), "{msg}");
    assert_untouched(&env, "_prax_migrations").await;

    env.teardown().await;
}

#[tokio::test]
async fn near_miss_extra_entry_refuses() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let mut files = LEGACY_FILES.to_vec();
    files.push("004_unknown.sql");
    env.legacy_table(&files).await;
    env.write_migrations();

    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .build()
        .await
        .unwrap();
    let msg = expect_invalid(migrator.deploy().await);
    assert!(msg.contains("004_unknown.sql"), "{msg}");
    assert_untouched(&env, "_prax_migrations").await;

    env.teardown().await;
}

#[tokio::test]
async fn adopts_then_applies_later_migrations() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.legacy_table(&LEGACY_FILES).await;
    env.write_migrations();

    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .build()
        .await
        .unwrap();
    let result = migrator.deploy().await.unwrap();
    assert_eq!(result.applied_migrations, vec![M2_ID.to_string()]);

    // The legacy table is renamed with its rows intact.
    assert!(env.table_exists("_prax_migrations_legacy").await);
    assert_eq!(
        env.count(&format!(
            "SELECT count(*)::bigint AS n FROM {}",
            env.t("_prax_migrations_legacy")
        ))
        .await,
        3
    );
    assert!(env.table_exists("m2_t").await);

    let events = migrator.history().await.unwrap();
    let baseline_events: Vec<_> = events
        .iter()
        .filter(|e| e.migration_id == BASELINE_ID)
        .collect();
    assert_eq!(baseline_events.len(), 1, "{baseline_events:?}");
    assert_eq!(baseline_events[0].event_type, EventType::Resolved);
    match &baseline_events[0].event_data {
        EventData::Resolved {
            resolution_type,
            reason,
            new_checksum,
            ..
        } => {
            assert_eq!(resolution_type, "adopted");
            assert_eq!(reason, "adopted legacy table _prax_migrations (3 entries)");
            assert!(new_checksum.is_some());
        }
        other => panic!("unexpected event data {other:?}"),
    }
    let status = migrator.status().await.unwrap();
    assert_eq!(status.total_applied, 2);
    assert!(status.pending.is_empty());

    env.teardown().await;
}

#[tokio::test]
async fn adoption_is_idempotent() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.legacy_table(&LEGACY_FILES).await;
    env.write_migrations();

    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .build()
        .await
        .unwrap();
    migrator.deploy().await.unwrap();
    let before = migrator.history().await.unwrap().len();

    let second = env
        .migrator()
        .adoption(env.adoption())
        .build()
        .await
        .unwrap();
    let result = second.deploy().await.unwrap();
    assert!(result.applied_migrations.is_empty());
    assert_eq!(second.history().await.unwrap().len(), before);

    env.teardown().await;
}

#[tokio::test]
async fn custom_verifier_problem_blocks() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.legacy_table(&LEGACY_FILES).await;
    env.write_migrations();

    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .adoption_verifier(Arc::new(StubVerifier(vec!["drift".to_string()])))
        .build()
        .await
        .unwrap();
    let msg = expect_invalid(migrator.deploy().await);
    assert!(msg.contains("drift"), "{msg}");
    assert_untouched(&env, "_prax_migrations").await;

    env.teardown().await;
}

#[tokio::test]
async fn verifiers_cannot_write() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.legacy_table(&LEGACY_FILES).await;
    env.write_migrations();

    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .adoption_verifier(Arc::new(WritingVerifier))
        .build()
        .await
        .unwrap();
    let err = migrator.deploy().await.unwrap_err().to_string();
    assert!(err.contains("read-only transaction"), "{err}");
    assert!(!env.table_exists("verifier_wrote").await);
    assert_untouched(&env, "_prax_migrations").await;

    env.teardown().await;
}

#[tokio::test]
async fn adoption_failure_after_rename_rolls_back() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let schema = env.schema.clone();
    env.legacy_table_in(&schema, "schema_migrations", &LEGACY_FILES)
        .await;
    // A composite type named like the event log makes its CREATE TABLE fail
    // after the rename has run inside the adoption transaction.
    env.exec(&format!(
        "CREATE TYPE {} AS (x INT)",
        env.t("_prax_migrations")
    ))
    .await;
    env.write_migrations();

    let mut config = env.adoption();
    config.legacy_table = "schema_migrations".to_string();
    let migrator = env.migrator().adoption(config).build().await.unwrap();
    // The failure comes from creating the event log, after the rename.
    let err = migrator.deploy().await.unwrap_err().to_string();
    assert!(err.contains("composite type"), "{err}");
    assert_untouched(&env, "schema_migrations").await;

    env.teardown().await;
}

#[tokio::test]
async fn legacy_table_beside_unadopted_event_log_refuses() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let schema = env.schema.clone();
    env.legacy_table_in(&schema, "schema_migrations", &LEGACY_FILES)
        .await;
    env.write_migrations();
    // An event log created without adoption (e.g. by an unconfigured run
    // before the legacy table was restored).
    std::fs::remove_dir_all(env.dir.path().join(format!("{M2_ID}_m2"))).unwrap();
    std::fs::remove_dir_all(env.dir.path().join(format!("{BASELINE_ID}_baseline"))).unwrap();
    env.migrator()
        .build()
        .await
        .unwrap()
        .deploy()
        .await
        .unwrap();
    env.write_migrations();

    let mut config = env.adoption();
    config.legacy_table = "schema_migrations".to_string();
    let migrator = env.migrator().adoption(config).build().await.unwrap();
    let msg = expect_invalid(migrator.deploy().await);
    assert!(msg.contains("schema_migrations"), "{msg}");
    assert!(env.table_exists("schema_migrations").await);
    assert!(!env.table_exists("m2_t").await);

    env.teardown().await;
}

#[tokio::test]
async fn v1_table_is_not_adopted() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.exec(&format!(
        "CREATE TABLE {} (id VARCHAR(255) PRIMARY KEY, checksum VARCHAR(64) NOT NULL, \
         rolled_back BOOLEAN NOT NULL DEFAULT FALSE)",
        env.t("_prax_migrations")
    ))
    .await;
    env.write_migrations();

    let mut config = env.adoption();
    config.key_column = "id".to_string();
    let migrator = env.migrator().adoption(config).build().await.unwrap();
    let msg = expect_invalid(migrator.deploy().await);
    assert!(msg.contains("V1"), "{msg}");
    assert!(msg.contains("does not upgrade"), "{msg}");
    assert!(msg.contains("BEGIN;"), "{msg}");
    assert!(env.table_exists("_prax_migrations").await);
    assert!(!env.table_exists("_prax_migrations_legacy").await);

    env.teardown().await;
}

#[tokio::test]
async fn status_and_dry_run_report_adoption_without_mutating() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.legacy_table(&LEGACY_FILES).await;
    env.write_migrations();

    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .build()
        .await
        .unwrap();
    let status = migrator.status().await.unwrap();
    assert_eq!(
        status
            .applied
            .iter()
            .map(|r| r.id.as_str())
            .collect::<Vec<_>>(),
        vec![BASELINE_ID]
    );
    assert_eq!(status.pending, vec![M2_ID.to_string()]);
    assert_eq!(status.pending_adoption.as_deref(), Some(BASELINE_ID));
    assert_untouched(&env, "_prax_migrations").await;

    let dry = env
        .migrator()
        .adoption(env.adoption())
        .dry_run(true)
        .build()
        .await
        .unwrap();
    let result = dry.deploy().await.unwrap();
    assert_eq!(result.applied_count, 0);
    assert_eq!(result.applied_migrations, vec![M2_ID.to_string()]);
    assert!(
        result.warnings.iter().any(|w| w.contains("adopt")),
        "{:?}",
        result.warnings
    );
    assert_eq!(result.baselined_migrations, vec![BASELINE_ID.to_string()]);
    assert!(migrator.history().await.unwrap().is_empty());
    // Only deploy adopts: a dry-run rollback refuses before adoption.
    let msg = expect_invalid(dry.rollback_last().await);
    assert!(msg.contains("not yet adopted"), "{msg}");
    assert_untouched(&env, "_prax_migrations").await;

    env.teardown().await;
}

#[tokio::test]
async fn read_only_paths_report_verification_failure() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.legacy_table(&["001_init.sql"]).await;
    env.write_migrations();

    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .build()
        .await
        .unwrap();
    let msg = expect_invalid(migrator.status().await);
    assert!(msg.contains("002_users.sql"), "{msg}");
    let dry = env
        .migrator()
        .adoption(env.adoption())
        .dry_run(true)
        .build()
        .await
        .unwrap();
    expect_invalid(dry.deploy().await);
    assert_untouched(&env, "_prax_migrations").await;

    env.teardown().await;
}

#[tokio::test]
async fn rollback_and_resolve_refuse_before_adoption() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.legacy_table(&LEGACY_FILES).await;
    env.exec(&format!("CREATE TABLE {} (id INT)", env.t("sentinel")))
        .await;
    env.write_migrations();
    env.write_down_sql();

    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .build()
        .await
        .unwrap();
    let msg = expect_invalid(migrator.rollback_last().await);
    assert!(msg.contains("not yet adopted"), "{msg}");
    assert!(msg.contains("run deploy first"), "{msg}");
    let msg = expect_invalid(migrator.resolve(M2_ID, true, "manual").await);
    assert!(msg.contains("not yet adopted"), "{msg}");
    let msg = expect_invalid(migrator.resolve(BASELINE_ID, false, "manual").await);
    assert!(msg.contains("not yet adopted"), "{msg}");

    assert_untouched(&env, "_prax_migrations").await;
    assert!(env.table_exists("sentinel").await);

    env.teardown().await;
}

#[tokio::test]
async fn rollback_of_adopted_baseline_refuses() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.legacy_table(&LEGACY_FILES).await;
    env.exec(&format!("CREATE TABLE {} (id INT)", env.t("sentinel")))
        .await;
    env.write_migrations();
    env.write_down_sql();

    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .build()
        .await
        .unwrap();
    migrator.deploy().await.unwrap();

    // m2 was run by prax: it rolls back.
    assert_eq!(
        migrator.rollback_last().await.unwrap(),
        Some(M2_ID.to_string())
    );
    assert!(!env.table_exists("m2_t").await);
    let events_before = migrator.history().await.unwrap().len();

    // The baseline was adopted, never run: refused, in a dry run too.
    let dry = env
        .migrator()
        .adoption(env.adoption())
        .dry_run(true)
        .build()
        .await
        .unwrap();
    let msg = expect_invalid(dry.rollback_last().await);
    assert!(msg.contains("adopted"), "{msg}");
    let msg = expect_invalid(migrator.rollback_last().await);
    assert!(msg.contains("adopted"), "{msg}");
    assert!(msg.contains(BASELINE_ID), "{msg}");

    assert!(env.table_exists("sentinel").await, "baseline down.sql ran");
    assert_eq!(migrator.history().await.unwrap().len(), events_before);

    env.teardown().await;
}

#[tokio::test]
async fn adoption_lock_timeout_retries_then_fails_untouched() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.legacy_table(&LEGACY_FILES).await;
    env.write_migrations();

    // Hold ACCESS SHARE on the legacy table from another connection: reads
    // (and so verification) still work, but the rename's ACCESS EXCLUSIVE
    // lock cannot be granted.
    let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let holder_engine = env.admin.clone();
    let lock_sql = format!(
        "LOCK TABLE {} IN ACCESS SHARE MODE",
        env.t("_prax_migrations")
    );
    let holder = tokio::spawn(async move {
        holder_engine
            .transaction(move |tx| async move {
                tx.batch_execute(&lock_sql).await?;
                let _ = held_tx.send(());
                let _ = release_rx.await;
                Ok(())
            })
            .await
    });
    held_rx.await.expect("lock holder started");

    let policy = LockRetryPolicy {
        timeout: Duration::from_millis(100),
        retries: 2,
        backoff: Duration::from_millis(20),
    };
    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .lock_retry(policy)
        .build()
        .await
        .unwrap();
    let started = std::time::Instant::now();
    // A regression that waits on the lock forever must fail, not hang (and
    // leak the schema and the lock holder).
    let outcome = tokio::time::timeout(Duration::from_secs(10), migrator.deploy()).await;
    let elapsed = started.elapsed();
    let Ok(result) = outcome else {
        let _ = release_tx.send(());
        let _ = holder.await;
        env.teardown().await;
        panic!("deploy still blocked on the legacy table lock after 10s");
    };
    let err = result.unwrap_err();
    assert_eq!(err.sqlstate(), Some("55P03"), "{err:?}");
    // Three attempts of ~100ms each.
    assert!(elapsed >= Duration::from_millis(300), "{elapsed:?}");

    release_tx.send(()).unwrap();
    holder.await.unwrap().unwrap();
    assert_untouched(&env, "_prax_migrations").await;

    env.teardown().await;
}

/// Commits a new row to the legacy table from another connection, once,
/// after the entry set was verified and before the adoption transaction.
struct LateLegacyInsert {
    done: std::sync::atomic::AtomicBool,
    admin: PgEngine,
    table: String,
}

#[async_trait]
impl AdoptionVerifier for LateLegacyInsert {
    async fn verify(
        &self,
        _engine: &PgEngine,
        _config: &AdoptionConfig,
        _baseline: &MigrationFile,
    ) -> MigrateResult<Vec<String>> {
        if self.done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        self.admin
            .batch_execute(&format!(
                "INSERT INTO {} (filename) VALUES ('004_late.sql')",
                self.table
            ))
            .await
            .map_err(MigrationError::from)?;
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn entry_set_changed_during_adoption_rolls_back_in_place() {
    let Some(url) = e2e_url() else {
        return;
    };
    // The condukt case: the legacy table is `_prax_migrations` itself, so
    // the event log is created at the very name the rename just freed.
    let env = Env::new(&url).await;
    env.legacy_table(&LEGACY_FILES).await;
    env.write_migrations();

    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .adoption_verifier(Arc::new(LateLegacyInsert {
            done: Default::default(),
            admin: env.admin.clone(),
            table: env.t("_prax_migrations"),
        }))
        .build()
        .await
        .unwrap();
    let msg = expect_invalid(migrator.deploy().await);
    assert!(msg.contains("changed during adoption"), "{msg}");
    assert!(msg.contains("004_late.sql"), "{msg}");

    // The rename was rolled back: the legacy table is in place with the
    // late row, and there is no event log.
    assert_untouched(&env, "_prax_migrations").await;
    assert_eq!(
        env.count(&format!(
            "SELECT count(*)::bigint AS n FROM {}",
            env.t("_prax_migrations")
        ))
        .await,
        4
    );

    env.teardown().await;
}

#[tokio::test]
async fn status_reports_legacy_applied_at() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.legacy_table(&LEGACY_FILES).await;
    env.exec(&format!(
        "UPDATE {} SET applied_at = CASE filename \
             WHEN '001_init.sql' THEN timestamptz '2024-05-01 00:00:00+00' \
             ELSE timestamptz '2025-01-02 03:04:05+00' END",
        env.t("_prax_migrations")
    ))
    .await;
    env.write_migrations();

    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .build()
        .await
        .unwrap();
    let first = migrator.status().await.unwrap();
    assert_eq!(
        first.applied[0].applied_at,
        time::macros::datetime!(2025-01-02 03:04:05 UTC)
    );
    let second = migrator.status().await.unwrap();
    assert_eq!(first.applied[0].applied_at, second.applied[0].applied_at);

    env.teardown().await;
}

#[tokio::test]
async fn status_applied_at_without_legacy_timestamps_is_the_epoch() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.exec(&format!(
        "CREATE TABLE {} (filename TEXT PRIMARY KEY)",
        env.t("_prax_migrations")
    ))
    .await;
    for f in LEGACY_FILES {
        env.exec(&format!(
            "INSERT INTO {} (filename) VALUES ('{}')",
            env.t("_prax_migrations"),
            f.replace('\'', "''")
        ))
        .await;
    }
    env.write_migrations();

    let migrator = env
        .migrator()
        .adoption(env.adoption())
        .build()
        .await
        .unwrap();
    let status = migrator.status().await.unwrap();
    assert_eq!(
        status.applied[0].applied_at,
        time::OffsetDateTime::UNIX_EPOCH
    );

    env.teardown().await;
}

/// Run `sql` (one boolean column `col`) with `$1 = schema` on `engine`.
async fn check_format(
    engine: &PgEngine,
    sql: &str,
    schema: &str,
    col: &str,
) -> MigrateResult<bool> {
    let rows = engine
        .aggregate_query(
            sql,
            vec![prax_query::filter::FilterValue::String(schema.to_string())],
        )
        .await
        .map_err(MigrationError::from)?;
    match rows[0].get(col) {
        Some(prax_query::filter::FilterValue::Bool(b)) => Ok(*b),
        other => panic!("unexpected {col} value {other:?}"),
    }
}

/// What a role with only USAGE on the schemas, and no privilege on any
/// tracking table, sees.
struct LimitedRoleView {
    legacy_status: MigrateResult<prax_migrate::MigrationStatus>,
    v1_status: MigrateResult<prax_migrate::MigrationStatus>,
    v1_check: MigrateResult<bool>,
    v2_check_on_v1: MigrateResult<bool>,
    v2_check_on_log: MigrateResult<bool>,
    v1_check_on_log: MigrateResult<bool>,
}

#[tokio::test]
async fn detection_does_not_depend_on_table_privileges() {
    let Some(url) = e2e_url() else {
        return;
    };
    let mut env = Env::new(&url).await;
    // `env.schema`: a legacy table. `v1`: a V1 table. `log`: an event log.
    env.legacy_table(&LEGACY_FILES).await;
    let v1 = new_schema_name();
    let log = new_schema_name();
    for schema in [&v1, &log] {
        env.exec(&format!("CREATE SCHEMA \"{schema}\"")).await;
        env.guards.push(DropGuard::schema(&url, schema));
        env.extra_schemas.push(schema.clone());
    }
    env.exec(&format!(
        "CREATE TABLE \"{v1}\"._prax_migrations (id VARCHAR(255) PRIMARY KEY, \
         checksum VARCHAR(64) NOT NULL, rolled_back BOOLEAN NOT NULL DEFAULT FALSE)"
    ))
    .await;
    PgMigrator::builder()
        .url(url.clone())
        .migrations_dir(env.dir.path())
        .schema(log.clone())
        .lock_key(env.lock_key)
        .build()
        .await
        .unwrap()
        .deploy()
        .await
        .unwrap();

    let role = format!("prax_t_role_{}", uuid::Uuid::new_v4().simple());
    let _role_guard = DropGuard::role(&url, &role);
    let db = url
        .rsplit('/')
        .next()
        .unwrap()
        .split('?')
        .next()
        .unwrap()
        .to_string();
    env.exec(&format!(
        "CREATE ROLE \"{role}\" LOGIN PASSWORD 'pw'; \
         GRANT CONNECT ON DATABASE \"{db}\" TO \"{role}\"; \
         GRANT USAGE ON SCHEMA \"{}\", \"{v1}\", \"{log}\" TO \"{role}\"",
        env.schema
    ))
    .await;
    let (scheme_user, rest) = url.split_once('@').expect("url has credentials");
    let scheme = scheme_user.split("://").next().unwrap();
    let role_url = format!("{scheme}://{role}:pw@{rest}");

    let view = {
        let pool = PgPoolBuilder::new()
            .url(role_url.clone())
            .max_connections(1)
            .connection_timeout(Duration::from_secs(10))
            .build()
            .await
            .expect("connect as limited role");
        let engine = PgEngine::new(pool.clone());
        let as_role = |schema: &str| {
            PgMigrator::builder()
                .url(role_url.clone())
                .migrations_dir(env.dir.path())
                .schema(schema.to_string())
                .lock_key(env.lock_key)
        };
        let view = LimitedRoleView {
            legacy_status: as_role(&env.schema).build().await.unwrap().status().await,
            v1_status: as_role(&v1).build().await.unwrap().status().await,
            v1_check: check_format(
                &engine,
                prax_migrate::bootstrap::CHECK_V1_FORMAT_SQL,
                &v1,
                "has_v1_format",
            )
            .await,
            v2_check_on_v1: check_format(
                &engine,
                prax_migrate::bootstrap::CHECK_V2_FORMAT_SQL,
                &v1,
                "has_v2_format",
            )
            .await,
            v2_check_on_log: check_format(
                &engine,
                prax_migrate::bootstrap::CHECK_V2_FORMAT_SQL,
                &log,
                "has_v2_format",
            )
            .await,
            v1_check_on_log: check_format(
                &engine,
                prax_migrate::bootstrap::CHECK_V1_FORMAT_SQL,
                &log,
                "has_v1_format",
            )
            .await,
        };
        pool.close();
        view
    };

    // Clean up before asserting: drop the schemas (and with them the
    // USAGE grants), revoke the database grant, then drop the role.
    let admin = env.admin.clone();
    env.teardown().await;
    let cleanup = admin
        .batch_execute(&format!(
            "REVOKE ALL ON DATABASE \"{db}\" FROM \"{role}\"; DROP ROLE \"{role}\""
        ))
        .await;
    cleanup.expect("drop limited role");

    // A legacy table the role cannot read is still recognised (refused as
    // an unconfigured legacy table), not taken for an empty schema.
    let msg = expect_invalid(view.legacy_status);
    assert!(msg.contains("Configure adoption"), "{msg}");
    assert!(msg.contains("adoption"), "{msg}");
    let msg = expect_invalid(view.v1_status);
    assert!(msg.contains("V1"), "{msg}");
    assert!(view.v1_check.unwrap());
    assert!(!view.v2_check_on_v1.unwrap());
    assert!(view.v2_check_on_log.unwrap());
    assert!(!view.v1_check_on_log.unwrap());
}
