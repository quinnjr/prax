//! PRAX_E2E-gated tests for `PgMigrator::deploy` and the Postgres executor.
#![cfg(feature = "postgres")]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use prax_migrate::event::{EventData, EventType, MigrationEvent};
use prax_migrate::postgres::{BoxFuture, DataStepFn, PgMigrator, PgMigratorBuilder};
use prax_migrate::{LockRetryPolicy, MigrateResult, MigrationError};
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

/// Per-test schema, migrations directory and lock key, so tests can run in
/// parallel against one database.
struct Env {
    url: String,
    admin: PgEngine,
    schema: String,
    dir: TempDir,
    lock_key: i64,
    /// Drops the schema even if the test panics.
    _guard: DropGuard,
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
        let schema = format!("prax_t_{}", uuid::Uuid::new_v4().simple());
        let lock_key = uuid::Uuid::new_v4().as_u64_pair().0 as i64;
        Self {
            url: url.to_owned(),
            admin: PgEngine::new(pool),
            _guard: DropGuard::schema(url, &schema),
            schema,
            dir: tempfile::tempdir().expect("tempdir"),
            lock_key,
        }
    }

    fn migrator(&self) -> PgMigratorBuilder {
        PgMigrator::builder()
            .url(self.url.clone())
            .migrations_dir(self.dir.path())
            .schema(self.schema.clone())
            .lock_key(self.lock_key)
    }

    /// Schema-qualified, quoted table name.
    fn t(&self, table: &str) -> String {
        format!("\"{}\".\"{}\"", self.schema, table)
    }

    async fn create_schema(&self) {
        self.exec(&format!("CREATE SCHEMA \"{}\"", self.schema))
            .await;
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

    async fn table_exists(&self, table: &str) -> bool {
        self.count(&format!(
            "SELECT count(*)::bigint AS n FROM information_schema.tables \
             WHERE table_schema = '{}' AND table_name = '{}'",
            self.schema, table
        ))
        .await
            == 1
    }

    async fn teardown(self) {
        self.exec(&format!(
            "DROP SCHEMA IF EXISTS \"{}\" CASCADE",
            self.schema
        ))
        .await;
    }
}

/// Write `<dir>/<id>_<name>/up.sql`.
fn write_simple(dir: &Path, dir_name: &str, up: &str) {
    let d = dir.join(dir_name);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("up.sql"), up).unwrap();
}

/// Write a migration directory with a `migration.toml` and step files.
fn write_manifest(dir: &Path, dir_name: &str, manifest: &str, files: &[(&str, &str)]) {
    let d = dir.join(dir_name);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("migration.toml"), manifest).unwrap();
    for (name, content) in files {
        std::fs::write(d.join(name), content).unwrap();
    }
}

fn of_type(events: &[MigrationEvent], ty: EventType) -> Vec<&MigrationEvent> {
    events.iter().filter(|e| e.event_type == ty).collect()
}

fn data_step<F>(f: F) -> DataStepFn
where
    F: for<'a> Fn(&'a PgEngine) -> BoxFuture<'a, MigrateResult<()>> + Send + Sync + 'static,
{
    Arc::new(f)
}

#[tokio::test]
async fn deploys_pending_in_order_and_is_idempotent() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let t = env.t("items");
    write_simple(
        env.dir.path(),
        "20240101000000_create",
        &format!("CREATE TABLE {t} (id INT PRIMARY KEY);"),
    );
    // Depends on the first migration having run.
    write_simple(
        env.dir.path(),
        "20240102000000_seed",
        &format!("INSERT INTO {t} (id) VALUES (1);"),
    );

    let migrator = env.migrator().build().await.unwrap();
    let first = migrator.deploy().await.unwrap();
    assert_eq!(first.applied_count, 2);
    assert_eq!(
        first.applied_migrations,
        vec!["20240101000000".to_string(), "20240102000000".to_string()]
    );
    assert_eq!(
        env.count(&format!("SELECT count(*)::bigint AS n FROM {t}"))
            .await,
        1
    );

    let second = migrator.deploy().await.unwrap();
    assert_eq!(second.applied_count, 0);

    let events = migrator.history().await.unwrap();
    assert_eq!(of_type(&events, EventType::StepApplied).len(), 2);
    assert_eq!(of_type(&events, EventType::Applied).len(), 2);

    let status = migrator.status().await.unwrap();
    assert_eq!(status.total_applied, 2);
    assert_eq!(status.total_pending, 0);

    env.teardown().await;
}

#[tokio::test]
async fn concurrent_deploys_apply_once() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let t = env.t("once");
    // The sleep keeps the first deploy holding the lock while the second
    // one starts.
    write_simple(
        env.dir.path(),
        "20240101000000_once",
        &format!("CREATE TABLE {t} (id INT); SELECT pg_sleep(0.5);"),
    );

    let a = env.migrator().build().await.unwrap();
    let b = env.migrator().build().await.unwrap();
    let (ra, rb) = tokio::join!(a.deploy(), b.deploy());
    let (ra, rb) = (ra.unwrap(), rb.unwrap());
    assert_eq!(ra.applied_count + rb.applied_count, 1);
    assert!(env.table_exists("once").await);

    let events = a.history().await.unwrap();
    assert_eq!(of_type(&events, EventType::Applied).len(), 1);
    assert_eq!(of_type(&events, EventType::StepApplied).len(), 1);

    env.teardown().await;
}

const TWO_STEPS: &str = "[[steps]]\nsql = \"01.sql\"\n\n[[steps]]\nsql = \"02.sql\"\n";

#[tokio::test]
async fn resume_after_partial_failure() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let a = env.t("a");
    let b = env.t("b");
    let step0 = format!("CREATE TABLE {a} (id INT);");
    write_manifest(
        env.dir.path(),
        "20240101000000_two",
        TWO_STEPS,
        &[
            ("01.sql", &step0),
            ("02.sql", "SELECT * FROM prax_no_such_table;"),
        ],
    );

    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap_err();
    assert!(env.table_exists("a").await);
    let events = migrator.history().await.unwrap();
    assert_eq!(of_type(&events, EventType::StepApplied).len(), 1);
    assert_eq!(of_type(&events, EventType::Applied).len(), 0);
    assert_eq!(of_type(&events, EventType::Failed).len(), 1);

    // Fix only the failed step. Re-running step 0 would fail with
    // "relation already exists".
    std::fs::write(
        env.dir.path().join("20240101000000_two/02.sql"),
        format!("CREATE TABLE {b} (id INT);"),
    )
    .unwrap();
    let result = migrator.deploy().await.unwrap();
    assert_eq!(result.applied_count, 1);
    assert!(env.table_exists("b").await);

    let events = migrator.history().await.unwrap();
    let steps: Vec<usize> = of_type(&events, EventType::StepApplied)
        .iter()
        .map(|e| match &e.event_data {
            EventData::StepApplied { step_index, .. } => *step_index,
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(steps, vec![0, 1]);
    assert_eq!(of_type(&events, EventType::Applied).len(), 1);
    assert_eq!(migrator.status().await.unwrap().total_pending, 0);

    env.teardown().await;
}

#[tokio::test]
async fn resume_refuses_when_completed_step_changed() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let a = env.t("a");
    let b = env.t("b");
    write_manifest(
        env.dir.path(),
        "20240101000000_two",
        TWO_STEPS,
        &[
            ("01.sql", &format!("CREATE TABLE {a} (id INT);")),
            ("02.sql", "SELECT * FROM prax_no_such_table;"),
        ],
    );

    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap_err();

    // Edit the already-applied step as well as the failed one.
    let dir = env.dir.path().join("20240101000000_two");
    std::fs::write(dir.join("01.sql"), format!("CREATE TABLE {a} (id BIGINT);")).unwrap();
    std::fs::write(dir.join("02.sql"), format!("CREATE TABLE {b} (id INT);")).unwrap();

    let err = migrator.deploy().await.unwrap_err();
    match &err {
        MigrationError::InvalidMigration(msg) => {
            assert!(msg.contains("20240101000000"), "{msg}");
            assert!(msg.contains("01.sql"), "{msg}");
        }
        other => panic!("expected InvalidMigration, got {other:?}"),
    }
    assert!(!env.table_exists("b").await);
    let events = migrator.history().await.unwrap();
    assert_eq!(of_type(&events, EventType::StepApplied).len(), 1);
    assert_eq!(of_type(&events, EventType::Applied).len(), 0);

    env.teardown().await;
}

