//! PRAX_E2E-gated tests for removing values from a PostgreSQL enum
//! (`PostgresSqlGenerator`'s recreate-the-type `DO` block) against objects
//! the CLI's schemas cannot declare: partitioned tables, and defaults,
//! indexes and checks naming a removed value.
#![cfg(feature = "postgres")]

use prax_migrate::diff::{EnumAlterDiff, SchemaDiff};
use prax_migrate::sql::PostgresSqlGenerator;
use prax_postgres::PgConfig;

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

/// A client whose `search_path` is a new schema of its own, dropped when
/// the guard goes out of scope.
async fn schema_client(url: &str) -> (tokio_postgres::Client, String, DropGuard) {
    let schema = format!("prax_enum_{}", uuid::Uuid::new_v4().simple());
    let guard = DropGuard::schema(url, &schema);
    let config = PgConfig::from_url(url).expect("parse url");
    let client = prax_postgres::connect_standalone(&config)
        .await
        .expect("connect");
    client
        .batch_execute(&format!(
            "CREATE SCHEMA \"{schema}\"; SET search_path TO \"{schema}\""
        ))
        .await
        .expect("create schema");
    (client, schema, guard)
}

/// The migration removing `values` from enum `name`.
fn removal(name: &str, values: &[&str]) -> String {
    let diff = SchemaDiff {
        alter_enums: vec![EnumAlterDiff {
            name: name.to_string(),
            remove_values: values.iter().map(|v| (*v).to_string()).collect(),
            ..Default::default()
        }],
        ..Default::default()
    };
    PostgresSqlGenerator.generate(&diff).up
}

/// The message (and hint) of a failed statement.
fn db_message(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => format!(
            "{} [{}] {}",
            db.message(),
            db.code().code(),
            db.hint().unwrap_or_default()
        ),
        None => e.to_string(),
    }
}

async fn labels(c: &tokio_postgres::Client, name: &str) -> Vec<String> {
    c.query(
        "SELECT e.enumlabel::text FROM pg_enum e WHERE e.enumtypid = $1::text::regtype \
         ORDER BY e.enumsortorder",
        &[&name],
    )
    .await
    .unwrap()
    .into_iter()
    .map(|r| r.get(0))
    .collect()
}

