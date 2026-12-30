//! `@increment_on_change` / `#[prax(increment_on_change(...))]`: every typed
//! update moves the counter in the statement that makes the change, and only
//! when a watched value really changes.
//!
//! Gated by `PRAX_E2E=1`, one test for each database, all running the same
//! cases:
//!
//! ```sh
//! PRAX_E2E=1 cargo test --test change_counter -- --include-ignored
//! ```

use std::time::Duration;

use prax_orm::{Model, client};
use prax_query::capabilities::SupportsNestedWrites;
use prax_query::change_counter::ChangeCounter;
use prax_query::filter::{Filter, FilterValue};
use prax_query::inputs::WriteOp;
use prax_query::nested::NestedWriteOp;
use prax_query::operations::{
    FindUniqueOperation, UpdateManyOperation, UpdateOperation, UpsertOperation,
};
use prax_query::traits::{Model as _, QueryEngine};

mod from_schema {
    prax_orm::prax_schema!("tests/fixtures/change_counter.prax");
}

#[derive(Model, Debug, Clone)]
#[prax(table = "cc_accounts")]
pub struct Account {
    #[prax(id)]
    pub id: i32,
    pub team_id: Option<i32>,
    #[prax(column = "password_hash")]
    pub password: Option<String>,
    pub status: String,
    pub name: Option<String>,
    #[prax(default = "0", increment_on_change(password, status))]
    pub credential_epoch: i64,
    #[prax(default = "0", increment_on_change(team_id))]
    pub moves: i64,
    pub settings: Option<serde_json::Value>,
    #[prax(default = "0", increment_on_change(settings))]
    pub revision: i64,
}

#[derive(Model, Debug, Clone)]
#[prax(table = "cc_teams")]
pub struct Team {
    #[prax(id)]
    pub id: i32,
    pub name: String,
    #[prax(relation(target = "Account", foreign_key = "team_id"))]
    pub accounts: Vec<Account>,
}

client!(Account, Team);

/// The declaration names fields; the counters are over columns.
#[test]
fn a_model_knows_its_counters() {
    const EPOCH: &[&str] = &["password_hash", "status"];
    assert_eq!(
        Account::CHANGE_COUNTERS,
        [
            ChangeCounter {
                column: "credential_epoch",
                watches: EPOCH
            },
            ChangeCounter {
                column: "moves",
                watches: &["team_id"]
            },
            ChangeCounter {
                column: "revision",
                watches: &["settings"]
            },
        ]
    );
    assert!(Team::CHANGE_COUNTERS.is_empty());
    assert_eq!(
        from_schema::account::Account::CHANGE_COUNTERS,
        [ChangeCounter {
            column: "credential_epoch",
            watches: EPOCH
        }]
    );
}

fn by_id(id: i32) -> Filter {
    Filter::Equals("id".into(), FilterValue::Int(id.into()))
}

fn text(value: &str) -> WriteOp {
    WriteOp::Set(FilterValue::String(value.into()))
}

struct Cases<E> {
    engine: E,
    /// SQL Server has no single-statement upsert.
    upserts: bool,
}

impl<E: QueryEngine + SupportsNestedWrites> Cases<E> {
    async fn sql(&self, sql: &str) {
        self.engine.execute_raw(sql, vec![]).await.unwrap();
    }

    async fn add(&self, id: i32) {
        self.sql(&format!(
            "INSERT INTO cc_accounts (id, password_hash, status) VALUES ({id}, 'old', 'active')"
        ))
        .await;
    }

    /// The credential epoch and the moves of account `id`.
    async fn counters(&self, id: i32) -> (i64, i64) {
        let find = FindUniqueOperation::<E, Account>::new(self.engine.clone());
        let account = find.r#where(by_id(id)).exec().await.unwrap();
        (account.credential_epoch, account.moves)
    }

    async fn nested(&self, op: NestedWriteOp) {
        op.execute(&self.engine, &FilterValue::Int(1))
            .await
            .unwrap();
    }

    async fn run(&self) {
        self.sql("INSERT INTO cc_teams (id, name) VALUES (1, 't'), (2, 't')")
            .await;
        self.updates().await;
        if self.upserts {
            self.upserts().await;
        }
        self.nested_writes().await;
        self.connections().await;
    }