#[tokio::test]
async fn rust_step_shares_tx_with_its_event() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.create_schema().await;
    let t = env.t("rows");
    env.exec(&format!("CREATE TABLE {t} (id INT)")).await;
    write_manifest(
        env.dir.path(),
        "20240101000000_data",
        "[[steps]]\nrust = \"insert_then_fail\"\n",
        &[],
    );

    let insert_sql = format!("INSERT INTO {t} (id) VALUES (1)");
    let f = data_step(move |tx| {
        let sql = insert_sql.clone();
        Box::pin(async move {
            tx.batch_execute(&sql).await?;
            Err(MigrationError::other("data step failed after insert"))
        })
    });
    let migrator = env
        .migrator()
        .data_step("insert_then_fail", f)
        .build()
        .await
        .unwrap();
    let err = migrator.deploy().await.unwrap_err();
    assert!(
        err.to_string().contains("data step failed after insert"),
        "{err}"
    );
    assert_eq!(
        env.count(&format!("SELECT count(*)::bigint AS n FROM {t}"))
            .await,
        0
    );
    let events = migrator.history().await.unwrap();
    assert!(of_type(&events, EventType::StepApplied).is_empty());
    assert!(of_type(&events, EventType::Applied).is_empty());

    env.teardown().await;
}

#[tokio::test]
async fn rust_step_applies_and_commits() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let t = env.t("rows");
    write_manifest(
        env.dir.path(),
        "20240101000000_data",
        "[[steps]]\nsql = \"01.sql\"\n\n[[steps]]\nrust = \"seed\"\n",
        &[("01.sql", &format!("CREATE TABLE {t} (id INT);"))],
    );
    let insert_sql = format!("INSERT INTO {t} (id) VALUES (7)");
    let f = data_step(move |tx| {
        let sql = insert_sql.clone();
        Box::pin(async move {
            tx.batch_execute(&sql).await?;
            Ok(())
        })
    });
    let migrator = env.migrator().data_step("seed", f).build().await.unwrap();
    assert_eq!(migrator.deploy().await.unwrap().applied_count, 1);
    assert_eq!(
        env.count(&format!("SELECT count(*)::bigint AS n FROM {t}"))
            .await,
        1
    );

    env.teardown().await;
}

#[tokio::test]
async fn unregistered_rust_step_fails_before_any_apply() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_simple(
        env.dir.path(),
        "20240101000000_first",
        &format!("CREATE TABLE {} (id INT);", env.t("first")),
    );
    write_manifest(
        env.dir.path(),
        "20240102000000_second",
        "[[steps]]\nrust = \"unknown\"\n",
        &[],
    );

    let migrator = env.migrator().build().await.unwrap();
    let err = migrator.deploy().await.unwrap_err();
    match &err {
        MigrationError::RustStepNeedsApplication {
            migration_id,
            step_name,
        } => {
            assert_eq!(migration_id, "20240102000000");
            assert_eq!(step_name, "unknown");
        }
        other => panic!("expected RustStepNeedsApplication, got {other:?}"),
    }
    assert!(!env.table_exists("first").await);

    env.teardown().await;
}

#[tokio::test]
async fn lock_timeout_exhausts_retries_cleanly() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.create_schema().await;
    let t = env.t("locked");
    env.exec(&format!("CREATE TABLE {t} (id INT)")).await;
    write_simple(
        env.dir.path(),
        "20240101000000_alter",
        &format!("ALTER TABLE {t} ADD COLUMN c INT;"),
    );

    // Another session holds the table lock for the whole deploy.
    let config = prax_postgres::PgConfig::from_url(url.clone()).unwrap();
    let holder = prax_postgres::connect_standalone(&config).await.unwrap();
    holder
        .batch_execute(&format!("BEGIN; LOCK TABLE {t} IN ACCESS EXCLUSIVE MODE"))
        .await
        .unwrap();

    let migrator = env
        .migrator()
        .lock_retry(LockRetryPolicy {
            timeout: Duration::from_millis(100),
            retries: 2,
            backoff: Duration::from_millis(50),
        })
        .build()
        .await
        .unwrap();
    let err = migrator.deploy().await.unwrap_err();
    assert_eq!(err.sqlstate(), Some("55P03"), "{err:?}");
    // The server's message survives, not just the driver's "db error".
    assert!(err.to_string().contains("lock timeout"), "{err}");

    holder.batch_execute("ROLLBACK").await.unwrap();
    drop(holder);

    let events = migrator.history().await.unwrap();
    let failed = of_type(&events, EventType::Failed);
    assert_eq!(failed.len(), 3);
    for event in failed {
        match &event.event_data {
            EventData::Failed { error, .. } => {
                assert!(error.contains("lock timeout"), "{error}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(of_type(&events, EventType::StepApplied).is_empty());
    assert!(of_type(&events, EventType::Applied).is_empty());
    assert_eq!(
        env.count(&format!(
            "SELECT count(*)::bigint AS n FROM information_schema.columns \
             WHERE table_schema = '{}' AND table_name = 'locked' AND column_name = 'c'",
            env.schema
        ))
        .await,
        0
    );

    env.teardown().await;
}

#[tokio::test]
async fn failed_non_transactional_step_is_not_retried() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.create_schema().await;
    let t = env.t("cic");
    env.exec(&format!("CREATE TABLE {t} (id INT)")).await;
    write_manifest(
        env.dir.path(),
        "20240101000000_cic",
        "[[steps]]\nsql = \"01.sql\"\ntransactional = false\n",
        &[(
            "01.sql",
            &format!("CREATE INDEX CONCURRENTLY IF NOT EXISTS cic_id ON {t} (id)"),
        )],
    );

    // An open write transaction on the table: CREATE INDEX CONCURRENTLY
    // creates its (invalid) index, then waits for that transaction and hits
    // lock_timeout.
    let config = prax_postgres::PgConfig::from_url(url.clone()).unwrap();
    let holder = prax_postgres::connect_standalone(&config).await.unwrap();
    holder
        .batch_execute(&format!("BEGIN; INSERT INTO {t} VALUES (1)"))
        .await
        .unwrap();

    let migrator = env
        .migrator()
        .lock_retry(LockRetryPolicy {
            timeout: Duration::from_millis(200),
            retries: 2,
            backoff: Duration::from_millis(50),
        })
        .build()
        .await
        .unwrap();
    let outcome = migrator.deploy().await;
    // End the holder before any assertion: a panic with it open would block
    // the schema guard's DROP SCHEMA.
    holder.batch_execute("ROLLBACK").await.unwrap();
    drop(holder);

    let err = outcome.unwrap_err();
    assert_eq!(err.sqlstate(), Some("55P03"), "{err:?}");
    let text = err.to_string();
    assert!(text.contains("lock timeout"), "{text}");
    // The error tells the operator how to find the leftover index.
    assert!(text.contains("pg_index.indisvalid"), "{text}");

    // One attempt, one Failed event; never recorded as applied.
    let events = migrator.history().await.unwrap();
    assert_eq!(of_type(&events, EventType::Failed).len(), 1, "{events:?}");
    assert!(of_type(&events, EventType::StepApplied).is_empty());
    assert!(of_type(&events, EventType::Applied).is_empty());
    // The failed attempt left an INVALID index behind, which a retry with
    // IF NOT EXISTS would have kept while reporting success.
    assert_eq!(
        env.count(&format!(
            "SELECT count(*)::bigint AS n FROM pg_index i \
             JOIN pg_class c ON c.oid = i.indexrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = '{}' AND c.relname = 'cic_id' AND NOT i.indisvalid",
            env.schema
        ))
        .await,
        1
    );
    assert_eq!(
        migrator.status().await.unwrap().pending,
        vec!["20240101000000"]
    );

    env.teardown().await;
}

#[tokio::test]
async fn drop_legacy_step_is_noop_on_fresh_db() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let manifest = format!(
        "[[steps]]\nsql = \"01.sql\"\n\n[[steps]]\ndrop_legacy = [\n  \
         {{ trigger = \"legacy_trg\", table = \"t\", schema = \"{s}\" }},\n  \
         {{ function = \"legacy_fn\", args = \"\", schema = \"{s}\" }},\n]\n",
        s = env.schema
    );
    write_manifest(
        env.dir.path(),
        "20240101000000_drop",
        &manifest,
        &[("01.sql", &format!("CREATE TABLE {} (id INT);", env.t("t")))],
    );

    let migrator = env.migrator().build().await.unwrap();
    assert_eq!(migrator.deploy().await.unwrap().applied_count, 1);
    let events = migrator.history().await.unwrap();
    assert_eq!(of_type(&events, EventType::StepApplied).len(), 2);

    env.teardown().await;
}

#[tokio::test]
async fn non_transactional_steps_run_outside_a_transaction_with_lock_timeout() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let t = env.t("big");
    // `VACUUM` refuses to run inside a transaction block. (`CREATE INDEX
    // CONCURRENTLY` would too, but it also waits for every older snapshot in
    // the database, which makes it flaky on a shared test database.)
    let manifest = "[[steps]]\nsql = \"01.sql\"\n\n\
                    [[steps]]\nsql = \"02.sql\"\ntransactional = false\n\n\
                    [[steps]]\nrust = \"check_session\"\ntransactional = false\n";
    write_manifest(
        env.dir.path(),
        "20240101000000_vacuum",
        manifest,
        &[
            ("01.sql", &format!("CREATE TABLE {t} (id INT);")),
            ("02.sql", &format!("VACUUM {t}")),
        ],
    );

    // The non-transactional session carries the policy's lock_timeout.
    let check = data_step(|engine| {
        Box::pin(async move {
            let rows = engine
                .aggregate_query("SELECT current_setting('lock_timeout') AS v", Vec::new())
                .await?;
            match rows[0].get("v") {
                Some(prax_query::filter::FilterValue::String(v)) if v == "1234ms" => Ok(()),
                other => Err(MigrationError::other(format!(
                    "unexpected lock_timeout {other:?}"
                ))),
            }
        })
    });
    let migrator = env
        .migrator()
        .lock_retry(LockRetryPolicy {
            timeout: Duration::from_millis(1234),
            retries: 0,
            backoff: Duration::from_millis(0),
        })
        .data_step("check_session", check)
        .build()
        .await
        .unwrap();
    assert_eq!(migrator.deploy().await.unwrap().applied_count, 1);
    let events = migrator.history().await.unwrap();
    assert_eq!(of_type(&events, EventType::StepApplied).len(), 3);

    env.teardown().await;
}

