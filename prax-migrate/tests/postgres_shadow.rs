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
    // Same prefix but never registered with the manager: still a shadow.
    let orphan = format!("{prefix}orphan");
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
        for extra in [&orphan, &lookalike, &unrelated] {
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
    for extra in [&orphan, &lookalike, &unrelated] {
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
        shadow.migrator().await.expect("default migrator");
    }
    .await;
    force_drop(&admin, &name).await;
    result
}