    async fn updates(&self) {
        self.add(1).await;
        let update = || UpdateOperation::<E, Account>::new(self.engine.clone()).r#where(by_id(1));
        let changed = update().set("password_hash", "new").exec().await.unwrap();
        assert_eq!(changed[0].credential_epoch, 1, "a changed value");
        assert_eq!(changed[0].password.as_deref(), Some("new"));
        update().set("password_hash", "new").exec().await.unwrap();
        assert_eq!(self.counters(1).await, (1, 0), "the same value");
        update().set("name", "n").exec().await.unwrap();
        assert_eq!(self.counters(1).await, (1, 0), "another column");
        let both = update().set("password_hash", "x").set("status", "off");
        both.exec().await.unwrap();
        assert_eq!(self.counters(1).await, (2, 0), "two at once count once");
        update()
            .set_op("password_hash", WriteOp::Unset)
            .exec()
            .await
            .unwrap();
        assert_eq!(self.counters(1).await, (3, 0), "to NULL");
        update()
            .set_op("password_hash", WriteOp::Unset)
            .exec()
            .await
            .unwrap();
        assert_eq!(self.counters(1).await, (3, 0), "from NULL to NULL");
        update().set("password_hash", "y").exec().await.unwrap();
        assert_eq!(self.counters(1).await, (4, 0), "from NULL");
        let explicit = update()
            .set("password_hash", "z")
            .increment("credential_epoch", 10);
        explicit.exec().await.unwrap();
        assert_eq!(
            self.counters(1).await,
            (14, 0),
            "the update's own value wins"
        );

        // By value, however the database stores it.
        for (settings, revision) in [
            (serde_json::json!({"b": [1, 2], "a": "x"}), 1),
            (serde_json::json!({"b": [1, 2], "a": "x"}), 1),
            (serde_json::json!({"b": [2, 1], "a": "x"}), 2),
        ] {
            let changed = update().set("settings", FilterValue::Json(settings));
            assert_eq!(changed.exec().await.unwrap()[0].revision, revision);
        }

        // Each row for itself.
        self.add(2).await;
        let many = UpdateManyOperation::<E, Account>::new(self.engine.clone());
        let many = many.r#where(Filter::In("id".into(), vec![1.into(), 2.into()]));
        many.set("status", "off").exec().await.unwrap();
        assert_eq!(self.counters(1).await, (14, 0));
        assert_eq!(self.counters(2).await, (1, 0));
    }

    async fn upserts(&self) {
        self.add(10).await;
        let upsert = |password: &str| {
            let upsert = UpsertOperation::<E, Account>::new(self.engine.clone());
            let upsert = upsert.r#where(by_id(10)).create_set("id", 10);
            let upsert = upsert.create_set("status", "active");
            upsert.update_set("password_hash", password)
        };
        for expected in ["a changed value", "the same value"] {
            if self.engine.dialect().insert_has_returning() {
                upsert("new").exec().await.unwrap();
            } else {
                // MySQL would look for the row by an id it did not generate.
                let (sql, params) = upsert("new").build_sql(self.engine.dialect());
                self.engine.execute_raw(&sql, params).await.unwrap();
            }
            assert_eq!(self.counters(10).await, (1, 0), "{expected}");
        }
        // With a nested write it is an UPDATE, then an INSERT if needed.
        let nested = upsert("newer").with_update_nested(NestedWriteOp::Create {
            relation: "none",
            target_table: "cc_teams",
            foreign_key: "id",
            payload: vec![],
        });
        nested.exec().await.unwrap();
        assert_eq!(self.counters(10).await, (2, 0), "beside a nested write");
    }