#[tokio::test]
async fn dry_run_applies_nothing() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_simple(
        env.dir.path(),
        "20240101000000_one",
        &format!("CREATE TABLE {} (id INT);", env.t("one")),
    );

    // Fresh database: nothing is created, not even the event log.
    let dry = env.migrator().dry_run(true).build().await.unwrap();
    let result = dry.deploy().await.unwrap();
    assert_eq!(result.applied_count, 0);
    assert_eq!(
        result.applied_migrations,
        vec!["20240101000000".to_string()]
    );
    assert!(!env.table_exists("one").await);
    assert!(!env.table_exists("_prax_migrations").await);

    // Existing event log: only the new migration is reported.
    env.migrator()
        .build()
        .await
        .unwrap()
        .deploy()
        .await
        .unwrap();
    write_simple(
        env.dir.path(),
        "20240102000000_two",
        &format!("CREATE TABLE {} (id INT);", env.t("two")),
    );
    let result = dry.deploy().await.unwrap();
    assert_eq!(result.applied_count, 0);
    assert_eq!(
        result.applied_migrations,
        vec!["20240102000000".to_string()]
    );
    assert!(!env.table_exists("two").await);
    let events = dry.history().await.unwrap();
    assert_eq!(of_type(&events, EventType::Applied).len(), 1);

    env.teardown().await;
}

#[tokio::test]
async fn resolve_marks_applied_and_rolled_back() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_manifest(
        env.dir.path(),
        "20240101000000_two",
        TWO_STEPS,
        &[
            ("01.sql", &format!("CREATE TABLE {} (id INT);", env.t("a"))),
            ("02.sql", "SELECT * FROM prax_no_such_table;"),
        ],
    );
    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap_err();

    // The operator reverts step 0 by hand and marks the attempt rolled back:
    // the next deploy starts again from step 0.
    env.exec(&format!("DROP TABLE {}", env.t("a"))).await;
    migrator
        .resolve("20240101000000", false, "reverted by hand")
        .await
        .unwrap();
    std::fs::write(
        env.dir.path().join("20240101000000_two/02.sql"),
        format!("CREATE TABLE {} (id INT);", env.t("b")),
    )
    .unwrap();
    assert_eq!(migrator.deploy().await.unwrap().applied_count, 1);
    assert!(env.table_exists("a").await);
    assert!(env.table_exists("b").await);

    // Marking an unapplied migration applied records it without running it.
    write_simple(
        env.dir.path(),
        "20240102000000_skip",
        &format!("CREATE TABLE {} (id INT);", env.t("skipped")),
    );
    migrator
        .resolve("20240102000000", true, "applied out of band")
        .await
        .unwrap();
    assert_eq!(migrator.deploy().await.unwrap().applied_count, 0);
    assert!(!env.table_exists("skipped").await);
    assert_eq!(migrator.status().await.unwrap().total_pending, 0);

    // Unknown migrations are refused.
    migrator
        .resolve("29990101000000", true, "x")
        .await
        .unwrap_err();

    env.teardown().await;
}

#[tokio::test]
async fn rollback_last_runs_down_sql() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let d = env.dir.path().join("20240101000000_t");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
        d.join("up.sql"),
        format!("CREATE TABLE {} (id INT);", env.t("t")),
    )
    .unwrap();
    std::fs::write(d.join("down.sql"), format!("DROP TABLE {};", env.t("t"))).unwrap();

    let migrator = env.migrator().build().await.unwrap();
    assert_eq!(migrator.rollback_last().await.unwrap(), None);
    migrator.deploy().await.unwrap();
    assert!(env.table_exists("t").await);

    assert_eq!(
        migrator.rollback_last().await.unwrap(),
        Some("20240101000000".to_string())
    );
    assert!(!env.table_exists("t").await);
    let events = migrator.history().await.unwrap();
    assert_eq!(of_type(&events, EventType::RolledBack).len(), 1);
    assert_eq!(migrator.status().await.unwrap().total_pending, 1);

    // Re-deploy applies it again from scratch.
    assert_eq!(migrator.deploy().await.unwrap().applied_count, 1);
    assert!(env.table_exists("t").await);

    env.teardown().await;
}

/// Needs no database: the directory is checked before connecting.
#[tokio::test]
async fn build_refuses_a_missing_or_non_directory_migrations_dir() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("no_such_dir");
    let err = match PgMigrator::builder()
        .url("postgres://u:p@127.0.0.1:1/db")
        .migrations_dir(&missing)
        .build()
        .await
    {
        Ok(_) => panic!("build must refuse a missing migrations directory"),
        Err(e) => e,
    };
    let msg = err.to_string();
    assert!(
        msg.contains("no_such_dir") && msg.contains("does not exist"),
        "{msg}"
    );

    let file = temp.path().join("a_file");
    std::fs::write(&file, "").unwrap();
    let err = match PgMigrator::builder()
        .url("postgres://u:p@127.0.0.1:1/db")
        .migrations_dir(&file)
        .build()
        .await
    {
        Ok(_) => panic!("build must refuse a file as migrations directory"),
        Err(e) => e,
    };
    let msg = err.to_string();
    assert!(
        msg.contains("a_file") && msg.contains("not a directory"),
        "{msg}"
    );
}

/// Needs no database: an unreachable server is a typed `ConnectionFailed`,
/// so callers (such as `prax migrate dev`) can tell it from other errors.
#[tokio::test]
async fn status_against_an_unreachable_database_is_connection_failed() {
    let temp = tempfile::tempdir().unwrap();
    let migrator = PgMigrator::builder()
        .url("postgres://u:p@127.0.0.1:1/db")
        .migrations_dir(temp.path())
        .build()
        .await
        .expect("build does not connect");
    let err = migrator.status().await.unwrap_err();
    assert!(
        matches!(err, MigrationError::ConnectionFailed(_)),
        "{err:?}"
    );
}

/// Deploy against an unreachable database fails as `ConnectionFailed`
/// (connecting for the advisory lock), not as a lock failure.
#[tokio::test]
async fn deploy_against_an_unreachable_database_is_connection_failed() {
    let temp = tempfile::tempdir().unwrap();
    let migrator = PgMigrator::builder()
        .url("postgres://u:p@127.0.0.1:1/db")
        .migrations_dir(temp.path())
        .build()
        .await
        .expect("build does not connect");
    let err = migrator.deploy().await.unwrap_err();
    assert!(
        matches!(err, MigrationError::ConnectionFailed(_)),
        "{err:?}"
    );
    assert!(err.to_string().contains("connect"), "{err}");
}