/// Each index of `index`'s partition tree (itself first), with whether it
/// is valid.
async fn index_tree(c: &tokio_postgres::Client, index: &str) -> Vec<(String, bool)> {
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

/// A partial unique index on a range-partitioned table whose predicate
/// names the enum: removing a value recreates it on the parent and every
/// partition, all valid, so it still refuses a duplicate.
#[tokio::test]
async fn a_partitioned_tables_enum_index_survives_a_value_removal() {
    let Some(url) = e2e_url() else {
        return;
    };
    let (c, _schema, _guard) = schema_client(&url).await;
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('ok', 'meh', 'bad'); \
         CREATE TABLE ev (id int NOT NULL, at date NOT NULL, status mood NOT NULL) \
             PARTITION BY RANGE (at); \
         CREATE TABLE ev_2024 PARTITION OF ev FOR VALUES FROM ('2024-01-01') TO ('2025-01-01'); \
         CREATE TABLE ev_2025 PARTITION OF ev FOR VALUES FROM ('2025-01-01') TO ('2026-01-01'); \
         CREATE UNIQUE INDEX ev_one_ok ON ev (id, at) WHERE status = 'ok'; \
         INSERT INTO ev VALUES (1, '2024-05-01', 'ok'), (2, '2025-05-01', 'meh'); \
         ALTER TABLE ev ALTER COLUMN status SET DEFAULT 'meh'; \
         ALTER TABLE ONLY ev_2025 ALTER COLUMN status SET DEFAULT 'ok';",
    )
    .await
    .unwrap();
    assert_eq!(index_tree(&c, "ev_one_ok").await.len(), 3);

    let up = removal("mood", &["bad"]);
    c.batch_execute(&up)
        .await
        .unwrap_or_else(|e| panic!("{}\n{up}", db_message(&e)));

    assert_eq!(labels(&c, "mood").await, ["ok", "meh"]);
    let tree = index_tree(&c, "ev_one_ok").await;
    assert_eq!(tree.len(), 3, "{tree:?}");
    assert!(tree.iter().all(|(_, valid)| *valid), "{tree:?}");
    let def: String = c
        .query_one("SELECT pg_get_indexdef('ev_one_ok'::regclass)", &[])
        .await
        .unwrap()
        .get(0);
    assert!(
        def.starts_with("CREATE UNIQUE INDEX ev_one_ok ON ONLY ") && def.contains("'ok'::mood"),
        "{def}"
    );
    let dup = c
        .batch_execute("INSERT INTO ev VALUES (1, '2024-05-01', 'ok')")
        .await
        .expect_err("the unique index still holds");
    assert_eq!(dup.code().map(|s| s.code()), Some("23505"), "{dup}");
    c.batch_execute("INSERT INTO ev VALUES (1, '2024-05-01', 'meh')")
        .await
        .unwrap();
    // Each table keeps its own default, a partition's differing one too.
    let defaults: Vec<(String, String)> = c
        .query(
            "SELECT adrelid::regclass::text, pg_get_expr(adbin, adrelid) FROM pg_attrdef \
             WHERE adrelid IN ('ev'::regclass, 'ev_2024'::regclass, 'ev_2025'::regclass) ORDER BY 1",
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    assert_eq!(
        defaults,
        [
            ("ev".to_string(), "'meh'::mood".to_string()),
            ("ev_2024".to_string(), "'meh'::mood".to_string()),
            ("ev_2025".to_string(), "'ok'::mood".to_string()),
        ]
    );
}

/// A default, a check constraint or an index predicate naming a removed
/// value cannot be recreated: the removal fails naming the object and the
/// value, and nothing changes.
#[tokio::test]
async fn a_definition_naming_a_removed_value_is_named() {
    let Some(url) = e2e_url() else {
        return;
    };
    let (c, _schema, _guard) = schema_client(&url).await;
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('ok', 'meh', 'bad'); \
         CREATE TYPE moodier AS ENUM ('bad'); \
         CREATE TABLE t (id int, status mood, statuses mood[], other moodier, \
             CONSTRAINT mixed CHECK (status <> 'meh' OR other <> 'bad'));",
    )
    .await
    .unwrap();
    // A value of another type spelled alike (`'bad'::moodier`, in `mixed`)
    // is not mistaken for it.
    let up = removal("mood", &["bad"]);
    let cases = [
        (
            "ALTER TABLE t ALTER COLUMN status SET DEFAULT 'bad'",
            "ALTER TABLE t ALTER COLUMN status DROP DEFAULT",
            "cannot remove value 'bad' from enum mood: the default of column status of table t uses it",
        ),
        (
            "ALTER TABLE t ADD CONSTRAINT not_bad CHECK (status <> 'bad')",
            "ALTER TABLE t DROP CONSTRAINT not_bad",
            "cannot remove value 'bad' from enum mood: check constraint not_bad of table t uses it",
        ),
        (
            "CREATE INDEX bad_ones ON t (id) WHERE status IN ('meh', 'bad')",
            "DROP INDEX bad_ones",
            "cannot remove value 'bad' from enum mood: index bad_ones uses it",
        ),
        (
            "ALTER TABLE t ALTER COLUMN statuses SET DEFAULT '{ok,bad}'",
            "ALTER TABLE t ALTER COLUMN statuses DROP DEFAULT",
            "cannot remove values from enum mood: the default of column statuses of table t uses a \
             removed value (invalid input value for enum mood: \"bad\")",
        ),
    ];
    for (setup, undo, expected) in cases {
        c.batch_execute(setup).await.unwrap();
        let err = c.batch_execute(&up).await.expect_err(setup);
        let msg = db_message(&err);
        assert!(msg.contains(expected), "{setup}: {msg}");
        assert!(msg.contains("Nothing was changed"), "{setup}: {msg}");
        assert_eq!(labels(&c, "mood").await, ["ok", "meh", "bad"], "{setup}");
        c.batch_execute(undo).await.unwrap();
    }
    // With none left it goes through, keeping the other type's check.
    c.batch_execute(&up).await.unwrap();
    assert_eq!(labels(&c, "mood").await, ["ok", "meh"]);
    assert_eq!(labels(&c, "moodier").await, ["bad"]);
}

/// A value cannot be removed from an enum that is a partition key (of a
/// table, or of a sub-partitioned partition): PostgreSQL cannot change a
/// partition key column's type. The removal refuses up front, naming the
/// enum and the table, and nothing changes.
#[tokio::test]
async fn an_enum_partition_key_is_refused_by_name() {
    let Some(url) = e2e_url() else {
        return;
    };
    let (c, _schema, _guard) = schema_client(&url).await;
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('ok', 'meh', 'bad'); \
         CREATE TABLE ev (id int NOT NULL, status mood NOT NULL) PARTITION BY LIST (status); \
         CREATE TABLE ev_ok PARTITION OF ev FOR VALUES IN ('ok'); \
         CREATE TABLE ev_rest PARTITION OF ev FOR VALUES IN ('meh', 'bad'); \
         CREATE TYPE tone AS ENUM ('hi', 'lo'); \
         CREATE TABLE log (at date NOT NULL, t tone NOT NULL) PARTITION BY RANGE (at); \
         CREATE TABLE log_2024 PARTITION OF log FOR VALUES FROM ('2024-01-01') TO ('2025-01-01') \
             PARTITION BY LIST (t); \
         CREATE TABLE log_2024_all PARTITION OF log_2024 DEFAULT;",
    )
    .await
    .unwrap();
    for (name, value, table) in [("mood", "bad", "ev"), ("tone", "lo", "log_2024")] {
        let up = removal(name, &[value]);
        let err = c
            .batch_execute(&up)
            .await
            .expect_err("a partition key's enum is not changed");
        let message = db_message(&err);
        assert!(
            message.contains(&format!(
                "enum {name} is the partition key of table {table}; values cannot be removed \
                 automatically"
            )),
            "{message}"
        );
        assert!(message.contains("Nothing was changed"), "{message}");
    }
    assert_eq!(labels(&c, "mood").await, ["ok", "meh", "bad"]);
    assert_eq!(labels(&c, "tone").await, ["hi", "lo"]);
}