    async fn nested_writes(&self) {
        let counters = Account::CHANGE_COUNTERS;
        self.add(20).await;
        self.nested(connect(20)).await;
        let update = |password: &str| {
            let op = NestedWriteOp::Update {
                relation: "accounts",
                target_table: "cc_accounts",
                target_pk: "id",
                pk: 20.into(),
                payload: vec![("password_hash".into(), text(password))],
            };
            NestedWriteOp::counted(counters, op)
        };
        self.nested(update("new")).await;
        self.nested(update("new")).await;
        assert_eq!(self.counters(20).await, (1, 1), "update");
        let many = NestedWriteOp::UpdateMany {
            relation: "accounts",
            target_table: "cc_accounts",
            foreign_key: "team_id",
            filter: by_id(20),
            payload: vec![("status".into(), text("off"))],
        };
        self.nested(NestedWriteOp::counted(counters, many)).await;
        assert_eq!(self.counters(20).await, (2, 1), "update_many");
        let upsert = NestedWriteOp::Upsert {
            relation: "accounts",
            target_table: "cc_accounts",
            foreign_key: "team_id",
            target_pk: "id",
            pk: 20.into(),
            create_payload: vec![("id".into(), 20.into()), ("status".into(), "off".into())],
            update_payload: vec![
                ("password_hash".into(), text("newer")),
                ("moves".into(), WriteOp::Increment(5.into())),
            ],
        };
        self.nested(NestedWriteOp::counted(counters, upsert)).await;
        assert_eq!(self.counters(20).await, (3, 6), "upsert");
    }

    /// Connecting and disconnecting write the child's foreign key.
    async fn connections(&self) {
        let counters = Account::CHANGE_COUNTERS;
        self.add(30).await;
        let set = |pks: Vec<FilterValue>| {
            let op = NestedWriteOp::Set {
                relation: "accounts",
                target_table: "cc_accounts",
                foreign_key: "team_id",
                target_pk: "id",
                set_pks: pks,
            };
            NestedWriteOp::counted(counters, op)
        };
        self.nested(connect(30)).await;
        assert_eq!(self.counters(30).await, (0, 1), "connect");
        self.nested(set(vec![30.into()])).await;
        assert_eq!(self.counters(30).await, (0, 1), "set, already connected");
        self.nested(set(vec![20.into()])).await;
        assert_eq!(self.counters(30).await, (0, 2), "set, now disconnected");
        let connect_or_create = NestedWriteOp::ConnectOrCreate {
            relation: "accounts",
            target_table: "cc_accounts",
            foreign_key: "team_id",
            where_filter: by_id(30),
            create_payload: vec![],
        };
        self.nested(NestedWriteOp::counted(counters, connect_or_create))
            .await;
        assert_eq!(self.counters(30).await, (0, 3), "connect_or_create");
        let disconnect = NestedWriteOp::Disconnect {
            relation: "accounts",
            target_table: "cc_accounts",
            foreign_key: "team_id",
            target_pk: "id",
            pk: 30.into(),
        };
        self.nested(NestedWriteOp::counted(counters, disconnect))
            .await;
        assert_eq!(self.counters(30).await, (0, 4), "disconnect");
        self.nested(set(vec![])).await;
        assert_eq!(self.counters(30).await, (0, 4), "set to none");

        // Beside an update, and nothing is kept when a child is not there.
        self.sql("UPDATE cc_teams SET name = 'before' WHERE id = 1")
            .await;
        let update = |ids: &[i32]| {
            let update = UpdateOperation::<E, Team>::new(self.engine.clone());
            let update = update.r#where(by_id(1)).set("name", "after");
            ids.iter().fold(update, |u, id| u.with(connect(*id)))
        };
        for ids in [&[30, 999][..], &[999]] {
            let error = update(ids).exec().await.unwrap_err();
            assert!(error.is_not_found(), "{ids:?}: {error}");
        }
        assert_eq!(self.counters(30).await, (0, 4), "rolled back");
        update(&[20, 30]).exec().await.unwrap();
        assert_eq!(self.counters(30).await, (0, 5), "connect several");
    }
}

/// Connect account `id`, by the generated accessor, which knows the target's
/// counters itself.
fn connect(id: i32) -> NestedWriteOp {
    team::accounts::connect(id)
}

fn enabled() -> bool {
    let enabled = std::env::var("PRAX_E2E").as_deref() == Ok("1");
    if !enabled {
        eprintln!("skipping: PRAX_E2E not set");
    }
    enabled
}

fn url(variable: &str, default: &str) -> String {
    std::env::var(variable).unwrap_or_else(|_| default.to_string())
}