/// A wrong password is not "could not connect": the server answered, and
/// the error carries its message (28P01) for status, deploy and history.
#[tokio::test]
async fn wrong_password_reports_the_servers_message() {
    let Some(url) = e2e_url() else {
        return;
    };
    // `scheme://user[:password]@host...` with the password replaced.
    let (scheme, rest) = url.split_once("://").unwrap();
    let (userinfo, host) = rest.split_once('@').expect("POSTGRES_URL has a user");
    let user = userinfo.split(':').next().unwrap();
    let wrong = format!("{scheme}://{user}:not-the-password@{host}");
    let temp = tempfile::tempdir().unwrap();
    write_simple(temp.path(), "20240101000000_t", "SELECT 1;");
    let migrator = PgMigrator::builder()
        .url(wrong)
        .migrations_dir(temp.path())
        .schema(format!("prax_t_{}", uuid::Uuid::new_v4().simple()))
        .build()
        .await
        .expect("build does not connect");
    for err in [
        migrator.status().await.unwrap_err(),
        migrator.deploy().await.unwrap_err(),
        migrator.history().await.unwrap_err(),
    ] {
        assert!(
            !matches!(err, MigrationError::ConnectionFailed(_)),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("28P01"), "{msg}");
        assert!(msg.contains("password authentication failed"), "{msg}");
        assert!(!msg.contains("Could not connect"), "{msg}");
    }
}

#[tokio::test]
async fn deploy_and_status_refuse_a_vanished_migrations_dir() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let dir = env.dir.path().join("migrations");
    write_simple(
        &dir,
        "20240101000000_t",
        &format!("CREATE TABLE {} (id INT);", env.t("t")),
    );
    let migrator = env.migrator().migrations_dir(&dir).build().await.unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    let err = migrator.deploy().await.unwrap_err();
    assert!(err.to_string().contains("does not exist"), "{err}");
    let err = migrator.status().await.unwrap_err();
    assert!(err.to_string().contains("does not exist"), "{err}");
    assert!(!env.table_exists("t").await);

    env.teardown().await;
}

#[tokio::test]
async fn deploy_warns_about_applied_migrations_missing_on_disk() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_simple(
        env.dir.path(),
        "20240101000000_a",
        &format!("CREATE TABLE {} (id INT);", env.t("a")),
    );
    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap();

    std::fs::remove_dir_all(env.dir.path().join("20240101000000_a")).unwrap();
    write_simple(
        env.dir.path(),
        "20240102000000_b",
        &format!("CREATE TABLE {} (id INT);", env.t("b")),
    );
    let result = migrator.deploy().await.unwrap();
    assert_eq!(result.applied_migrations, vec!["20240102000000"]);
    assert!(
        result
            .warnings
            .iter()
            .any(|w| w.contains("20240101000000") && w.contains("no migration directory")),
        "{:?}",
        result.warnings
    );
    // Nothing new to apply: the warning still shows.
    let result = migrator.deploy().await.unwrap();
    assert_eq!(result.applied_count, 0);
    assert_eq!(result.warnings.len(), 1, "{:?}", result.warnings);
    // So does a dry run.
    let dry = env.migrator().dry_run(true).build().await.unwrap();
    let result = dry.deploy().await.unwrap();
    assert!(
        result.warnings.iter().any(|w| w.contains("20240101000000")),
        "{:?}",
        result.warnings
    );

    env.teardown().await;
}

#[tokio::test]
async fn session_settings_do_not_leak_between_steps() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    // An unqualified table that resolves only under the default search_path.
    let table = format!("prax_sp_{}", uuid::Uuid::new_v4().simple());
    env.exec(&format!("CREATE TABLE public.{table} (n INT)"))
        .await;
    // A plain SET outlives its transaction on the pooled connection.
    write_simple(
        env.dir.path(),
        "20240101000000_set",
        "SET search_path = 'nowhere';",
    );
    for n in 1..=8 {
        write_simple(
            env.dir.path(),
            &format!("2024010200000{n}_insert"),
            &format!("INSERT INTO {table} (n) SELECT {n} FROM pg_sleep(0.01);"),
        );
    }

    let migrator = env.migrator().build().await.unwrap();
    let result = migrator.deploy().await;
    let rows = env
        .count(&format!("SELECT count(*)::bigint AS n FROM public.{table}"))
        .await;
    env.exec(&format!("DROP TABLE public.{table}")).await;
    assert_eq!(result.unwrap().applied_count, 9);
    assert_eq!(rows, 8);

    env.teardown().await;
}

#[tokio::test]
async fn build_requires_url() {
    let err = PgMigrator::builder().build().await.err().unwrap();
    assert!(err.to_string().contains("url"), "{err}");
}

#[tokio::test]
async fn build_refuses_an_invalid_lock_timeout() {
    for timeout in [Duration::ZERO, Duration::from_micros(500)] {
        let err = PgMigrator::builder()
            .url("postgres://u@localhost/db")
            .lock_retry(LockRetryPolicy {
                timeout,
                ..Default::default()
            })
            .build()
            .await
            .err()
            .expect("an invalid lock timeout is refused");
        assert!(err.to_string().contains("lock timeout"), "{err}");
    }
}

fn save_resolutions(dir: &Path, resolutions: Vec<prax_migrate::Resolution>) {
    let mut config = prax_migrate::ResolutionConfig::new();
    for r in resolutions {
        config.add(r).expect("add resolution");
    }
    let path = dir.join("resolutions.toml");
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current()
            .block_on(config.save(&path))
            .expect("save resolutions.toml")
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn accept_checksum_lets_a_changed_migration_through() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let up = format!("CREATE TABLE {} (id INT);", env.t("acc"));
    write_simple(env.dir.path(), "20240101000000_acc", &up);
    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap();

    // Not applied yet, or unchanged: nothing to accept.
    write_simple(env.dir.path(), "20240102000000_later", "SELECT 1;");
    let err = migrator
        .accept_checksum("20240102000000", "x")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not applied"), "{err}");
    std::fs::remove_dir_all(env.dir.path().join("20240102000000_later")).unwrap();
    let err = migrator
        .accept_checksum("20240101000000", "x")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already matches"), "{err}");

    // The file changes after it was applied: deploy refuses, pointing at
    // the fix.
    write_simple(
        env.dir.path(),
        "20240101000000_acc",
        &format!("{up}\n-- reformatted"),
    );
    let err = migrator.deploy().await.unwrap_err();
    assert!(
        matches!(err, MigrationError::ChecksumMismatch { .. }),
        "{err:?}"
    );
    assert!(
        err.to_string()
            .contains("prax migrate resolve --checksum 20240101000000"),
        "{err}"
    );

    // Accept it, by directory name: deploy goes through.
    migrator
        .accept_checksum("20240101000000_acc", "comment added")
        .await
        .unwrap();
    assert_eq!(migrator.deploy().await.unwrap().applied_count, 0);
    let events = migrator.history().await.unwrap();
    let resolved = of_type(&events, EventType::Resolved);
    assert_eq!(resolved.len(), 1);
    match &resolved[0].event_data {
        EventData::Resolved {
            resolution_type,
            old_checksum,
            new_checksum,
            reason,
            ..
        } => {
            assert_eq!(resolution_type, "checksum");
            assert_eq!(
                old_checksum.as_deref(),
                Some(prax_migrate::file::compute_checksum(&up).as_str())
            );
            assert_eq!(
                new_checksum.as_deref(),
                Some(
                    prax_migrate::file::compute_checksum(&format!("{up}\n-- reformatted")).as_str()
                )
            );
            assert_eq!(reason, "comment added");
        }
        other => panic!("expected Resolved, got {other:?}"),
    }
    assert_eq!(migrator.status().await.unwrap().total_applied, 1);
    env.teardown().await;
}

/// A baseline from resolutions.toml is recorded as a baseline (never rolled
/// back), its Rust steps need no registration, and accepting a changed
/// checksum keeps the rollback protection.
#[tokio::test(flavor = "multi_thread")]
async fn accept_checksum_keeps_baseline_rollback_protection() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_manifest(
        env.dir.path(),
        "20240101000000_base",
        "[[steps]]\nsql = \"up.sql\"\n\n[[steps]]\nrust = \"never_registered\"\n",
        &[("up.sql", "SELECT 1;"), ("down.sql", "SELECT 1;")],
    );
    save_resolutions(
        env.dir.path(),
        vec![prax_migrate::Resolution::baseline(
            "20240101000000",
            "schema came from a dump",
        )],
    );
    let migrator = env.migrator().build().await.unwrap();
    let result = migrator.deploy().await.unwrap();
    assert_eq!(result.baselined_migrations, vec!["20240101000000"]);
    assert_eq!(result.applied_count, 0);

    std::fs::write(
        env.dir.path().join("20240101000000_base/up.sql"),
        "SELECT 2;",
    )
    .unwrap();
    migrator
        .accept_checksum("20240101000000", "edited")
        .await
        .unwrap();
    migrator.deploy().await.unwrap();
    let err = migrator.rollback_last().await.unwrap_err();
    assert!(err.to_string().contains("(resolution: baseline)"), "{err}");
    env.teardown().await;
}

