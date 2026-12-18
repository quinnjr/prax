//! PRAX_E2E-gated tests for the Postgres event store and history.
#![cfg(feature = "postgres")]

use std::time::Duration;

use prax_migrate::event::{EventData, EventType};
use prax_migrate::event_store::MigrationEventStore;
use prax_migrate::history::MigrationHistoryRepository;
use prax_migrate::postgres::PgMigrationStore;
use prax_migrate::state::MigrationState;
use prax_postgres::{PgEngine, PgPoolBuilder};
use prax_query::traits::QueryEngine;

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

mod common;
use common::DropGuard;

struct Fixture {
    engine: PgEngine,
    schema: String,
    store: PgMigrationStore,
    /// Drops the schema even if the test panics.
    _guard: DropGuard,
}

impl Fixture {
    async fn new(url: &str) -> Self {
        let pool = PgPoolBuilder::new()
            .url(url)
            .max_connections(4)
            .connection_timeout(Duration::from_secs(10))
            .build()
            .await
            .expect("connect to postgres");
        let engine = PgEngine::new(pool);
        let schema = format!("prax_t_{}", uuid::Uuid::new_v4().simple());
        engine
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");
        let store = PgMigrationStore::new(engine.clone()).with_schema(schema.clone());
        Self {
            engine,
            _guard: DropGuard::schema(url, &schema),
            schema,
            store,
        }
    }

    async fn teardown(self) {
        self.engine
            .batch_execute(&format!("DROP SCHEMA \"{}\" CASCADE", self.schema))
            .await
            .expect("drop schema");
    }
}

fn applied(checksum: &str) -> EventData {
    EventData::Applied {
        checksum: checksum.to_string(),
        duration_ms: 12,
        applied_by: None,
        up_sql_preview: None,
        auto_generated: false,
    }
}

fn step(index: usize) -> EventData {
    EventData::StepApplied {
        step_index: index,
        step_name: format!("step{index}"),
        checksum: format!("sum{index}"),
        duration_ms: 1,
    }
}

#[tokio::test]
async fn initialize_is_idempotent() {
    let Some(url) = e2e_url() else { return };
    let fx = Fixture::new(&url).await;
    MigrationEventStore::initialize(&fx.store).await.unwrap();
    MigrationEventStore::initialize(&fx.store).await.unwrap();
    MigrationHistoryRepository::initialize(&fx.store)
        .await
        .unwrap();
    assert!(fx.store.get_all_events().await.unwrap().is_empty());
    fx.teardown().await;
}

/// `oid` of the event log's `valid_event_type` constraint. Dropping and
/// re-adding the constraint gives it a new oid.
async fn constraint_oid(fx: &Fixture) -> i64 {
    let rows = fx
        .engine
        .aggregate_query(
            &format!(
                "SELECT oid::bigint AS n FROM pg_constraint \
                 WHERE conname = 'valid_event_type' \
                   AND conrelid = to_regclass('\"{}\"._prax_migrations')",
                fx.schema
            ),
            Vec::new(),
        )
        .await
        .expect("constraint oid");
    match rows.first().and_then(|r| r.get("n")) {
        Some(prax_query::filter::FilterValue::Int(n)) => *n,
        other => panic!("no valid_event_type constraint: {other:?}"),
    }
}

/// A second initialize on an up-to-date event log issues no `ALTER TABLE`:
/// the constraint is not dropped and re-added (its oid is unchanged).
#[tokio::test]
async fn initialize_does_not_alter_an_up_to_date_table() {
    let Some(url) = e2e_url() else { return };
    let fx = Fixture::new(&url).await;
    MigrationEventStore::initialize(&fx.store).await.unwrap();
    let before = constraint_oid(&fx).await;
    MigrationEventStore::initialize(&fx.store).await.unwrap();
    MigrationHistoryRepository::initialize(&fx.store)
        .await
        .unwrap();
    assert_eq!(constraint_oid(&fx).await, before);
    fx.teardown().await;
}