/// The tables, each made afresh.
fn tables(text: &str, json: &str) -> Vec<String> {
    vec![
        "DROP TABLE IF EXISTS cc_accounts".to_string(),
        "DROP TABLE IF EXISTS cc_teams".to_string(),
        format!("CREATE TABLE cc_teams (id INT PRIMARY KEY, name {text} NOT NULL)"),
        format!(
            "CREATE TABLE cc_accounts (id INT PRIMARY KEY, team_id INT, password_hash {text}, \
             status {text} NOT NULL, name {text}, credential_epoch BIGINT NOT NULL DEFAULT 0, \
             moves BIGINT NOT NULL DEFAULT 0, settings {json}, \
             revision BIGINT NOT NULL DEFAULT 0)"
        ),
    ]
}

const TIMEOUT: Duration = Duration::from_secs(15);

#[tokio::test]
#[ignore = "PRAX_E2E=1"]
async fn counts_changes_on_sqlite() {
    if !enabled() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let config = prax_sqlite::SqliteConfig::file(dir.path().join("cc.sqlite"));
    let pool = prax_sqlite::SqlitePool::builder().config(config);
    let pool = pool.max_connections(2).build().await.unwrap();
    let conn = pool.get().await.unwrap();
    let tables = tables("TEXT", "TEXT").join(";");
    conn.execute_batch(&tables).await.unwrap();
    drop(conn);
    let engine = prax_sqlite::SqliteEngine::new(pool);
    Cases {
        engine,
        upserts: true,
    }
    .run()
    .await;
}

#[tokio::test]
async fn counts_changes_on_redb() {
    let engine = prax_redb::RedbEngine::in_memory().await.unwrap();
    for table in tables("TEXT", "JSON") {
        engine.execute_raw(&table, vec![]).await.unwrap();
    }
    Cases {
        engine,
        upserts: true,
    }
    .run()
    .await;
}

#[tokio::test]
#[ignore = "requires docker-compose postgres (PRAX_E2E=1)"]
async fn counts_changes_on_postgres() {
    if !enabled() {
        return;
    }
    let url = url(
        "POSTGRES_URL",
        "postgres://prax:prax_test_password@localhost:5432/prax_test",
    );
    let pool = prax_postgres::PgPoolBuilder::new().url(url);
    let pool = pool.connection_timeout(TIMEOUT).build().await.unwrap();
    let conn = pool.get().await.unwrap();
    let tables = tables("TEXT", "JSONB").join(";");
    conn.batch_execute(&tables).await.unwrap();
    drop(conn);
    let engine = prax_postgres::PgEngine::new(pool);
    Cases {
        engine,
        upserts: true,
    }
    .run()
    .await;
}

#[tokio::test]
#[ignore = "requires docker-compose mysql (PRAX_E2E=1)"]
async fn counts_changes_on_mysql() {
    if !enabled() {
        return;
    }
    let url = url(
        "MYSQL_URL",
        "mysql://prax:prax_test_password@localhost:3307/prax_test",
    );
    let pool = prax_mysql::MysqlPoolBuilder::new().url(url);
    let pool = pool.connection_timeout(TIMEOUT).build().await.unwrap();
    let mut conn = pool.get().await.unwrap();
    for table in tables("VARCHAR(255)", "JSON") {
        conn.execute(&table).await.unwrap();
    }
    drop(conn);
    let engine = prax_mysql::MysqlEngine::new(pool);
    Cases {
        engine,
        upserts: true,
    }
    .run()
    .await;
}

#[tokio::test]
#[ignore = "requires docker-compose mssql (PRAX_E2E=1)"]
async fn counts_changes_on_mssql() {
    if !enabled() {
        return;
    }
    let url = url(
        "MSSQL_URL",
        "server=localhost,1433;database=master;user=sa;password=Prax_Test_Password123!;\
         trustservercertificate=true",
    );
    let config = prax_mssql::MssqlConfig::from_connection_string(&url).unwrap();
    let pool = prax_mssql::MssqlPool::builder().config(config);
    let pool = pool.connection_timeout(TIMEOUT).trust_cert(true);
    let pool = pool.build().await.unwrap();
    let mut conn = pool.get().await.unwrap();
    for table in tables("NVARCHAR(255)", "NVARCHAR(MAX)") {
        conn.batch_execute(&table).await.unwrap();
    }
    drop(conn);
    let engine = prax_mssql::MssqlEngine::new(pool);
    Cases {
        engine,
        upserts: false,
    }
    .run()
    .await;
}