/// resolutions.toml: a skipped migration is not run by deploy, dry run or
/// counted pending by status, and its Rust steps need no registration.
#[tokio::test(flavor = "multi_thread")]
async fn skip_resolution_skips_in_deploy_dry_run_and_status() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_simple(
        env.dir.path(),
        "20240101000000_kept",
        &format!("CREATE TABLE {} (id INT);", env.t("kept")),
    );
    write_manifest(
        env.dir.path(),
        "20240102000000_skipped",
        "[[steps]]\nsql = \"up.sql\"\n\n[[steps]]\nrust = \"never_registered\"\n",
        &[(
            "up.sql",
            &format!("CREATE TABLE {} (id INT);", env.t("skipped")),
        )],
    );
    save_resolutions(
        env.dir.path(),
        vec![prax_migrate::Resolution::skip(
            "20240102000000",
            "not for this database",
        )],
    );

    // Dry run with no event log yet.
    let dry = env.migrator().dry_run(true).build().await.unwrap();
    let plan = dry.deploy().await.unwrap();
    assert_eq!(plan.applied_migrations, vec!["20240101000000"]);
    assert_eq!(plan.skipped_migrations, vec!["20240102000000"]);
    let status = dry.status().await.unwrap();
    assert_eq!(status.pending, vec!["20240101000000"]);

    let migrator = env.migrator().build().await.unwrap();
    let result = migrator.deploy().await.unwrap();
    assert_eq!(result.applied_migrations, vec!["20240101000000"]);
    assert_eq!(result.skipped_migrations, vec!["20240102000000"]);
    assert!(env.table_exists("kept").await);
    assert!(!env.table_exists("skipped").await);

    // With an event log: dry run and status agree.
    let plan = dry.deploy().await.unwrap();
    assert!(plan.applied_migrations.is_empty());
    assert_eq!(plan.skipped_migrations, vec!["20240102000000"]);
    let status = migrator.status().await.unwrap();
    assert_eq!(status.total_pending, 0, "{:?}", status.pending);
    env.teardown().await;
}

/// An AcceptChecksum entry in resolutions.toml lets a changed migration
/// through.
#[tokio::test(flavor = "multi_thread")]
async fn accept_checksum_resolution_in_file_lets_a_change_through() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let up = format!("CREATE TABLE {} (id INT);", env.t("f"));
    write_simple(env.dir.path(), "20240101000000_f", &up);
    env.migrator()
        .build()
        .await
        .unwrap()
        .deploy()
        .await
        .unwrap();

    let changed = format!("{up} -- edited");
    write_simple(env.dir.path(), "20240101000000_f", &changed);
    let err = env
        .migrator()
        .build()
        .await
        .unwrap()
        .deploy()
        .await
        .unwrap_err();
    assert!(
        matches!(err, MigrationError::ChecksumMismatch { .. }),
        "{err:?}"
    );

    save_resolutions(
        env.dir.path(),
        vec![prax_migrate::Resolution::accept_checksum(
            "20240101000000",
            prax_migrate::file::compute_checksum(&up),
            prax_migrate::file::compute_checksum(&changed),
            "edited a comment",
        )],
    );
    let result = env
        .migrator()
        .build()
        .await
        .unwrap()
        .deploy()
        .await
        .unwrap();
    assert_eq!(result.applied_count, 0);
    env.teardown().await;
}

/// If the advisory-lock session dies mid-deploy, deploy stops before the
/// next migration instead of running without the lock.
#[tokio::test]
async fn deploy_stops_when_the_lock_session_dies() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_manifest(
        env.dir.path(),
        "20240101000000_kill",
        "[[steps]]\nrust = \"kill_lock_session\"\n",
        &[],
    );
    write_simple(
        env.dir.path(),
        "20240102000000_after",
        &format!("CREATE TABLE {} (id INT);", env.t("after")),
    );
    let key = env.lock_key;
    let kill = data_step(move |engine: &PgEngine| {
        Box::pin(async move {
            engine
                .batch_execute(&format!(
                    "SELECT pg_terminate_backend(pid) FROM pg_locks \
                     WHERE locktype = 'advisory' AND objsubid = 1 \
                       AND ((classid::bigint << 32) | objid::bigint) = {key}"
                ))
                .await?;
            // Let the lock session's driver notice the closed connection.
            tokio::time::sleep(Duration::from_millis(500)).await;
            Ok(())
        })
    });
    let migrator = env
        .migrator()
        .data_step("kill_lock_session", kill)
        .build()
        .await
        .unwrap();
    let err = migrator.deploy().await.unwrap_err();
    assert!(matches!(err, MigrationError::LockFailed(_)), "{err:?}");
    assert!(err.to_string().contains("advisory-lock session"), "{err}");
    assert!(!env.table_exists("after").await);
    env.teardown().await;
}

/// A non-transactional step whose session the server ends while it runs
/// fails with `ConnectionLostInStep`, naming the step, which is not
/// recoverable: the step may have partly run and was not recorded.
#[tokio::test]
async fn a_connection_lost_in_a_non_transactional_step_is_not_recoverable() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_manifest(
        env.dir.path(),
        "20240101000000_lost",
        "[[steps]]\nsql = \"01.sql\"\ntransactional = false\n",
        &[("01.sql", "SELECT pg_terminate_backend(pg_backend_pid());")],
    );
    let migrator = env.migrator().build().await.unwrap();
    let err = migrator.deploy().await.unwrap_err();
    assert!(
        matches!(
            &err,
            MigrationError::ConnectionLostInStep { step_index: 0, migration_id, .. }
                if migration_id == "20240101000000"
        ),
        "{err:?}"
    );
    assert!(!err.is_recoverable(), "{err:?}");
    env.teardown().await;
}

/// reset drops and recreates the event log's schema and redeploys, under
/// the advisory lock.
#[tokio::test]
async fn reset_recreates_the_schema_under_the_lock() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_simple(
        env.dir.path(),
        "20240101000000_r",
        &format!("CREATE TABLE {} (id INT);", env.t("r")),
    );
    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap();
    env.exec(&format!("CREATE TABLE {} (id INT)", env.t("stray")))
        .await;

    // Another holder of the lock makes reset wait.
    let holder = prax_migrate::postgres::pg_advisory_lock(
        &prax_postgres::PgConfig::from_url(url.clone()).unwrap(),
        env.lock_key,
    )
    .await
    .unwrap();
    let reset = tokio::spawn({
        let migrator = env.migrator().build().await.unwrap();
        async move { migrator.reset().await }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!reset.is_finished(), "reset must wait for the lock");
    assert!(env.table_exists("stray").await);
    drop(holder);

    let result = reset.await.unwrap().unwrap();
    assert_eq!(result.applied_migrations, vec!["20240101000000"]);
    assert!(!env.table_exists("stray").await);
    assert!(env.table_exists("r").await);
    let events = migrator.history().await.unwrap();
    assert_eq!(of_type(&events, EventType::Applied).len(), 1);

    // reset_schema leaves it empty.
    migrator.reset_schema().await.unwrap();
    assert!(!env.table_exists("r").await);
    assert!(!env.table_exists("_prax_migrations").await);
    let err = env
        .migrator()
        .dry_run(true)
        .build()
        .await
        .unwrap()
        .reset()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("dry-run"), "{err}");
    env.teardown().await;
}

/// A lock another session holds on a table in the schema (the event log
/// here) does not hang reset: its `DROP SCHEMA` waits only the policy's
/// `lock_timeout`, retries as the policy says, then fails naming the
/// schema and the lock, dropping nothing. Once the lock is gone it runs.
#[tokio::test]
async fn reset_fails_clearly_while_a_table_stays_locked() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_simple(
        env.dir.path(),
        "20240101000000_r",
        &format!("CREATE TABLE {} (id INT);", env.t("r")),
    );
    let policy = LockRetryPolicy {
        timeout: Duration::from_millis(200),
        retries: 1,
        backoff: Duration::from_millis(50),
    };
    let migrator = env.migrator().lock_retry(policy).build().await.unwrap();
    migrator.deploy().await.unwrap();

    let config = prax_postgres::PgConfig::from_url(url.clone()).unwrap();
    let holder = prax_postgres::connect_standalone(&config).await.unwrap();
    holder
        .batch_execute(&format!(
            "SET idle_in_transaction_session_timeout = '90s'; BEGIN; \
             LOCK TABLE {} IN ACCESS SHARE MODE",
            env.t("_prax_migrations")
        ))
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let err = tokio::time::timeout(Duration::from_secs(30), migrator.reset())
        .await
        .expect("reset must not wait for the lock forever")
        .unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(err.sqlstate(), Some("55P03"), "{err:?}");
    let msg = err.to_string();
    assert!(
        msg.contains(&format!("reset could not drop schema \"{}\"", env.schema))
            && msg.contains("2 attempts")
            && msg.contains("lock_timeout (200 ms)")
            && msg.contains("nothing was dropped"),
        "{msg}"
    );
    assert!(env.table_exists("r").await);
    holder.batch_execute("ROLLBACK").await.unwrap();

    let result = migrator.reset().await.unwrap();
    assert_eq!(result.applied_migrations, vec!["20240101000000"]);
    env.teardown().await;
}