#[tokio::test]
async fn initialize_upgrades_v2_constraint() {
    let Some(url) = e2e_url() else { return };
    let fx = Fixture::new(&url).await;
    fx.engine
        .batch_execute(&format!(
            r#"CREATE TABLE "{}"."_prax_migrations" (
                event_id BIGSERIAL PRIMARY KEY,
                migration_id VARCHAR(255) NOT NULL,
                event_type VARCHAR(50) NOT NULL,
                event_data JSONB NOT NULL,
                created_at TIMESTAMP WITH TIME ZONE NOT NULL DEFAULT NOW(),
                CONSTRAINT valid_event_type CHECK (event_type IN ('applied', 'rolled_back', 'failed', 'resolved'))
            )"#,
            fx.schema
        ))
        .await
        .unwrap();
    MigrationEventStore::initialize(&fx.store).await.unwrap();
    fx.store
        .append_event("m1", EventType::StepApplied, step(0))
        .await
        .expect("step_applied accepted after upgrade");
    fx.teardown().await;
}

#[tokio::test]
async fn append_and_replay() {
    let Some(url) = e2e_url() else { return };
    let fx = Fixture::new(&url).await;
    MigrationEventStore::initialize(&fx.store).await.unwrap();
    let a = fx
        .store
        .append_event("m1", EventType::StepApplied, step(0))
        .await
        .unwrap();
    let b = fx
        .store
        .append_event("m1", EventType::StepApplied, step(1))
        .await
        .unwrap();
    assert!(b > a);
    fx.store
        .append_event("m2", EventType::Applied, applied("c2"))
        .await
        .unwrap();

    let all = fx.store.get_all_events().await.unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].event_id, a);
    assert_eq!(fx.store.get_events("m1").await.unwrap().len(), 2);
    assert_eq!(
        fx.store
            .get_events_by_type(EventType::Applied)
            .await
            .unwrap()
            .len(),
        1
    );
    let since = all[0].created_at - time::Duration::seconds(5);
    assert_eq!(fx.store.get_events_since(since).await.unwrap().len(), 3);
    // `since` equal to an event's own timestamp includes that event.
    let exact = fx.store.get_events_since(all[2].created_at).await.unwrap();
    assert!(exact.iter().any(|e| e.event_id == all[2].event_id));

    let state = MigrationState::from_events(all);
    assert_eq!(state.completed_steps("m1"), vec![0, 1]);
    assert!(state.is_applied("m2"));
    fx.teardown().await;
}

#[tokio::test]
async fn history_reflects_applied_and_rolled_back() {
    let Some(url) = e2e_url() else { return };
    let fx = Fixture::new(&url).await;
    MigrationHistoryRepository::initialize(&fx.store)
        .await
        .unwrap();
    fx.store.record_applied("m1", "c1", 10).await.unwrap();
    fx.store.record_applied("m2", "c2", 20).await.unwrap();
    assert!(fx.store.is_applied("m1").await.unwrap());
    let rows = fx.store.get_applied().await.unwrap();
    assert_eq!(
        rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["m1", "m2"]
    );
    assert_eq!(rows[1].checksum, "c2");
    assert_eq!(rows[1].duration_ms, 20);
    assert_eq!(fx.store.get_last_applied().await.unwrap().unwrap().id, "m2");

    fx.store.record_rollback("m2").await.unwrap();
    assert!(!fx.store.is_applied("m2").await.unwrap());
    assert_eq!(fx.store.get_applied().await.unwrap().len(), 1);
    assert_eq!(fx.store.get_last_applied().await.unwrap().unwrap().id, "m1");
    fx.teardown().await;
}

