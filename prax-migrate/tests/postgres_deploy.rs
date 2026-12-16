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