/// A dry-run migrator never writes: resolve and accept_checksum are
/// refused before the event log is created or an event is appended.
#[tokio::test]
async fn dry_run_refuses_resolve_and_accept_checksum() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let up = format!("CREATE TABLE {} (id INT);", env.t("d"));
    write_simple(env.dir.path(), "20240101000000_d", &up);

    // Fresh schema: no event log is created.
    let dry = env.migrator().dry_run(true).build().await.unwrap();
    let err = dry.resolve("20240101000000", true, "x").await.unwrap_err();
    assert!(err.to_string().contains("dry-run"), "{err}");
    let err = dry
        .accept_checksum("20240101000000", "x")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("dry-run"), "{err}");
    assert!(!env.table_exists("_prax_migrations").await);

    // Existing event log: no event is appended.
    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap();
    write_simple(
        env.dir.path(),
        "20240101000000_d",
        &format!("{up} -- edited"),
    );
    let events_table = env.t("_prax_migrations");
    let before = env
        .count(&format!("SELECT count(*)::bigint AS n FROM {events_table}"))
        .await;
    let err = dry.resolve("20240101000000", false, "x").await.unwrap_err();
    assert!(err.to_string().contains("dry-run"), "{err}");
    let err = dry
        .accept_checksum("20240101000000", "x")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("dry-run"), "{err}");
    let after = env
        .count(&format!("SELECT count(*)::bigint AS n FROM {events_table}"))
        .await;
    assert_eq!(before, after);
    env.teardown().await;
}

/// Accepting a changed checksum for a baselined migration does not move it
/// in the apply order: rollback_last still targets the migration applied
/// after it.
#[tokio::test(flavor = "multi_thread")]
async fn accept_checksum_keeps_the_apply_order() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_manifest(
        env.dir.path(),
        "20240101000000_base",
        "[[steps]]\nsql = \"up.sql\"\n",
        &[("up.sql", "SELECT 1;"), ("down.sql", "SELECT 1;")],
    );
    save_resolutions(
        env.dir.path(),
        vec![prax_migrate::Resolution::baseline(
            "20240101000000",
            "from a dump",
        )],
    );
    write_manifest(
        env.dir.path(),
        "20240102000000_second",
        "[[steps]]\nsql = \"up.sql\"\n",
        &[
            (
                "up.sql",
                &format!("CREATE TABLE {} (id INT);", env.t("second")),
            ),
            ("down.sql", &format!("DROP TABLE {};", env.t("second"))),
        ],
    );
    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap();
    std::fs::write(
        env.dir.path().join("20240101000000_base/up.sql"),
        "SELECT 2;",
    )
    .unwrap();
    migrator
        .accept_checksum("20240101000000", "edited")
        .await
        .unwrap();

    let dry = env.migrator().dry_run(true).build().await.unwrap();
    assert_eq!(
        dry.rollback_last().await.unwrap().as_deref(),
        Some("20240102000000")
    );
    assert_eq!(
        migrator.rollback_last().await.unwrap().as_deref(),
        Some("20240102000000")
    );
    assert!(!env.table_exists("second").await);
    env.teardown().await;
}

/// A rollback undoes the event that most recently made the migration
/// applied: after `resolve --rolled-back` then `resolve --applied`, that is
/// the `applied` resolution, not the original `Applied` run.
#[tokio::test]
async fn rollback_parent_is_the_latest_event_that_applied_it() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_manifest(
        env.dir.path(),
        "20240101000000_p",
        "[[steps]]\nsql = \"up.sql\"\n",
        &[("up.sql", "SELECT 1;"), ("down.sql", "SELECT 1;")],
    );
    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap();
    migrator
        .resolve("20240101000000", false, "reverted by hand")
        .await
        .unwrap();
    migrator
        .resolve("20240101000000", true, "re-applied by hand")
        .await
        .unwrap();
    assert_eq!(
        migrator.rollback_last().await.unwrap().as_deref(),
        Some("20240101000000")
    );

    let events = migrator.history().await.unwrap();
    let reapplied = of_type(&events, EventType::Resolved)
        .last()
        .unwrap()
        .event_id;
    let rolled_back = of_type(&events, EventType::RolledBack);
    assert_eq!(rolled_back.len(), 1);
    match &rolled_back[0].event_data {
        EventData::RolledBack {
            parent_event_id, ..
        } => assert_eq!(*parent_event_id, reapplied),
        other => panic!("expected RolledBack, got {other:?}"),
    }
    env.teardown().await;
}

/// If the advisory-lock session dies during rollback_to, it stops before
/// the next rollback, reporting what it already rolled back.
#[tokio::test]
async fn rollback_to_stops_when_the_lock_session_dies() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let key = env.lock_key;
    let kill = format!(
        "SELECT pg_terminate_backend(pid) FROM pg_locks \
         WHERE locktype = 'advisory' AND objsubid = 1 \
           AND ((classid::bigint << 32) | objid::bigint) = {key}; \
         SELECT pg_sleep(0.5);"
    );
    write_simple(env.dir.path(), "20240101000000_a", "SELECT 1;");
    for (dir, table, down) in [
        (
            "20240102000000_b",
            "b",
            format!("DROP TABLE {};", env.t("b")),
        ),
        (
            "20240103000000_c",
            "c",
            format!("DROP TABLE {}; {kill}", env.t("c")),
        ),
    ] {
        write_manifest(
            env.dir.path(),
            dir,
            "[[steps]]\nsql = \"up.sql\"\n",
            &[
                (
                    "up.sql",
                    &format!("CREATE TABLE {} (id INT);", env.t(table)),
                ),
                ("down.sql", &down),
            ],
        );
    }
    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap();

    let err = migrator
        .rollback_to("20240101000000", Default::default())
        .await
        .unwrap_err();
    assert_eq!(err.completed, vec!["20240103000000"]);
    assert!(
        matches!(err.source, MigrationError::LockFailed(_)),
        "{:?}",
        err.source
    );
    assert!(!env.table_exists("c").await);
    assert!(env.table_exists("b").await);
    env.teardown().await;
}

/// reset checks everything that does not need the database's state before
/// it drops the schema: an unregistered Rust step or a duplicate migration
/// id fails it with the schema intact.
#[tokio::test]
async fn reset_preflight_fails_before_dropping_the_schema() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_simple(
        env.dir.path(),
        "20240101000000_keep",
        &format!("CREATE TABLE {} (id INT);", env.t("keep")),
    );
    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap();

    write_manifest(
        env.dir.path(),
        "20240102000000_rust",
        "[[steps]]\nrust = \"unregistered\"\n",
        &[],
    );
    let err = migrator.reset().await.unwrap_err();
    assert!(
        matches!(err, MigrationError::RustStepNeedsApplication { .. }),
        "{err:?}"
    );
    assert!(env.table_exists("keep").await);
    assert!(env.table_exists("_prax_migrations").await);
    std::fs::remove_dir_all(env.dir.path().join("20240102000000_rust")).unwrap();

    write_simple(env.dir.path(), "20240101000000_twin", "SELECT 1;");
    let err = migrator.reset().await.unwrap_err();
    assert!(err.to_string().contains("20240101000000"), "{err}");
    assert!(env.table_exists("keep").await);
    assert!(env.table_exists("_prax_migrations").await);
    env.teardown().await;
}

