//! PRAX_E2E-gated tests for the Postgres shadow database lifecycle.
#![cfg(feature = "postgres")]

use prax_migrate::file::MigrationFile;
use prax_migrate::shadow::{ShadowConfig, ShadowDatabase, ShadowDatabaseManager, ShadowState};
use prax_migrate::sql::MigrationSql;
use prax_postgres::PgConfig;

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

/// A shadow prefix unique to one test, so parallel tests (and their
/// `cleanup_all`) never touch each other's databases.
fn unique_prefix() -> String {
    format!(
        "_prax_t_{}_",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    )
}

async fn connect(url: &str) -> tokio_postgres::Client {
    let config = PgConfig::from_url(url).expect("parse url");
    prax_postgres::connect_standalone(&config)
        .await
        .expect("connect")
}

async fn db_exists(admin: &tokio_postgres::Client, name: &str) -> bool {
    admin
        .query_opt("SELECT 1 FROM pg_database WHERE datname = $1", &[&name])
        .await
        .expect("query pg_database")
        .is_some()
}

/// Whether `name` is gone within 30 seconds. Drop waits up to 10 seconds
/// for its `DROP DATABASE`; on a loaded server the drop it sent can finish
/// after that, which still drops the database.
async fn db_gone_soon(admin: &tokio_postgres::Client, name: &str) -> bool {
    for _ in 0..300 {
        if !db_exists(admin, name).await {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    false
}

async fn force_drop(admin: &tokio_postgres::Client, name: &str) {
    let _ = admin
        .batch_execute(&format!(
            "DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)",
            name.replace('"', "\"\"")
        ))
        .await;
}

fn migration(id: &str, up: &str) -> MigrationFile {
    MigrationFile::new(
        id,
        "shadow test",
        MigrationSql {
            up: up.to_owned(),
            down: String::new(),
            warnings: Vec::new(),
            irreversible: Vec::new(),
        },
    )
}

#[tokio::test]
async fn create_apply_drop_roundtrip() {
    let Some(url) = e2e_url() else {
        return;
    };
    let admin = connect(&url).await;
    let mut shadow =
        ShadowDatabase::new(ShadowConfig::new(url.clone()).with_prefix(unique_prefix()));
    let name = shadow.name().to_owned();

    let result = async {
        assert_eq!(shadow.create().await.expect("create"), name);
        assert_eq!(shadow.state(), ShadowState::Ready);
        assert!(db_exists(&admin, &name).await);

        shadow
            .apply_migrations(&[
                migration(
                    "20260101000000",
                    "CREATE TABLE shadow_widgets (id INT PRIMARY KEY);",
                ),
                migration(
                    "20260101000001",
                    "ALTER TABLE shadow_widgets ADD COLUMN label TEXT;",
                ),
            ])
            .await
            .expect("apply migrations");
        assert_eq!(shadow.applied_migrations().len(), 2);

        let inside = connect(&shadow.url()).await;
        let cols = inside
            .query(
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_name = 'shadow_widgets' ORDER BY ordinal_position",
                &[],
            )
            .await
            .expect("columns");
        assert_eq!(cols.len(), 2);
        drop(inside);

        // A migration that fails reports an error and is not recorded.
        let err = shadow
            .apply_migration(&migration("20260101000002", "SELECT * FROM no_such_table;"))
            .await;
        assert!(err.is_err());
        assert_eq!(shadow.applied_migrations().len(), 2);

        // reset gives a fresh, empty database under the same name.
        shadow.reset().await.expect("reset");
        assert_eq!(shadow.state(), ShadowState::Ready);
        assert!(shadow.applied_migrations().is_empty());
        let inside = connect(&shadow.url()).await;
        let tables = inside
            .query(
                "SELECT 1 FROM pg_tables WHERE tablename = 'shadow_widgets'",
                &[],
            )
            .await
            .expect("tables");
        assert!(tables.is_empty());
        drop(inside);

        shadow.drop().await.expect("drop");
        assert_eq!(shadow.state(), ShadowState::Dropped);
        assert!(!db_exists(&admin, &name).await);
    }
    .await;
    force_drop(&admin, &name).await;
    result
}

#[tokio::test]
async fn drop_succeeds_with_open_connections() {
    let Some(url) = e2e_url() else {
        return;
    };
    let admin = connect(&url).await;
    let mut shadow = ShadowDatabase::new(ShadowConfig::new(url).with_prefix(unique_prefix()));
    let name = shadow.name().to_owned();
    let result = async {
        shadow.create().await.expect("create");
        let _open = connect(&shadow.url()).await;
        shadow.drop().await.expect("drop with open connection");
        assert!(!db_exists(&admin, &name).await);
    }
    .await;
    force_drop(&admin, &name).await;
    result
}

#[tokio::test]
async fn cleanup_all_drops_every_shadow() {
    let Some(url) = e2e_url() else {
        return;
    };
    let admin = connect(&url).await;
    let prefix = unique_prefix();
    let mut manager =
        ShadowDatabaseManager::new(ShadowConfig::new(url).with_prefix(prefix.clone()));

    let mut shadows = vec![manager.create_shadow(), manager.create_shadow()];
    // Same prefix and generated shape (`{prefix}` + 11 hex digits + `_` +
    // 8 hex digits), but never registered with the manager: still a shadow.
    let orphan = format!("{prefix}19b2c3d4e5f_a1b2c3d4");
    // Carries the prefix but not the generated shape: not a shadow.
    let prefixed = format!("{prefix}production");
    // Hex groups of the wrong widths: not a shadow either.
    let hex_lookalike = format!("{prefix}dead_beef");
    // Does not match the prefix, but would match it if `_` were a LIKE
    // wildcard (`_prax...` vs `xprax...`); plus an unrelated database.
    let lookalike = format!("x{}lookalike", &prefix[1..]);
    let unrelated = format!(
        "prax_keep_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    );

    let result = async {
        for shadow in &mut shadows {
            shadow.create().await.expect("create shadow");
        }
        for extra in [&orphan, &prefixed, &hex_lookalike, &lookalike, &unrelated] {
            admin
                .batch_execute(&format!("CREATE DATABASE \"{extra}\""))
                .await
                .expect("create extra database");
        }

        manager.cleanup_all().await.expect("cleanup_all");

        for shadow in &shadows {
            assert!(!db_exists(&admin, shadow.name()).await, "{}", shadow.name());
        }
        assert!(!db_exists(&admin, &orphan).await);
        assert!(
            db_exists(&admin, &prefixed).await,
            "a prefixed database without the generated shape must survive"
        );
        assert!(
            db_exists(&admin, &hex_lookalike).await,
            "a prefixed database with hex groups of the wrong widths must survive"
        );
        assert!(
            db_exists(&admin, &lookalike).await,
            "lookalike must survive"
        );
        assert!(
            db_exists(&admin, &unrelated).await,
            "unrelated must survive"
        );
        assert!(manager.active_shadows().is_empty());
    }
    .await;
    for shadow in &shadows {
        force_drop(&admin, shadow.name()).await;
    }
    for extra in [&orphan, &prefixed, &hex_lookalike, &lookalike, &unrelated] {
        force_drop(&admin, extra).await;
    }
    result
}

#[tokio::test]
async fn migrator_points_at_the_shadow_database() {
    let Some(url) = e2e_url() else {
        return;
    };
    let admin = connect(&url).await;
    let mut shadow = ShadowDatabase::new(ShadowConfig::new(url).with_prefix(unique_prefix()));
    let name = shadow.name().to_owned();
    let result = async {
        shadow.create().await.expect("create");
        let dir = tempfile::tempdir().expect("tempdir");
        let migration_dir = dir.path().join("20260101000000_t");
        std::fs::create_dir_all(&migration_dir).unwrap();
        std::fs::write(
            migration_dir.join("up.sql"),
            "CREATE TABLE via_migrator (id INT);",
        )
        .unwrap();
        std::fs::write(migration_dir.join("down.sql"), "DROP TABLE via_migrator;").unwrap();
        let migrator = shadow
            .migrator_builder()
            .migrations_dir(dir.path())
            .build()
            .await
            .expect("build migrator");
        migrator.deploy().await.expect("deploy");
        let inside = connect(&shadow.url()).await;
        let rows = inside
            .query(
                "SELECT 1 FROM pg_tables WHERE tablename = 'via_migrator'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        // The admin database was not touched.
        let admin_rows = admin
            .query(
                "SELECT 1 FROM pg_tables WHERE tablename = 'via_migrator'",
                &[],
            )
            .await
            .unwrap();
        assert!(admin_rows.is_empty());
        // The default directory (`./migrations`) does not exist here, and
        // a missing migrations directory is refused.
        match shadow.migrator().await {
            Ok(_) => panic!("a missing ./migrations must be refused"),
            Err(e) => assert!(e.to_string().contains("does not exist"), "{e}"),
        }
    }
    .await;
    force_drop(&admin, &name).await;
    result
}

/// A migrations directory with one migration: create `t`, then build an
/// index on it with `CREATE INDEX CONCURRENTLY` in a step whose
/// `transactional` flag is `transactional`.
fn concurrently_migration(transactional: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let m = dir.path().join("20260101000000_idx");
    std::fs::create_dir_all(&m).unwrap();
    std::fs::write(m.join("01_table.sql"), "CREATE TABLE t (c INT);").unwrap();
    std::fs::write(
        m.join("02_index.sql"),
        "CREATE INDEX CONCURRENTLY t_c ON t (c);",
    )
    .unwrap();
    std::fs::write(
        m.join("migration.toml"),
        format!(
            "[[steps]]\nsql = \"01_table.sql\"\n\n[[steps]]\nsql = \"02_index.sql\"\ntransactional = {transactional}\n"
        ),
    )
    .unwrap();
    dir
}

async fn files(dir: &std::path::Path) -> Vec<MigrationFile> {
    prax_migrate::file::MigrationFileManager::new(dir)
        .list_migrations()
        .await
        .expect("list migrations")
}

/// The shadow predicts deploy: `CREATE INDEX CONCURRENTLY` in a
/// transactional step fails on both (SQLSTATE 25001), and succeeds on both
/// when the step is `transactional = false`.
#[tokio::test]
async fn shadow_runs_steps_like_deploy() {
    let Some(url) = e2e_url() else {
        return;
    };
    for transactional in [true, false] {
        let dir = concurrently_migration(transactional);
        let config = ShadowConfig::new(url.clone()).with_prefix(unique_prefix());
        let mut shadow = ShadowDatabase::new(config.clone());
        let mut target = ShadowDatabase::new(config);
        shadow.create().await.expect("create shadow");
        target.create().await.expect("create deploy target");

        let on_shadow = shadow.apply_migrations(&files(dir.path()).await).await;
        let migrator = target
            .migrator_builder()
            .migrations_dir(dir.path())
            .lock_retry(prax_migrate::LockRetryPolicy {
                retries: 0,
                ..Default::default()
            })
            .build()
            .await
            .expect("build migrator");
        let on_deploy = migrator.deploy().await;
        drop(migrator);

        if transactional {
            let deploy_err = on_deploy.expect_err("deploy must fail");
            assert_eq!(deploy_err.sqlstate(), Some("25001"), "{deploy_err}");
            let shadow_err = on_shadow.expect_err("shadow must fail like deploy");
            assert!(
                shadow_err
                    .to_string()
                    .contains("cannot run inside a transaction block"),
                "{shadow_err}"
            );
        } else {
            on_deploy.expect("deploy succeeds");
            on_shadow.expect("shadow succeeds");
        }
        shadow.drop().await.expect("drop shadow");
        target.drop().await.expect("drop target");
    }
}

/// Session settings made by one step do not leak into the next.
#[tokio::test]
async fn shadow_resets_session_state_between_steps() {
    let Some(url) = e2e_url() else {
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let m = dir.path().join("20260101000000_s");
    std::fs::create_dir_all(&m).unwrap();
    std::fs::write(m.join("01.sql"), "CREATE SCHEMA s2; SET search_path TO s2;").unwrap();
    std::fs::write(m.join("02.sql"), "CREATE TABLE t2 (id INT);").unwrap();
    std::fs::write(
        m.join("migration.toml"),
        "[[steps]]\nsql = \"01.sql\"\ntransactional = false\n\n[[steps]]\nsql = \"02.sql\"\n",
    )
    .unwrap();
    let mut shadow = ShadowDatabase::new(ShadowConfig::new(url).with_prefix(unique_prefix()));
    shadow.create().await.expect("create");
    shadow
        .apply_migrations(&files(dir.path()).await)
        .await
        .expect("apply");
    let inside = connect(&shadow.url()).await;
    let schema: String = inside
        .query_one(
            "SELECT schemaname::text FROM pg_tables WHERE tablename = 't2'",
            &[],
        )
        .await
        .expect("t2 exists")
        .get(0);
    assert_eq!(schema, "public");
    drop(inside);
    shadow.drop().await.expect("drop");
}

/// Like deploy, shadow connections have no statement timeout by default
/// (`timeout_seconds` is the connect timeout only);
/// `with_statement_timeout` opts in.
#[tokio::test]
async fn shadow_enforces_statement_timeout() {
    let Some(url) = e2e_url() else {
        return;
    };
    let mut unbounded = ShadowDatabase::new(
        ShadowConfig::new(url.clone())
            .with_prefix(unique_prefix())
            .with_timeout(1),
    );
    unbounded.create().await.expect("create");
    unbounded
        .apply_migration(&migration("20260101000000", "SELECT pg_sleep(2);"))
        .await
        .expect("no statement timeout by default");
    unbounded.drop().await.expect("drop");

    let mut shadow = ShadowDatabase::new(
        ShadowConfig::new(url)
            .with_prefix(unique_prefix())
            .with_statement_timeout(1),
    );
    shadow.create().await.expect("create");
    let err = shadow
        .apply_migration(&migration("20260101000000", "SELECT pg_sleep(3);"))
        .await
        .expect_err("statement timeout");
    assert!(err.to_string().contains("statement timeout"), "{err}");
    shadow.drop().await.expect("drop");
}

/// Dropping a `Ready` shadow drops its database (auto_cleanup), unless
/// auto_cleanup is off.
#[tokio::test]
async fn auto_cleanup_drops_the_database_on_drop() {
    let Some(url) = e2e_url() else {
        return;
    };
    let admin = connect(&url).await;

    let mut shadow =
        ShadowDatabase::new(ShadowConfig::new(url.clone()).with_prefix(unique_prefix()));
    let name = shadow.name().to_owned();
    shadow.create().await.expect("create");
    assert!(db_exists(&admin, &name).await);
    drop(shadow);
    assert!(
        db_gone_soon(&admin, &name).await,
        "auto_cleanup must drop it"
    );

    let mut kept = ShadowDatabase::new(
        ShadowConfig::new(url)
            .with_prefix(unique_prefix())
            .no_auto_cleanup(),
    );
    let kept_name = kept.name().to_owned();
    kept.create().await.expect("create");
    drop(kept);
    assert!(
        db_exists(&admin, &kept_name).await,
        "no_auto_cleanup keeps it"
    );
    force_drop(&admin, &kept_name).await;
}

/// `cleanup_all` marks the shadows it created as dropped.
#[tokio::test]
async fn cleanup_all_marks_its_shadows_dropped() {
    let Some(url) = e2e_url() else {
        return;
    };
    let mut manager =
        ShadowDatabaseManager::new(ShadowConfig::new(url).with_prefix(unique_prefix()));
    let mut shadow = manager.create_shadow();
    shadow.create().await.expect("create");
    assert_eq!(shadow.state(), ShadowState::Ready);
    manager.cleanup_all().await.expect("cleanup_all");
    assert_eq!(shadow.state(), ShadowState::Dropped);
    assert!(!shadow.is_ready_for_introspection());
}

/// The SQL the Postgres generator writes for a new schema (an enum, tables
/// that use it and reference each other, indexes) round-trips on a shadow
/// database: up, then down, leaves no tables or types, and up runs again.
#[tokio::test]
async fn generated_down_undoes_generated_up_on_a_shadow() {
    let Some(url) = e2e_url() else {
        return;
    };
    let schema = prax_schema::validate_schema(
        r#"
model User {
    id    Int    @id @auto
    email String @unique
    role  Role   @default(USER)
    posts Post[]
    @@map("users")
    @@index([email])
}

model Post {
    id       Int  @id @auto
    author   User @relation(fields: [authorId], references: [id])
    authorId Int  @map("author_id")
    roles    Role[]
    @@map("posts")
    @@index([authorId])
}

enum Role {
    USER
    ADMIN
}
"#,
    )
    .expect("schema");
    let diff = prax_migrate::SchemaDiffer::new(schema)
        .diff()
        .expect("diff");
    let sql = prax_migrate::PostgresSqlGenerator.generate(&diff);
    assert!(sql.down.contains("DROP TYPE"), "{}", sql.down);

    let admin = connect(&url).await;
    let mut shadow =
        ShadowDatabase::new(ShadowConfig::new(url.clone()).with_prefix(unique_prefix()));
    let name = shadow.name().to_owned();
    let result = async {
        shadow.create().await.expect("create");
        shadow
            .apply_migration(&migration("20260101000000", &sql.up))
            .await
            .expect("up");
        shadow
            .apply_migration(&migration("20260101000001", &sql.down))
            .await
            .expect("down after up");
        let inside = connect(&shadow.url()).await;
        let left: i64 = inside
            .query_one(
                "SELECT (SELECT count(*) FROM pg_tables WHERE schemaname = 'public') \
                 + (SELECT count(*) FROM pg_type t JOIN pg_namespace n \
                    ON n.oid = t.typnamespace WHERE n.nspname = 'public' AND t.typtype = 'e')",
                &[],
            )
            .await
            .expect("count")
            .get(0);
        assert_eq!(left, 0, "down left objects behind");
        drop(inside);
        shadow
            .apply_migration(&migration("20260101000002", &sql.up))
            .await
            .expect("up again after down");
        shadow.drop().await.expect("drop");
    }
    .await;
    force_drop(&admin, &name).await;
    result
}