#[tokio::test]
async fn append_in_rolls_back_with_tx() {
    let Some(url) = e2e_url() else { return };
    let fx = Fixture::new(&url).await;
    MigrationEventStore::initialize(&fx.store).await.unwrap();

    let store = &fx.store;
    let res: Result<(), _> = fx
        .engine
        .transaction(|tx| async move {
            store
                .append_in(&tx, "m1", EventType::StepApplied, step(0))
                .await
                .map_err(|e| prax_query::QueryError::internal(e.to_string()))?;
            Err(prax_query::QueryError::internal("force rollback"))
        })
        .await;
    assert!(res.is_err());
    assert!(fx.store.get_all_events().await.unwrap().is_empty());

    fx.engine
        .transaction(|tx| async move {
            store
                .append_in(&tx, "m1", EventType::StepApplied, step(0))
                .await
                .map_err(|e| prax_query::QueryError::internal(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(fx.store.get_all_events().await.unwrap().len(), 1);

    let lock = MigrationEventStore::acquire_lock(&fx.store).await;
    assert!(lock.is_err());
    fx.teardown().await;
}

#[tokio::test]
async fn initialize_without_database_create_privilege() {
    let Some(url) = e2e_url() else { return };
    let fx = Fixture::new(&url).await;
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
    fx.engine
        .batch_execute(&format!(
            "CREATE ROLE \"{role}\" LOGIN PASSWORD 'pw'; \
             GRANT CONNECT ON DATABASE \"{db}\" TO \"{role}\"; \
             REVOKE CREATE ON DATABASE \"{db}\" FROM \"{role}\"; \
             GRANT USAGE, CREATE ON SCHEMA \"{}\" TO \"{role}\"",
            fx.schema
        ))
        .await
        .expect("create role");

    let (scheme_user, rest) = url.split_once('@').expect("url has credentials");
    let scheme = scheme_user.split("://").next().unwrap();
    let role_url = format!("{scheme}://{role}:pw@{rest}");
    let pool = PgPoolBuilder::new()
        .url(role_url)
        .max_connections(1)
        .connection_timeout(Duration::from_secs(10))
        .build()
        .await
        .expect("connect as limited role");
    let store = PgMigrationStore::new(PgEngine::new(pool.clone())).with_schema(fx.schema.clone());
    let result = MigrationEventStore::initialize(&store).await;
    pool.close();

    let cleanup = fx
        .engine
        .batch_execute(&format!(
            "DROP SCHEMA \"{}\" CASCADE; \
             REVOKE ALL ON DATABASE \"{db}\" FROM \"{role}\"; \
             DROP ROLE \"{role}\"",
            fx.schema
        ))
        .await;
    result.expect("initialize succeeds without database CREATE");
    cleanup.expect("cleanup");
}

#[tokio::test]
async fn append_in_keeps_sqlstate() {
    let Some(url) = e2e_url() else {
        return;
    };
    let fx = Fixture::new(&url).await;
    // The event log was never initialized: 42P01 undefined_table.
    let err = fx
        .store
        .append_in(fx.store.engine(), "m1", EventType::Applied, applied("c"))
        .await
        .unwrap_err();
    assert_eq!(err.sqlstate(), Some("42P01"), "{err:?}");
    fx.teardown().await;
}

fn resolved(resolution_type: &str, checksum: Option<&str>) -> EventData {
    EventData::Resolved {
        resolution_type: resolution_type.to_string(),
        old_checksum: None,
        new_checksum: checksum.map(str::to_string),
        reason: "test".to_string(),
        resolved_by: None,
    }
}

/// get_applied orders by the event that most recently made each migration
/// applied: an `applied` resolution after a `rolled_back` one moves the
/// migration after one applied in between, even though its last `Applied`
/// event is older.
#[tokio::test]
async fn get_applied_orders_by_the_latest_event_that_applied_it() {
    let Some(url) = e2e_url() else {
        return;
    };
    let fx = Fixture::new(&url).await;
    MigrationEventStore::initialize(&fx.store).await.unwrap();
    fx.store
        .append_event("m1", EventType::Applied, applied("c1"))
        .await
        .unwrap();
    fx.store
        .append_event("m2", EventType::Applied, applied("c2"))
        .await
        .unwrap();
    fx.store
        .append_event("m1", EventType::Resolved, resolved("rolled_back", None))
        .await
        .unwrap();
    fx.store
        .append_event("m1", EventType::Resolved, resolved("applied", Some("c1")))
        .await
        .unwrap();

    let ids: Vec<String> = fx
        .store
        .get_applied()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ids, vec!["m2", "m1"]);
    assert_eq!(fx.store.get_last_applied().await.unwrap().unwrap().id, "m1");
    fx.teardown().await;
}