/// A migration renamed by a `Rename` resolution (its directory carries the
/// file id, the event log the recorded id) is recorded under the recorded
/// id, so a second deploy does not run it again; accept_checksum and
/// rollback take either id and write events under the recorded one.
#[tokio::test(flavor = "multi_thread")]
async fn renamed_migration_follows_the_rename_mapping() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let file_id = "20230101000000";
    let recorded_id = "20240101000000";
    let up = format!("CREATE TABLE {} (id INT);", env.t("ren"));
    write_manifest(
        env.dir.path(),
        "20230101000000_ren",
        "[[steps]]\nsql = \"up.sql\"\n",
        &[
            ("up.sql", &up),
            ("down.sql", &format!("DROP TABLE {};", env.t("ren"))),
        ],
    );
    save_resolutions(
        env.dir.path(),
        vec![prax_migrate::Resolution::rename(
            recorded_id,
            file_id,
            "renumbered",
        )],
    );
    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap();
    assert_eq!(migrator.deploy().await.unwrap().applied_count, 0);
    let events = migrator.history().await.unwrap();
    assert!(
        events.iter().all(|e| e.migration_id == recorded_id),
        "{events:?}"
    );

    // A changed file: accepted by either id, recorded under the recorded id.
    for (n, id) in [file_id, recorded_id].into_iter().enumerate() {
        std::fs::write(
            env.dir.path().join("20230101000000_ren/up.sql"),
            format!("{up} -- edit {n}"),
        )
        .unwrap();
        let err = migrator.deploy().await.unwrap_err();
        assert!(
            matches!(err, MigrationError::ChecksumMismatch { .. }),
            "{err:?}"
        );
        migrator.accept_checksum(id, "edited").await.unwrap();
        assert_eq!(migrator.deploy().await.unwrap().applied_count, 0);
    }
    let events = migrator.history().await.unwrap();
    let resolved = of_type(&events, EventType::Resolved);
    assert_eq!(resolved.len(), 2);
    assert!(resolved.iter().all(|e| e.migration_id == recorded_id));

    // rollback_to takes either id as its target.
    write_manifest(
        env.dir.path(),
        "20240201000000_after",
        "[[steps]]\nsql = \"up.sql\"\n",
        &[("up.sql", "SELECT 1;"), ("down.sql", "SELECT 1;")],
    );
    assert_eq!(migrator.deploy().await.unwrap().applied_count, 1);
    assert_eq!(
        migrator
            .rollback_to(file_id, Default::default())
            .await
            .unwrap(),
        vec!["20240201000000"]
    );
    assert!(
        migrator
            .rollback_to(recorded_id, Default::default())
            .await
            .unwrap()
            .is_empty()
    );
    std::fs::remove_dir_all(env.dir.path().join("20240201000000_after")).unwrap();

    assert_eq!(
        migrator.rollback_last().await.unwrap().as_deref(),
        Some(recorded_id)
    );
    assert!(!env.table_exists("ren").await);
    env.teardown().await;
}

/// A rename chain: directory `a` (id 2023) is recorded as 2022 and
/// directory `b` (id 2024) as 2023. Operator input never silently names the
/// wrong migration: a full directory name names that directory exactly, a
/// bare id that is `b`'s recorded id and `a`'s own id is refused as
/// ambiguous, and the unambiguous bare ids still work. Covers history_of,
/// accept_checksum, rollback_to and resolve.
#[tokio::test(flavor = "multi_thread")]
async fn rename_chain_input_names_the_directory_typed_or_is_refused() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let up_a = format!("CREATE TABLE {} (id INT);", env.t("chain_a"));
    write_manifest(
        env.dir.path(),
        "20230101000000_a",
        "[[steps]]\nsql = \"up.sql\"\n",
        &[
            ("up.sql", &up_a),
            ("down.sql", &format!("DROP TABLE {};", env.t("chain_a"))),
        ],
    );
    write_manifest(
        env.dir.path(),
        "20240101000000_b",
        "[[steps]]\nsql = \"up.sql\"\n",
        &[
            (
                "up.sql",
                &format!("CREATE TABLE {} (id INT);", env.t("chain_b")),
            ),
            ("down.sql", &format!("DROP TABLE {};", env.t("chain_b"))),
        ],
    );
    save_resolutions(
        env.dir.path(),
        vec![
            prax_migrate::Resolution::rename("20230101000000", "20240101000000", "b as a"),
            prax_migrate::Resolution::rename("20220101000000", "20230101000000", "a as z"),
        ],
    );
    let migrator = env.migrator().build().await.unwrap();
    assert_eq!(migrator.deploy().await.unwrap().applied_count, 2);

    let ambiguous = |err: MigrationError| {
        let msg = err.to_string();
        assert!(msg.contains("ambiguous"), "{msg}");
        assert!(msg.contains("20230101000000_a"), "{msg}");
        assert!(msg.contains("20240101000000_b"), "{msg}");
        assert!(msg.contains("full directory name"), "{msg}");
    };

    // history_of
    let ids_of = |events: Vec<MigrationEvent>| -> Vec<String> {
        let mut ids: Vec<String> = events.into_iter().map(|e| e.migration_id).collect();
        ids.dedup();
        ids
    };
    for (input, recorded) in [
        ("20230101000000_a", "20220101000000"),
        ("20220101000000", "20220101000000"),
        ("20240101000000_b", "20230101000000"),
        ("20240101000000", "20230101000000"),
    ] {
        assert_eq!(
            ids_of(migrator.history_of(input).await.unwrap()),
            [recorded],
            "{input}"
        );
    }
    ambiguous(migrator.history_of("20230101000000").await.unwrap_err());

    // accept_checksum: a's file changed.
    std::fs::write(
        env.dir.path().join("20230101000000_a/up.sql"),
        format!("{up_a} -- edited"),
    )
    .unwrap();
    ambiguous(
        migrator
            .accept_checksum("20230101000000", "edited")
            .await
            .unwrap_err(),
    );
    migrator
        .accept_checksum("20230101000000_a", "edited")
        .await
        .unwrap();
    let resolved: Vec<String> = of_type(&migrator.history().await.unwrap(), EventType::Resolved)
        .iter()
        .map(|e| e.migration_id.clone())
        .collect();
    assert_eq!(resolved, ["20220101000000"]);
    assert_eq!(migrator.deploy().await.unwrap().applied_count, 0);

    // rollback_to: the full directory name of `a` keeps `a` and rolls `b`
    // back; the bare id is refused before anything runs.
    ambiguous(
        migrator
            .rollback_to("20230101000000", Default::default())
            .await
            .unwrap_err()
            .source,
    );
    assert!(env.table_exists("chain_b").await);
    assert_eq!(
        migrator
            .rollback_to("20230101000000_a", Default::default())
            .await
            .unwrap(),
        vec!["20230101000000"]
    );
    assert!(!env.table_exists("chain_b").await);
    assert!(env.table_exists("chain_a").await);

    // resolve: `a` is applied, `b` is not. The bare id is refused; the
    // directory name of `a` marks `a` (recorded as 2022) rolled back.
    ambiguous(
        migrator
            .resolve("20230101000000", false, "reverted by hand")
            .await
            .unwrap_err(),
    );
    migrator
        .resolve("20230101000000_a", false, "reverted by hand")
        .await
        .unwrap();
    let events = migrator.history().await.unwrap();
    let last = events.last().unwrap();
    assert_eq!(last.event_type, EventType::Resolved);
    assert_eq!(last.migration_id, "20220101000000");
    // The unambiguous bare id of `b` (its own id, nothing recorded under
    // it) marks `b` applied.
    migrator
        .resolve("20240101000000", true, "applied by hand")
        .await
        .unwrap();
    let events = migrator.history().await.unwrap();
    assert_eq!(events.last().unwrap().migration_id, "20230101000000");
    env.teardown().await;
}

/// A rename chain whose directory `a` was deleted after deploy: typing
/// `a`'s full directory name is "not found" for every input-taking
/// operation; it never falls back to the bare id 20230101000000, which is
/// `b`'s recorded id, so `b` is never named by mistake.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_directory_name_is_not_found_not_retargeted() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    for (dir, table) in [
        ("20230101000000_a", "gone_a"),
        ("20240101000000_b", "gone_b"),
    ] {
        write_manifest(
            env.dir.path(),
            dir,
            "[[steps]]\nsql = \"up.sql\"\n",
            &[
                (
                    "up.sql",
                    &format!("CREATE TABLE {} (id INT);", env.t(table)),
                ),
                ("down.sql", &format!("DROP TABLE {};", env.t(table))),
            ],
        );
    }
    save_resolutions(
        env.dir.path(),
        vec![
            prax_migrate::Resolution::rename("20230101000000", "20240101000000", "b as a"),
            prax_migrate::Resolution::rename("20220101000000", "20230101000000", "a as z"),
        ],
    );
    let migrator = env.migrator().build().await.unwrap();
    assert_eq!(migrator.deploy().await.unwrap().applied_count, 2);
    std::fs::remove_dir_all(env.dir.path().join("20230101000000_a")).unwrap();

    let not_found = |err: MigrationError| {
        assert!(
            matches!(&err, MigrationError::MigrationFileNotFound(id) if id == "20230101000000_a"),
            "{err:?}"
        );
    };
    not_found(migrator.history_of("20230101000000_a").await.unwrap_err());
    not_found(
        migrator
            .accept_checksum("20230101000000_a", "x")
            .await
            .unwrap_err(),
    );
    not_found(
        migrator
            .resolve("20230101000000_a", false, "x")
            .await
            .unwrap_err(),
    );
    not_found(
        migrator
            .rollback_to("20230101000000_a", Default::default())
            .await
            .unwrap_err()
            .source,
    );
    // Nothing happened to `b`.
    assert!(env.table_exists("gone_b").await);
    let events = migrator.history().await.unwrap();
    let resolved = of_type(&events, EventType::Resolved);
    assert!(resolved.is_empty(), "{resolved:?}");
    env.teardown().await;
}

/// When the Rename resolutions map an id to more than one migration file,
/// accept_checksum refuses: the configuration is ambiguous.
#[tokio::test(flavor = "multi_thread")]
async fn accept_checksum_refuses_an_ambiguous_renamed_id() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_simple(env.dir.path(), "20240101000000_kept", "SELECT 1;");
    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap();

    write_simple(env.dir.path(), "20230101000000_old", "SELECT 2;");
    save_resolutions(
        env.dir.path(),
        vec![prax_migrate::Resolution::rename(
            "20240101000000",
            "20230101000000",
            "x",
        )],
    );
    let migrator = env.migrator().build().await.unwrap();
    let err = migrator
        .accept_checksum("20240101000000", "x")
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("ambiguous"), "{msg}");
    assert!(msg.contains("20230101000000, 20240101000000"), "{msg}");
    assert!(msg.contains("fix the duplicate"), "{msg}");
    // No suggested resolution that would collide with the Rename entry.
    assert!(!msg.contains("AcceptChecksum"), "{msg}");
    env.teardown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deploy_refuses_a_rename_onto_an_existing_directory_id() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_simple(env.dir.path(), "20240101000000_kept", "SELECT 1;");
    write_simple(
        env.dir.path(),
        "20230101000000_old",
        &format!("CREATE TABLE {} (id INT);", env.t("old")),
    );
    save_resolutions(
        env.dir.path(),
        vec![prax_migrate::Resolution::rename(
            "20240101000000",
            "20230101000000",
            "x",
        )],
    );
    let migrator = env.migrator().build().await.unwrap();
    for err in [
        migrator.deploy().await.unwrap_err(),
        migrator.status().await.unwrap_err(),
        env.migrator()
            .dry_run(true)
            .build()
            .await
            .unwrap()
            .deploy()
            .await
            .unwrap_err(),
    ] {
        let msg = err.to_string();
        assert!(msg.contains("ambiguous"), "{msg}");
        assert!(msg.contains("20230101000000, 20240101000000"), "{msg}");
    }
    assert!(!env.table_exists("old").await);
    assert!(migrator.history().await.unwrap().is_empty());
    env.teardown().await;
}

#[tokio::test]
async fn rollback_refuses_a_migration_changed_since_it_was_applied() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    let write = |dir: &str, table: &str, extra: &str| {
        let d = env.dir.path().join(dir);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("up.sql"),
            format!("CREATE TABLE {} (id INT);{extra}", env.t(table)),
        )
        .unwrap();
        std::fs::write(d.join("down.sql"), format!("DROP TABLE {};", env.t(table))).unwrap();
    };
    write("20240101000000_a", "a", "");
    write("20240102000000_b", "b", "");
    let migrator = env.migrator().build().await.unwrap();
    migrator.deploy().await.unwrap();

    // `b` changes after it was applied.
    write("20240102000000_b", "b", "\n-- edited");
    let dry = env.migrator().dry_run(true).build().await.unwrap();
    let errors = [
        migrator.rollback_last().await.unwrap_err(),
        dry.rollback_last().await.unwrap_err(),
        migrator
            .rollback_to("20240101000000", Default::default())
            .await
            .unwrap_err()
            .source,
        dry.rollback_to("20240101000000", Default::default())
            .await
            .unwrap_err()
            .source,
    ];
    for err in errors {
        let msg = err.to_string();
        assert!(msg.contains("20240102000000"), "{msg}");
        assert!(msg.contains("changed since it was applied"), "{msg}");
        assert!(msg.contains("accept"), "{msg}");
    }
    assert!(env.table_exists("b").await);
    assert!(of_type(&migrator.history().await.unwrap(), EventType::RolledBack).is_empty());

    // Accepting the new content allows the rollback.
    migrator
        .accept_checksum("20240102000000", "edited")
        .await
        .unwrap();
    assert_eq!(
        migrator.rollback_last().await.unwrap(),
        Some("20240102000000".to_string())
    );
    assert!(!env.table_exists("b").await);

    env.teardown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn force_apply_rerun_resumes_after_a_failure() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    env.create_schema().await;
    let log = env.t("log");
    let manifest = "[[steps]]\nsql = \"00.sql\"\n\n[[steps]]\nsql = \"01.sql\"\n\n\
                    [[steps]]\nsql = \"02.sql\"\n";
    let write = |one: &str, two: &str| {
        write_manifest(
            env.dir.path(),
            "20240101000000_log",
            manifest,
            &[
                (
                    "00.sql",
                    &format!("CREATE TABLE IF NOT EXISTS {log} (n INT);"),
                ),
                ("01.sql", one),
                ("02.sql", two),
            ],
        );
    };
    write(&format!("INSERT INTO {log} VALUES (1);"), "SELECT 1;");
    env.migrator()
        .build()
        .await
        .unwrap()
        .deploy()
        .await
        .unwrap();

    // Change the applied migration and force it to run again; its last step
    // fails.
    write(&format!("INSERT INTO {log} VALUES (2);"), "SELECT 1/0;");
    save_resolutions(
        env.dir.path(),
        vec![prax_migrate::Resolution::force_apply(
            "20240101000000",
            "re-run",
        )],
    );
    let err = env
        .migrator()
        .build()
        .await
        .unwrap()
        .deploy()
        .await
        .unwrap_err();
    assert!(err.to_string().contains("division by zero"), "{err}");

    // Fixed: the re-run resumes at step 2, so step 1 does not insert again.
    write(&format!("INSERT INTO {log} VALUES (2);"), "SELECT 2;");
    let result = env
        .migrator()
        .build()
        .await
        .unwrap()
        .deploy()
        .await
        .unwrap();
    assert_eq!(result.applied_migrations, vec!["20240101000000"]);
    assert_eq!(
        env.count(&format!("SELECT count(*)::bigint AS n FROM {log}"))
            .await,
        2
    );
    env.teardown().await;
}

/// `status` lists a pending migration a `Rename` resolution renames under
/// the id deploy will record it as (its recorded id, as `applied` and the
/// dry run's `applied_migrations` show), both before the event log exists
/// and after; nothing is modified.
#[tokio::test(flavor = "multi_thread")]
async fn status_lists_pending_migrations_by_recorded_id() {
    let Some(url) = e2e_url() else {
        return;
    };
    let env = Env::new(&url).await;
    write_simple(env.dir.path(), "20240101000000_a", "SELECT 1;");
    write_simple(env.dir.path(), "20250101000000_b", "SELECT 2;");
    save_resolutions(
        env.dir.path(),
        vec![
            prax_migrate::Resolution::rename("20230101000000", "20240101000000", "a"),
            prax_migrate::Resolution::rename("20250202000000", "20250101000000", "b"),
        ],
    );
    let migrator = env.migrator().build().await.unwrap();
    // No event log yet.
    let status = migrator.status().await.unwrap();
    assert_eq!(status.pending, ["20230101000000", "20250202000000"]);
    assert!(status.modified.is_empty());
    let dry = env.migrator().dry_run(true).build().await.unwrap();
    assert_eq!(
        dry.deploy().await.unwrap().applied_migrations,
        status.pending
    );

    // With an event log: `a` applied, `b` pending.
    let parked = TempDir::new().unwrap();
    std::fs::rename(
        env.dir.path().join("20250101000000_b"),
        parked.path().join("b"),
    )
    .unwrap();
    assert_eq!(migrator.deploy().await.unwrap().applied_count, 1);
    std::fs::rename(
        parked.path().join("b"),
        env.dir.path().join("20250101000000_b"),
    )
    .unwrap();
    let status = migrator.status().await.unwrap();
    let applied: Vec<&str> = status.applied.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(applied, ["20230101000000"]);
    assert_eq!(status.pending, ["20250202000000"]);
    assert!(status.modified.is_empty());
    env.teardown().await;
}
