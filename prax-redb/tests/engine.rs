//! Runs SQL through the public `QueryEngine` API against in-memory and
//! on-disk databases. No external services are needed.

#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::time::Duration;

use prax_query::error::{ErrorCode, QueryError, QueryResult};
use prax_query::filter::{Filter, FilterValue};
use prax_query::row::{FromRow, RowError, RowRef};
use prax_query::traits::{Model, QueryEngine};
use prax_redb::{RedbConfig, RedbEngine};

#[derive(Debug, Clone, PartialEq)]
struct User {
    id: i64,
    email: String,
    age: Option<i64>,
}

impl Model for User {
    const MODEL_NAME: &'static str = "User";
    const TABLE_NAME: &'static str = "users";
    const PRIMARY_KEY: &'static [&'static str] = &["id"];
    const COLUMNS: &'static [&'static str] = &["id", "email", "age"];
}

impl FromRow for User {
    fn from_row(row: &impl RowRef) -> Result<Self, RowError> {
        Ok(Self {
            id: row.get_i64("id")?,
            email: row.get_string("email")?,
            age: row.get_i64_opt("age")?,
        })
    }
}

fn p(values: impl IntoIterator<Item = FilterValue>) -> Vec<FilterValue> {
    values.into_iter().collect()
}

async fn run(e: &RedbEngine, sql: &str) -> QueryResult<u64> {
    e.execute_raw(sql, vec![]).await
}

async fn ok(e: &RedbEngine, sql: &str) -> u64 {
    run(e, sql)
        .await
        .unwrap_or_else(|err| panic!("{sql}: {err}"))
}

async fn fails(e: &RedbEngine, sql: &str) -> QueryError {
    match run(e, sql).await {
        Ok(n) => panic!("{sql}: expected an error, affected {n}"),
        Err(err) => err,
    }
}

/// Rows of a query as maps.
async fn maps(e: &RedbEngine, sql: &str) -> Vec<HashMap<String, FilterValue>> {
    e.aggregate_query(sql, vec![])
        .await
        .unwrap_or_else(|err| panic!("{sql}: {err}"))
}

/// The single column `v` of every row.
async fn vs(e: &RedbEngine, sql: &str) -> Vec<FilterValue> {
    let rows = maps(e, sql).await;
    rows.into_iter()
        .map(|mut r| r.remove("v").unwrap())
        .collect()
}

fn ints(values: impl IntoIterator<Item = i64>) -> Vec<FilterValue> {
    values.into_iter().map(FilterValue::Int).collect()
}

/// Users 1..=5 named a..e; ages 10, 20, NULL, 40, 50.
async fn users() -> RedbEngine {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(
        &e,
        "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, email TEXT NOT NULL UNIQUE, age INTEGER)",
    )
    .await;
    ok(
        &e,
        "INSERT INTO users (email, age) VALUES ('a', 10), ('b', 20), ('c', NULL), ('d', 40), ('e', 50)",
    )
    .await;
    e
}

async fn ids(e: &RedbEngine, rest: &str) -> Vec<FilterValue> {
    vs(e, &format!("SELECT id AS v FROM users {rest}")).await
}

#[tokio::test]
async fn model_round_trip() {
    let e = RedbEngine::in_memory().await.unwrap();
    assert!(e.ensure_table::<User>().await.unwrap());
    assert!(!e.ensure_table::<User>().await.unwrap());

    let sql = "INSERT INTO users (email, age) VALUES (?1, ?2) RETURNING *";
    let created: User = e
        .execute_insert(sql, p(["a".into(), 30.into()]))
        .await
        .unwrap();
    assert_eq!(
        created,
        User {
            id: 1,
            email: "a".into(),
            age: Some(30)
        }
    );

    let sql = "SELECT * FROM users WHERE \"id\" = ?1";
    let found: User = e.query_one(sql, p([1.into()])).await.unwrap();
    assert_eq!(found, created);
    let missing: Option<User> = e.query_optional(sql, p([2.into()])).await.unwrap();
    assert_eq!(missing, None);
    let err = e.query_one::<User>(sql, p([2.into()])).await.unwrap_err();
    assert!(err.is_not_found());

    let sql = "UPDATE users SET age = age + ?1 WHERE id = ?2 RETURNING *";
    let updated: Vec<User> = e
        .execute_update(sql, p([1.into(), 1.into()]))
        .await
        .unwrap();
    assert_eq!(updated[0].age, Some(31));

    let sql = "DELETE FROM users WHERE id = ?1";
    assert_eq!(e.execute_delete(sql, p([1.into()])).await.unwrap(), 1);
    let count = e.count("SELECT COUNT(*) FROM users", vec![]).await.unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn filters_with_and_without_an_index() {
    let e = users().await;
    for pass in 0..2 {
        let check = async |filter: &str, expected: &[i64]| {
            let got = ids(&e, &format!("WHERE {filter} ORDER BY id")).await;
            assert_eq!(
                got,
                ints(expected.iter().copied()),
                "{filter} (pass {pass})"
            );
        };
        check("id = 3", &[3]).await;
        check("3 = id", &[3]).await;
        check("id > 3", &[4, 5]).await;
        check("id >= 3 AND id < 5", &[3, 4]).await;
        check("3 <= id", &[3, 4, 5]).await;
        check("id IN (5, 1, 1, 9)", &[1, 5]).await;
        check("id NOT IN (1, 2, 3)", &[4, 5]).await;
        check("id BETWEEN 2 AND 3", &[2, 3]).await;
        check("id NOT BETWEEN 2 AND 3", &[1, 4, 5]).await;
        check("email = 'b'", &[2]).await;
        check("email IN ('b', 'd') AND id > 2", &[4]).await;
        check("age = 20", &[2]).await;
        check("age = 20.0", &[2]).await;
        check("age > 10 AND age <= 40", &[2, 4]).await;
        check("age < 20", &[1]).await;
        check("age IS NULL", &[3]).await;
        check("age IS NOT NULL", &[1, 2, 4, 5]).await;
        // Comparisons with NULL are unknown, also when negated.
        check("age = NULL", &[]).await;
        check("NOT (age = 10)", &[2, 4, 5]).await;
        check("age NOT IN (10, NULL)", &[]).await;
        check("age IN (10, NULL)", &[1]).await;
        check("age = 10 OR email = 'e'", &[1, 5]).await;
        check("(age = 10 OR age = 20) AND NOT (email = 'a')", &[2]).await;
        check("id = 1 AND id = 2", &[]).await;
        check("id > 5 AND id < 2", &[]).await;
        check("TRUE", &[1, 2, 3, 4, 5]).await;
        check("FALSE", &[]).await;
        ok(&e, "CREATE INDEX IF NOT EXISTS users_age ON users (age)").await;
    }
}

#[tokio::test]
async fn ordering_and_paging() {
    let e = users().await;
    let check = async |rest: &str, expected: &[i64]| {
        assert_eq!(
            ids(&e, rest).await,
            ints(expected.iter().copied()),
            "{rest}"
        );
    };
    check("ORDER BY id DESC", &[5, 4, 3, 2, 1]).await;
    check("ORDER BY id DESC LIMIT 2", &[5, 4]).await;
    check("ORDER BY id DESC LIMIT 2 OFFSET 1", &[4, 3]).await;
    check("WHERE id < 4 ORDER BY id DESC LIMIT 2", &[3, 2]).await;
    check("WHERE id IN (2, 4, 5) ORDER BY id DESC LIMIT 2", &[5, 4]).await;
    check("WHERE id > 1 ORDER BY id LIMIT 0", &[]).await;
    check("ORDER BY age", &[3, 1, 2, 4, 5]).await;
    check("ORDER BY age DESC", &[5, 4, 2, 1, 3]).await;
    check("ORDER BY age NULLS LAST", &[1, 2, 4, 5, 3]).await;
    check("ORDER BY age DESC NULLS FIRST", &[3, 5, 4, 2, 1]).await;
    check("ORDER BY age > 15, id DESC", &[3, 1, 5, 4, 2]).await;
    check("ORDER BY id OFFSET 3", &[4, 5]).await;
}

#[tokio::test]
async fn like_is_case_sensitive_and_honours_escape() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(&e, "CREATE TABLE t (v TEXT PRIMARY KEY)").await;
    ok(&e, r"INSERT INTO t VALUES ('100%'), ('1000'), ('Abc')").await;
    let filter = Filter::Contains("v".into(), "0%".into());
    let (sql, params) = filter.to_sql(0, e.dialect());
    let sql = format!("SELECT v FROM t WHERE {sql}");
    let rows = e.aggregate_query(&sql, params).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["v"], "100%".into());
    assert!(vs(&e, "SELECT v FROM t WHERE v LIKE 'a%'").await.is_empty());
    assert_eq!(vs(&e, "SELECT v FROM t WHERE v ILIKE 'a%'").await.len(), 1);
    assert_eq!(
        vs(&e, "SELECT v FROM t WHERE LOWER(v) LIKE 'a%'")
            .await
            .len(),
        1
    );
}

#[tokio::test]
async fn values_are_parameters_not_sql() {
    let e = users().await;
    let evil = "x'; DROP TABLE users; --";
    e.execute_raw("INSERT INTO users (email) VALUES (?)", p([evil.into()]))
        .await
        .unwrap();
    let found: User = e
        .query_one("SELECT * FROM users WHERE email = ?", p([evil.into()]))
        .await
        .unwrap();
    assert_eq!(found.email, evil);
    let err = fails(&e, "DELETE FROM users; DROP TABLE users").await;
    assert_eq!(ids(&e, "").await.len(), 6, "{err}");
}

#[tokio::test]
async fn placeholders() {
    let e = users().await;
    for sql in [
        "SELECT * FROM users WHERE email = ?1 AND age = ?2",
        "SELECT * FROM users WHERE age = ?2 AND email = ?1",
        "SELECT * FROM users WHERE email = $1 AND age = $2",
        "SELECT * FROM users WHERE email = ? AND age = ?",
    ] {
        let params = p(["b".into(), 20.into()]);
        let found: Vec<User> = e.query_many(sql, params).await.unwrap();
        assert_eq!(found.len(), 1, "{sql}");
    }
    let err = fails(&e, "DELETE FROM users WHERE id = ?1").await;
    assert_eq!(*err.error_code(), ErrorCode::InvalidParameter);
    let err = fails(&e, "DELETE FROM users WHERE id = ?0").await;
    assert_eq!(*err.error_code(), ErrorCode::InvalidParameter);
}

#[tokio::test]
async fn unique_and_not_null_constraints() {
    let e = users().await;
    let err = fails(&e, "INSERT INTO users (email) VALUES ('z'), ('a')").await;
    assert_eq!(*err.error_code(), ErrorCode::UniqueConstraint);
    assert_eq!(ids(&e, "").await.len(), 5, "the whole statement is undone");

    let err = fails(&e, "INSERT INTO users (id, email) VALUES (1, 'z')").await;
    assert_eq!(*err.error_code(), ErrorCode::UniqueConstraint);
    let err = fails(&e, "UPDATE users SET email = 'a' WHERE id = 2").await;
    assert_eq!(*err.error_code(), ErrorCode::UniqueConstraint);
    let err = fails(&e, "UPDATE users SET email = 'same'").await;
    assert_eq!(*err.error_code(), ErrorCode::UniqueConstraint);
    let err = fails(&e, "INSERT INTO users (age) VALUES (1)").await;
    assert_eq!(*err.error_code(), ErrorCode::NotNullConstraint);
    let err = fails(&e, "UPDATE users SET id = NULL WHERE id = 1").await;
    assert_eq!(*err.error_code(), ErrorCode::NotNullConstraint);
    let err = fails(&e, "UPDATE users SET age = 'old' WHERE id = 1").await;
    assert_eq!(*err.error_code(), ErrorCode::InvalidDataType);

    // A freed value can be used again, and NULLs never collide.
    ok(&e, "DELETE FROM users WHERE email = 'a'").await;
    ok(&e, "INSERT INTO users (email) VALUES ('a')").await;
    ok(&e, "CREATE UNIQUE INDEX ages ON users (age)").await;
    ok(&e, "INSERT INTO users (email, age) VALUES ('n', NULL)").await;
}

#[tokio::test]
async fn updates_that_move_keys() {
    let e = users().await;
    // Each new id is still taken by the next row while updating.
    assert_eq!(ok(&e, "UPDATE users SET id = id + 1").await, 5);
    assert_eq!(ids(&e, "ORDER BY id").await, ints(2..=6));
    assert_eq!(ids(&e, "WHERE email = 'a'").await, ints([2]));
    assert!(ids(&e, "WHERE id = 1").await.is_empty());
    // Automatic numbers stay clear of the moved rows.
    ok(&e, "INSERT INTO users (email) VALUES ('f')").await;
    assert_eq!(ids(&e, "WHERE email = 'f'").await, ints([7]));
}

#[tokio::test]
async fn automatic_numbers_are_not_reused() {
    let e = users().await;
    ok(&e, "DELETE FROM users WHERE id = 5").await;
    ok(&e, "INSERT INTO users (email) VALUES ('f')").await;
    assert_eq!(ids(&e, "WHERE email = 'f'").await, ints([6]));
    ok(&e, "INSERT INTO users (id, email) VALUES (100, 'g')").await;
    ok(&e, "INSERT INTO users (id, email) VALUES (NULL, 'h')").await;
    assert_eq!(ids(&e, "WHERE email = 'h'").await, ints([101]));
}

#[tokio::test]
async fn upserts() {
    let e = users().await;
    let sql = "INSERT INTO users (email, age) VALUES (?1, ?2) \
               ON CONFLICT (\"email\") DO UPDATE SET age = ?3 RETURNING *";
    let upsert = async |email: &str| -> User {
        let params = p([email.into(), 1.into(), 2.into()]);
        e.execute_insert(sql, params).await.unwrap()
    };
    assert_eq!(
        upsert("a").await,
        User {
            id: 1,
            email: "a".into(),
            age: Some(2)
        }
    );
    assert_eq!(upsert("new").await.age, Some(1));

    let n = ok(
        &e,
        "INSERT INTO users (email, age) VALUES ('b', 5), ('c', 7) \
         ON CONFLICT (email) DO UPDATE SET age = users.age + excluded.age WHERE users.age IS NOT NULL",
    )
    .await;
    assert_eq!(n, 1);
    assert_eq!(
        vs(&e, "SELECT age AS v FROM users WHERE id = 2").await,
        ints([25])
    );

    let skip = "INSERT INTO users (email) VALUES ('a'), ('x') ON CONFLICT DO NOTHING";
    assert_eq!(ok(&e, skip).await, 1);
    assert_eq!(
        ok(&e, "INSERT OR IGNORE INTO users (email) VALUES ('a')").await,
        0
    );

    // A collision on another key than the target is still an error.
    let sql = "INSERT INTO users (id, email) VALUES (1, 'q') ON CONFLICT (email) DO NOTHING";
    let err = fails(&e, sql).await;
    assert_eq!(*err.error_code(), ErrorCode::UniqueConstraint);
    fails(
        &e,
        "INSERT INTO users (email) VALUES ('q') ON CONFLICT (age) DO NOTHING",
    )
    .await;
}

#[tokio::test]
async fn aggregates_and_groups() {
    let e = users().await;
    let row = maps(
        &e,
        "SELECT COUNT(*) AS \"_count\", COUNT(\"age\") AS n, SUM(\"age\") AS s, AVG(\"age\") AS a, \
         MIN(\"age\") AS lo, MAX(\"email\") AS hi FROM \"users\"",
    )
    .await
    .remove(0);
    assert_eq!(row["_count"], 5.into());
    assert_eq!(row["n"], 4.into());
    assert_eq!(row["s"], 120.into());
    assert_eq!(row["a"], 30.0.into());
    assert_eq!(row["lo"], 10.into());
    assert_eq!(row["hi"], "e".into());

    // No rows: counts are zero and the rest NULL, but there is one group.
    let row = maps(
        &e,
        "SELECT COUNT(*) AS n, SUM(age) AS s FROM users WHERE id > 99",
    )
    .await;
    assert_eq!(row.len(), 1);
    assert_eq!(
        (&row[0]["n"], &row[0]["s"]),
        (&0.into(), &FilterValue::Null)
    );
    let none = "SELECT age AS v FROM users WHERE id > 99 GROUP BY age";
    assert!(vs(&e, none).await.is_empty());

    ok(
        &e,
        "INSERT INTO users (email, age) VALUES ('f', 10), ('g', 10), ('h', 20)",
    )
    .await;
    let rows = maps(
        &e,
        "SELECT \"age\", COUNT(*) AS \"_count\" FROM \"users\" GROUP BY \"age\" \
         HAVING COUNT(*) >= 2 ORDER BY \"_count\" DESC LIMIT 2",
    )
    .await;
    let got: Vec<_> = rows.iter().map(|r| (&r["age"], &r["_count"])).collect();
    assert_eq!(got, [(&10.into(), &3.into()), (&20.into(), &2.into())]);
    let n = e
        .count("SELECT COUNT(DISTINCT age) FROM users", vec![])
        .await;
    assert_eq!(n.unwrap(), 4);
    assert_eq!(
        vs(
            &e,
            "SELECT DISTINCT age AS v FROM users WHERE age < 30 ORDER BY age"
        )
        .await,
        ints([10, 20])
    );
    fails(&e, "DELETE FROM users WHERE COUNT(*) > 1").await;
}

/// The subquery shapes `prax-query` lowers relation filters and relation
/// aggregates to.
#[tokio::test]
async fn correlated_subqueries() {
    let e = users().await;
    ok(
        &e,
        "CREATE TABLE posts (id INTEGER PRIMARY KEY, author_id INTEGER, title TEXT)",
    )
    .await;
    ok(
        &e,
        "INSERT INTO posts (author_id, title) VALUES (1, 'x'), (1, 'y'), (2, 'x'), (NULL, 'z')",
    )
    .await;
    for _ in 0..2 {
        let body = "SELECT 1 FROM posts WHERE posts.author_id = users.id AND";
        let some = format!("WHERE (EXISTS ({body} \"title\" = 'y'))");
        assert_eq!(ids(&e, &some).await, ints([1]));
        let every = format!("WHERE (NOT EXISTS ({body} NOT (\"title\" = 'x'))) ORDER BY id");
        assert_eq!(ids(&e, &every).await, ints(2..=5));
        let sql = "SELECT *, (SELECT COUNT(*) FROM posts WHERE posts.author_id = users.id) AS \"v\" \
                   FROM users ORDER BY id LIMIT 3";
        assert_eq!(vs(&e, sql).await, ints([2, 1, 0]));
        let sql = "WHERE (SELECT COUNT(*) FROM posts WHERE posts.author_id = users.id) > 1";
        assert_eq!(ids(&e, sql).await, ints([1]));
        assert_eq!(
            ids(&e, "WHERE id IN (SELECT author_id FROM posts) ORDER BY id").await,
            ints([1, 2])
        );
        // NOT IN over a set containing NULL is never true.
        assert!(
            ids(&e, "WHERE id NOT IN (SELECT author_id FROM posts)")
                .await
                .is_empty()
        );
        ok(
            &e,
            "CREATE INDEX IF NOT EXISTS posts_author ON posts (author_id)",
        )
        .await;
    }
    assert_eq!(
        vs(&e, "SELECT EXISTS(SELECT 1 FROM users WHERE id = 1) AS v").await,
        [true.into()]
    );
    // A subquery over the table being written, inside a write transaction.
    let sql = "DELETE FROM users WHERE age = (SELECT MAX(u.age) FROM users AS u)";
    assert_eq!(ok(&e, sql).await, 1);
}

#[tokio::test]
async fn composite_keys() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(
        &e,
        "CREATE TABLE tags (post INTEGER, tag TEXT, v INTEGER, PRIMARY KEY (post, tag))",
    )
    .await;
    ok(
        &e,
        "INSERT INTO tags VALUES (1, 'a', 1), (1, 'b', 2), (2, 'a', 3), (10, 'a', 4)",
    )
    .await;
    assert_eq!(
        vs(&e, "SELECT v FROM tags WHERE post = 1").await,
        ints([1, 2])
    );
    assert_eq!(
        vs(&e, "SELECT v FROM tags WHERE tag = 'a' AND post = 10").await,
        ints([4])
    );
    assert_eq!(
        vs(&e, "SELECT v FROM tags WHERE post = 1 AND tag > 'a'").await,
        ints([2])
    );
    assert_eq!(
        vs(&e, "SELECT v FROM tags WHERE post IN (1, 2) AND tag = 'a'").await,
        ints([1, 3])
    );
    fails(&e, "INSERT INTO tags VALUES (1, 'a', 9)").await;
    fails(&e, "INSERT INTO tags (post, v) VALUES (1, 9)").await;
    let sql =
        "INSERT INTO tags VALUES (1, 'a', 9) ON CONFLICT (tag, post) DO UPDATE SET v = excluded.v";
    ok(&e, sql).await;
    assert_eq!(
        vs(&e, "SELECT v FROM tags WHERE post = 1 AND tag = 'a'").await,
        ints([9])
    );
}

#[tokio::test]
async fn decimals_compare_as_numbers() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(
        &e,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v DECIMAL(10, 2))",
    )
    .await;
    e.execute_raw(
        "INSERT INTO t (v) VALUES (?), (?), (?)",
        p(["9.50".into(), "10.25".into(), "-1".into()]),
    )
    .await
    .unwrap();
    for _ in 0..2 {
        let sql = "SELECT v FROM t WHERE v > ? ORDER BY v";
        let rows = e.aggregate_query(sql, p(["9.5".into()])).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["v"], "10.25".into());
        let rows = e
            .aggregate_query(
                "SELECT v FROM t WHERE v IN (?, ?)",
                p(["9.5".into(), "7".into()]),
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        ok(&e, "CREATE INDEX IF NOT EXISTS t_v ON t (v)").await;
    }
    assert_eq!(vs(&e, "SELECT SUM(v) AS v FROM t").await, ["18.75".into()]);
}

#[tokio::test]
async fn schema_changes() {
    let e = users().await;
    fails(&e, "CREATE TABLE users (id INTEGER)").await;
    assert_eq!(
        ok(&e, "CREATE TABLE IF NOT EXISTS users (id INTEGER)").await,
        0
    );

    ok(
        &e,
        "ALTER TABLE users ADD COLUMN v TEXT NOT NULL DEFAULT 'old'",
    )
    .await;
    ok(&e, "INSERT INTO users (email, v) VALUES ('f', 'set')").await;
    let got = vs(&e, "SELECT v FROM users WHERE id >= 5 ORDER BY id").await;
    assert_eq!(got, ["old".into(), "set".into()]);
    fails(&e, "ALTER TABLE users ADD COLUMN w TEXT NOT NULL").await;
    fails(&e, "ALTER TABLE users ADD COLUMN v TEXT").await;

    ok(&e, "INSERT INTO users (email, age) VALUES ('g', 10)").await;
    let err = fails(&e, "CREATE UNIQUE INDEX one_age ON users (age)").await;
    assert_eq!(*err.error_code(), ErrorCode::UniqueConstraint);
    ok(&e, "CREATE INDEX by_age ON users (age)").await;
    fails(&e, "CREATE INDEX by_age ON users (email)").await;
    ok(&e, "DROP INDEX by_age").await;
    ok(&e, "DROP INDEX IF EXISTS by_age").await;
    assert_eq!(ids(&e, "WHERE age = 10 ORDER BY id").await, ints([1, 7]));

    ok(&e, "DROP TABLE users").await;
    ok(&e, "DROP TABLE IF EXISTS users").await;
    assert!(
        fails(&e, "SELECT * FROM users")
            .await
            .to_string()
            .contains("no such table")
    );
    // A new table of the same name starts empty.
    ok(
        &e,
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT UNIQUE)",
    )
    .await;
    ok(&e, "INSERT INTO users (email) VALUES ('a')").await;
    assert_eq!(ids(&e, "").await, ints([1]));
}

#[tokio::test]
async fn ensure_table_adds_columns_and_keeps_declared_ones() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(
        &e,
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT UNIQUE)",
    )
    .await;
    ok(&e, "INSERT INTO users (email) VALUES ('a')").await;
    assert!(e.ensure_table::<User>().await.unwrap());
    let found: User = e.query_one("SELECT * FROM users", vec![]).await.unwrap();
    assert_eq!(found.age, None);
    fails(&e, "INSERT INTO users (email) VALUES ('a')").await;

    let e = RedbEngine::in_memory().await.unwrap();
    ok(
        &e,
        "CREATE TABLE users (id INTEGER, email TEXT PRIMARY KEY)",
    )
    .await;
    assert!(e.ensure_table::<User>().await.is_err());
}

#[tokio::test]
async fn defaults_and_tables_without_a_key() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(
        &e,
        "CREATE TABLE log (v INTEGER DEFAULT 7, at TIMESTAMP DEFAULT CURRENT_TIMESTAMP)",
    )
    .await;
    ok(&e, "INSERT INTO log (v) VALUES (1), (1)").await;
    ok(&e, "INSERT INTO log DEFAULT VALUES").await;
    assert_eq!(vs(&e, "SELECT v FROM log").await, ints([1, 1, 7]));
    let count = e
        .count("SELECT COUNT(*) FROM log WHERE at IS NULL", vec![])
        .await;
    assert_eq!(count.unwrap(), 0);
    ok(&e, "UPDATE log SET v = 2 WHERE v = 1").await;
    assert_eq!(vs(&e, "SELECT v FROM log").await, ints([2, 2, 7]));
}

#[tokio::test]
async fn unsupported_sql_is_rejected() {
    let e = users().await;
    for sql in [
        "SELECT * FROM users JOIN users u ON u.id = users.id",
        "SELECT * FROM users, users",
        "SELECT id FROM users UNION SELECT 1",
        "WITH x AS (SELECT 1) SELECT * FROM users",
        "SELECT * FROM users FOR UPDATE",
        "SELECT ROW_NUMBER() OVER (ORDER BY id) FROM users",
        "CREATE TABLE c (id INTEGER CHECK (id > 0))",
        "REPLACE INTO users (email) VALUES ('a')",
        "CREATE VIEW v AS SELECT * FROM users",
        "BEGIN",
        "UPDATE users SET age = 1 FROM users u",
    ] {
        let err = fails(&e, sql).await;
        let code = err.error_code();
        assert!(
            matches!(code, ErrorCode::SqlSyntax) || err.to_string().contains("not supported"),
            "{sql}: {err}"
        );
    }
    assert_eq!(
        *fails(&e, "SELEKT 1").await.error_code(),
        ErrorCode::SqlSyntax
    );
    fails(&e, "SELECT nope FROM users").await;
    fails(&e, "").await;
    assert_eq!(ids(&e, "").await.len(), 5);
}

/// If the returned row cannot be decoded, the insert must not be kept.
#[tokio::test]
async fn undecodable_insert_is_rolled_back() {
    let e = RedbEngine::in_memory().await.unwrap();
    e.ensure_table::<User>().await.unwrap();
    let sql = "INSERT INTO users (email) VALUES (?) RETURNING *";
    let err = e
        .execute_insert::<User>(sql, p([5.into()]))
        .await
        .unwrap_err();
    assert_eq!(*err.error_code(), ErrorCode::DeserializationError);
    assert!(ids(&e, "").await.is_empty());
}

#[tokio::test]
async fn transactions_commit_and_roll_back() {
    let e = users().await;
    let seen = e
        .transaction(|tx| async move {
            assert!(tx.in_transaction());
            run(&tx, "INSERT INTO users (email) VALUES ('t')").await?;
            tx.count("SELECT COUNT(*) FROM users", vec![]).await
        })
        .await
        .unwrap();
    assert_eq!(seen, 6);
    assert_eq!(ids(&e, "").await.len(), 6);

    let result: QueryResult<()> = e
        .transaction(|tx| async move {
            run(&tx, "DELETE FROM users").await?;
            Err(QueryError::internal("changed my mind"))
        })
        .await;
    assert!(result.unwrap_err().to_string().contains("changed my mind"));
    assert_eq!(ids(&e, "").await.len(), 6);
}

#[tokio::test]
async fn failed_write_aborts_the_transaction() {
    let e = users().await;
    let result = e
        .transaction(|tx| async move {
            // The first row is written before the second one fails.
            let sql = "INSERT INTO users (email) VALUES ('z'), ('a')";
            assert!(run(&tx, sql).await.is_err());
            assert!(run(&tx, "DELETE FROM users").await.is_err());
            Ok(())
        })
        .await;
    assert!(result.unwrap_err().to_string().contains("aborted"));
    assert_eq!(ids(&e, "").await.len(), 5);
}

#[tokio::test]
async fn failed_read_does_not_abort_the_transaction() {
    let e = users().await;
    e.transaction(|tx| async move {
        assert!(run(&tx, "SELECT nope FROM users").await.is_err());
        run(&tx, "DELETE FROM users WHERE id = 1").await
    })
    .await
    .unwrap();
    assert_eq!(ids(&e, "").await.len(), 4);
}

#[tokio::test]
async fn nested_transactions_join_the_outer_one() {
    let e = users().await;
    e.transaction(|tx| async move {
        tx.transaction(|inner| async move { run(&inner, "DELETE FROM users WHERE id = 1").await })
            .await
    })
    .await
    .unwrap();
    assert_eq!(ids(&e, "").await.len(), 4);

    let result = e
        .transaction(|tx| async move {
            let inner: QueryResult<()> = tx
                .transaction(|inner| async move {
                    run(&inner, "DELETE FROM users").await?;
                    Err(QueryError::internal("no"))
                })
                .await;
            assert!(inner.is_err());
            Ok(())
        })
        .await;
    assert!(result.is_err());
    assert_eq!(ids(&e, "").await.len(), 4);
}

/// A cancelled or panicked transaction must release the writer even if an
/// engine clone escaped, and the clone must not work any more.
#[tokio::test]
async fn abandoned_transactions_roll_back() {
    let e = users().await;
    let (send, receive) = tokio::sync::oneshot::channel();
    let cancelled = e.transaction(|tx| async move {
        run(&tx, "DELETE FROM users").await?;
        let _ = send.send(tx);
        std::future::pending::<QueryResult<()>>().await
    });
    let timed_out = tokio::time::timeout(Duration::from_millis(300), cancelled).await;
    assert!(timed_out.is_err());
    let escaped = receive.await.unwrap();
    let err = fails(&escaped, "DELETE FROM users").await;
    assert_eq!(*err.error_code(), ErrorCode::TransactionClosed);

    let task = tokio::spawn({
        let e = e.clone();
        async move {
            e.transaction(|tx| async move {
                run(&tx, "DELETE FROM users").await?;
                if tx.in_transaction() {
                    panic!("boom");
                }
                Ok(())
            })
            .await
        }
    });
    assert!(task.await.unwrap_err().is_panic());
    assert_eq!(ids(&e, "").await.len(), 5);
    assert_eq!(ok(&e, "DELETE FROM users WHERE id = 1").await, 1);
}

#[tokio::test]
async fn reads_see_a_snapshot_and_writers_time_out() {
    let config = RedbConfig::in_memory().write_timeout(Duration::from_millis(100));
    let e = RedbEngine::open(config).await.unwrap();
    e.ensure_table::<User>().await.unwrap();
    e.transaction(|tx| {
        let e = e.clone();
        async move {
            run(&tx, "INSERT INTO users (email) VALUES ('a')").await?;
            assert!(
                ids(&e, "").await.is_empty(),
                "uncommitted data is invisible"
            );
            let err = fails(&e, "INSERT INTO users (email) VALUES ('b')").await;
            assert!(err.is_timeout());
            Ok(())
        }
    })
    .await
    .unwrap();
    assert_eq!(ids(&e, "").await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_writes_all_apply() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(&e, "CREATE TABLE c (id INTEGER PRIMARY KEY, v INTEGER)").await;
    ok(&e, "INSERT INTO c VALUES (1, 0)").await;
    let tasks: Vec<_> = (0..50)
        .map(|_| {
            let e = e.clone();
            tokio::spawn(async move { ok(&e, "UPDATE c SET v = v + 1 WHERE id = 1").await })
        })
        .collect();
    for t in tasks {
        assert_eq!(t.await.unwrap(), 1);
    }
    assert_eq!(vs(&e, "SELECT v FROM c").await, ints([50]));
}

#[tokio::test]
async fn files_persist() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.redb");
    let e = RedbEngine::file(&path).await.unwrap();
    e.ensure_table::<User>().await.unwrap();
    ok(&e, "INSERT INTO users (email) VALUES ('a')").await;
    assert!(RedbEngine::file(&path).await.is_err(), "already open");
    drop(e);
    let e = RedbEngine::file(&path).await.unwrap();
    assert_eq!(ids(&e, "WHERE email = 'a'").await, ints([1]));
}

/// Long `OR` chains and `IN` lists come from batched relation loads.
#[tokio::test]
async fn large_filters() {
    let e = users().await;
    let n = 2_000;
    let ors = Filter::or((0..n).map(|i| Filter::Equals("id".into(), i.into())));
    let (sql, params) = ors.to_sql(0, e.dialect());
    let sql = format!("SELECT * FROM users WHERE {sql}");
    assert_eq!(e.query_many::<User>(&sql, params).await.unwrap().len(), 5);
    let (sql, params) = Filter::in_i64("age", 0..n).to_sql(0, e.dialect());
    let sql = format!("SELECT * FROM users WHERE {sql}");
    assert_eq!(e.query_many::<User>(&sql, params).await.unwrap().len(), 4);
}

/// Expressions and their results, including NULL handling.
#[tokio::test]
async fn expressions() {
    let e = RedbEngine::in_memory().await.unwrap();
    let null = FilterValue::Null;
    let cases: Vec<(&str, FilterValue)> = vec![
        ("1 + 2 * 3", 7.into()),
        ("7 / 2", 3.into()),
        ("7.0 / 2", 3.5.into()),
        ("7 % 4 - 5", (-2).into()),
        ("7.5 - 0.5", 7.0.into()),
        ("2.5 * 2 % 3", 2.0.into()),
        ("-(3)", (-3).into()),
        ("+3", 3.into()),
        ("1 + NULL", null.clone()),
        ("CAST('1.5' AS DECIMAL) * 2 - 1", "2.0".into()),
        ("CAST('7' AS DECIMAL) / 2", "3.5".into()),
        ("CAST('7' AS DECIMAL) % 4", "3".into()),
        ("'a' || 1 || 'b'", "a1b".into()),
        ("'a' || NULL", null.clone()),
        ("1 != 2", true.into()),
        ("1 <> NULL", null.clone()),
        ("NULL IS TRUE", false.into()),
        ("NULL IS NOT TRUE", true.into()),
        ("(1 = 2) IS FALSE", true.into()),
        ("(1 = 2) IS NOT FALSE", false.into()),
        ("NULL AND 1 = 2", false.into()),
        ("NULL OR 1 = 1", true.into()),
        ("NULL AND 1 = 1", null.clone()),
        ("1 IN (2, 3 - 2)", true.into()),
        ("1 NOT IN (2, NULL, 3 - 2)", false.into()),
        ("1 IN (2 - 0, NULL)", null.clone()),
        ("NULL LIKE 'a'", null.clone()),
        ("'a%' LIKE 'a!%' ESCAPE '!'", true.into()),
        ("'abc' NOT LIKE '_b_'", false.into()),
        ("UPPER('aé')", "AÉ".into()),
        ("LENGTH('aé')", 2.into()),
        ("LENGTH(X'0aff00')", 3.into()),
        ("X'0aFF'", FilterValue::Bytes(vec![10, 255])),
        ("ABS(-4)", 4.into()),
        ("ABS(2.5)", 2.5.into()),
        ("COALESCE(NULL, 2, 3)", 2.into()),
        ("COALESCE(NULL, NULL)", null.clone()),
        ("NULLIF(1, 1)", null.clone()),
        ("NULLIF(1, 2)", 1.into()),
        ("LENGTH(gen_random_uuid())", 36.into()),
        ("CAST('12' AS INTEGER)", 12.into()),
        ("CAST(2.9 AS INTEGER)", 2.into()),
        ("CAST(CAST('2.9' AS DECIMAL) AS INTEGER)", 2.into()),
        ("CAST('2.5' AS REAL)", 2.5.into()),
        ("CAST(5 AS TEXT)", "5".into()),
        ("CAST(2.5 AS TEXT)", "2.5".into()),
        ("CAST(TRUE AS TEXT)", "true".into()),
        ("CAST(CAST('1.50' AS DECIMAL) AS TEXT)", "1.50".into()),
        ("CAST(NULL AS INTEGER)", null),
    ];
    for (sql, expected) in cases {
        let got = vs(&e, &format!("SELECT {sql} AS v")).await;
        assert_eq!(got, [expected], "{sql}");
    }
    for sql in [
        "1 / 0",
        "1 % 0",
        "9223372036854775807 + 1",
        "'a' + 1",
        "CAST('x' AS INTEGER)",
        "CAST('x' AS REAL)",
        "NOT 'a'",
        "'a' LIKE 'a' ESCAPE 'xx'",
        "X'0g'",
        "UPPER()",
        "nope(1)",
        "1 & 2",
        "COUNT(*)",
        "1 IN (SELECT 1, 2)",
        "(SELECT 1, 2)",
        "a.b.c",
        "t.x",
    ] {
        fails(&e, &format!("SELECT {sql} AS v")).await;
    }
}

#[tokio::test]
async fn query_variations() {
    let e = users().await;
    let rows = maps(&e, "SELECT u.*, u.id AS n FROM users AS u WHERE u.id = 1").await;
    assert_eq!(rows[0].len(), 4);
    let rows = maps(
        &e,
        "SELECT users.email, age + 1 FROM users WHERE (id) IN (1)",
    )
    .await;
    assert_eq!(rows[0]["email"], "a".into());
    assert_eq!(rows[0]["age + 1"], 11.into());
    assert_eq!(ids(&e, "ORDER BY id LIMIT 1, 2").await, ints([2, 3]));
    assert_eq!(
        ids(&e, "WHERE users.id IN (1, 2) AND id != 1").await,
        ints([2])
    );
    assert_eq!(ids(&e, "WHERE id = 1 + 1 OR id = -1").await, ints([2]));
    assert_eq!(ids(&e, "WHERE id = -(-3)").await, ints([3]));
    assert_eq!(ids(&e, "ORDER BY id LIMIT -1").await.len(), 5);
    assert!(vs(&e, "SELECT 1 AS v WHERE 1 = 2").await.is_empty());
    for sql in [
        "SELECT x.* FROM users",
        "SELECT * FROM main.users",
        "SELECT * FROM (SELECT * FROM users)",
        "SELECT id FROM users ORDER BY 1",
        "SELECT id FROM users LIMIT 'x'",
        "VALUES (1)",
        "SELECT * FROM nope",
    ] {
        fails(&e, sql).await;
    }
    let count = e.count("SELECT email FROM users", vec![]).await;
    assert!(count.is_err());
    let no_returning = "INSERT INTO users (email) VALUES ('z')";
    assert!(
        e.execute_insert::<User>(no_returning, vec![])
            .await
            .is_err()
    );
    assert_eq!(ids(&e, "").await.len(), 5);
}

#[tokio::test]
async fn insert_variations() {
    let e = users().await;
    ok(
        &e,
        "CREATE TABLE copies (id INTEGER PRIMARY KEY, email TEXT)",
    )
    .await;
    let sql = "INSERT INTO copies (email) SELECT email FROM users WHERE id < 3";
    assert_eq!(ok(&e, sql).await, 2);
    // Reading the table being written sees the rows from before.
    let sql = "INSERT INTO copies (email) SELECT email FROM copies";
    assert_eq!(ok(&e, sql).await, 2);
    for sql in [
        "INSERT INTO users (email, age) VALUES ('x')",
        "INSERT INTO users (nope) VALUES (1)",
        "INSERT OR REPLACE INTO users (email) VALUES ('a')",
        "INSERT INTO users (email) VALUES ('a') ON CONFLICT DO UPDATE SET age = 1",
        "UPDATE users SET nope = 1",
        "UPDATE users SET (email, age) = ('a', 1)",
        "INSERT INTO nope VALUES (1)",
        "DELETE FROM nope",
    ] {
        fails(&e, sql).await;
    }
}

/// What each declared type accepts and stores.
#[tokio::test]
async fn declared_types_convert() {
    let e = RedbEngine::in_memory().await.unwrap();
    let json = serde_json::json!({"a": [1]});
    let cases: Vec<(&str, FilterValue, Option<FilterValue>)> = vec![
        ("BOOLEAN", true.into(), Some(true.into())),
        ("BOOLEAN", 1.into(), Some(true.into())),
        ("BOOLEAN", "x".into(), None),
        ("BIGINT", true.into(), Some(1.into())),
        ("BIGINT", 2.0.into(), Some(2.into())),
        ("BIGINT", 2.5.into(), None),
        ("BIGSERIAL", 2.into(), Some(2.into())),
        ("DOUBLE PRECISION", 2.into(), Some(2.0.into())),
        ("DECIMAL", 2.5.into(), Some("2.5".into())),
        ("DECIMAL", "x".into(), None),
        (
            "TIMESTAMPTZ",
            "2026-01-01T00:00:00Z".into(),
            Some("2026-01-01T00:00:00Z".into()),
        ),
        (
            "BLOB",
            FilterValue::Bytes(vec![0, 1]),
            Some(FilterValue::Bytes(vec![0, 1])),
        ),
        ("BLOB", "a".into(), Some(FilterValue::Bytes(vec![97]))),
        (
            "JSONB",
            FilterValue::Json(json.clone()),
            Some(FilterValue::Json(json.clone())),
        ),
        (
            "JSONB",
            json.to_string().into(),
            Some(FilterValue::Json(json.clone())),
        ),
        ("JSONB", "{".into(), None),
        ("JSONB", 1.into(), Some(FilterValue::Json(1.into()))),
        (
            "TEXT",
            FilterValue::Json(json.clone()),
            Some(json.to_string().into()),
        ),
        ("geometry", "anything".into(), Some("anything".into())),
        ("INTEGER", FilterValue::Null, Some(FilterValue::Null)),
    ];
    for (i, (ty, input, expected)) in cases.into_iter().enumerate() {
        ok(&e, &format!("CREATE TABLE t{i} (v {ty})")).await;
        let what = format!("{ty} <- {input:?}");
        let result = e
            .execute_raw(&format!("INSERT INTO t{i} VALUES (?)"), p([input]))
            .await;
        assert_eq!(result.is_ok(), expected.is_some(), "{what}");
        let stored = vs(&e, &format!("SELECT v FROM t{i}")).await;
        assert_eq!(stored, expected.into_iter().collect::<Vec<_>>(), "{what}");
    }
}

#[tokio::test]
async fn ddl_variations() {
    let e = users().await;
    ok(
        &e,
        "CREATE TABLE posts (
            id INTEGER PRIMARY KEY,
            author INTEGER NULL REFERENCES users (id),
            slug TEXT,
            CONSTRAINT one_slug UNIQUE (author, slug),
            FOREIGN KEY (author) REFERENCES users (id)
        )",
    )
    .await;
    ok(
        &e,
        "INSERT INTO posts (author, slug) VALUES (1, 'a'), (2, 'a'), (NULL, 'a'), (NULL, 'a')",
    )
    .await;
    let err = fails(&e, "INSERT INTO posts (author, slug) VALUES (1, 'a')").await;
    assert_eq!(*err.error_code(), ErrorCode::UniqueConstraint);
    // Index names are unique across tables.
    fails(&e, "CREATE INDEX one_slug ON users (age)").await;

    ok(&e, "ALTER TABLE IF EXISTS nope ADD COLUMN x INTEGER").await;
    for sql in [
        "ALTER TABLE nope ADD COLUMN x INTEGER",
        "ALTER TABLE users ADD COLUMN x INTEGER UNIQUE",
        "ALTER TABLE users DROP COLUMN age",
        "DROP TABLE nope",
        "DROP INDEX nope",
        "DROP VIEW nope",
        "CREATE TABLE a (x INTEGER, X TEXT)",
        "CREATE TABLE a (x INTEGER PRIMARY KEY, PRIMARY KEY (x))",
        "CREATE TABLE a (x INTEGER DEFAULT 'text')",
        "CREATE TABLE a (x INTEGER, y INTEGER GENERATED ALWAYS AS (x + 1) STORED)",
        "CREATE TABLE a (x INTEGER, CHECK (x > 0))",
        "CREATE TABLE a AS SELECT * FROM users",
        "CREATE INDEX i ON users (LOWER(email))",
        "CREATE INDEX i ON users (email) WHERE age > 1",
        "CREATE INDEX i ON users (nope)",
    ] {
        fails(&e, sql).await;
    }
    fails(&e, "SELECT * FROM a").await;
}

#[tokio::test]
async fn configuration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.redb");
    let config = RedbConfig::file(&path).cache_size(1 << 20).durable(false);
    let e = RedbEngine::open(config).await.unwrap();
    e.ensure_table::<User>().await.unwrap();
    ok(&e, "INSERT INTO users (email) VALUES ('a')").await;
    assert_eq!(ids(&e, "").await.len(), 1);
    assert!(format!("{e:?}").contains("in_transaction: false"));
    drop(e);

    // A database shared with tables that are not Prax's.
    let database = prax_redb::redb::Database::create(dir.path().join("d.redb")).unwrap();
    let e = RedbEngine::from_database(database);
    let own: prax_redb::redb::TableDefinition<&str, u64> =
        prax_redb::redb::TableDefinition::new("users");
    let txn = e.database().begin_write().unwrap();
    txn.open_table(own).unwrap().insert("k", 1).unwrap();
    txn.commit().unwrap();
    assert!(e.ensure_table::<User>().await.unwrap());
}

/// Whatever access path is chosen, a query must return what a full scan of
/// an identical table without keys or indexes returns.
#[tokio::test]
async fn indexed_and_full_scans_agree() {
    // A small fixed-seed generator keeps failures reproducible.
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut pick = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    let e = RedbEngine::in_memory().await.unwrap();
    ok(
        &e,
        "CREATE TABLE plain (id INTEGER, a INTEGER, b TEXT, c REAL)",
    )
    .await;
    ok(
        &e,
        "CREATE TABLE keyed (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, c REAL)",
    )
    .await;
    ok(&e, "CREATE INDEX keyed_ab ON keyed (a, b)").await;
    ok(&e, "CREATE INDEX keyed_c ON keyed (c)").await;

    let literal = |column: &str, n: u64| match (column, n) {
        (_, 0) => "NULL".to_string(),
        ("b", n) => format!("'{}'", ["", "x", "xy", "y", "z"][n as usize % 5]),
        ("c", n) => format!("{}.5", n as i64 - 4),
        ("id", n) => (n * 5).to_string(),
        (_, n) => (n as i64 - 4).to_string(),
    };
    for id in 1..=60 {
        let (a, b, c) = (
            literal("a", pick(8)),
            literal("b", pick(6)),
            literal("c", pick(8)),
        );
        for t in ["plain", "keyed"] {
            ok(&e, &format!("INSERT INTO {t} VALUES ({id}, {a}, {b}, {c})")).await;
        }
    }

    for round in 0..1_500 {
        let mut filter = String::new();
        for i in 0..=pick(3) {
            if i > 0 {
                filter += [" AND ", " AND ", " AND ", " OR "][pick(4) as usize];
            }
            let column = ["id", "a", "b", "c"][pick(4) as usize];
            let (x, y) = (literal(column, pick(9)), literal(column, pick(9)));
            filter += &match pick(9) {
                0 | 1 => format!("{column} = {x}"),
                2 => format!("{column} IN ({x}, {y})"),
                3 => format!("{column} BETWEEN {x} AND {y}"),
                4 => format!("{column} IS NULL"),
                5 => format!("{x} < {column}"),
                6 => format!("{column} NOT IN ({x}, {y})"),
                n => format!("{column} {} {x}", ["<=", ">="][n as usize % 2]),
            };
        }
        // Change some rows now and then, so stale index entries would show.
        if round % 25 == 0 {
            let (id, a, b) = (pick(60), literal("a", pick(8)), literal("b", pick(6)));
            for t in ["plain", "keyed"] {
                ok(
                    &e,
                    &format!("UPDATE {t} SET a = {a}, b = {b} WHERE id = {id}"),
                )
                .await;
            }
        }
        let direction = ["ASC", "DESC"][pick(2) as usize];
        let limit = ["", " LIMIT 3", " LIMIT 4 OFFSET 2"][pick(3) as usize];
        let rest = format!("WHERE {filter} ORDER BY id {direction}{limit}");
        let expected = vs(&e, &format!("SELECT id AS v FROM plain {rest}")).await;
        let got = vs(&e, &format!("SELECT id AS v FROM keyed {rest}")).await;
        assert_eq!(got, expected, "{rest}");
    }
}

// -- Regression tests for defects found in review ---------------------------

/// Comparisons convert to the declared type, with and without an index.
#[tokio::test]
async fn comparisons_convert_mismatched_types() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(&e, "CREATE TABLE t (id INTEGER PRIMARY KEY, i INTEGER, r REAL, d DECIMAL, t TEXT, b BLOB, j JSON)").await;
    let json = serde_json::json!({"b": 1, "a": [0.1]});
    let values = p([
        50.into(),
        0.5.into(),
        "1.5".into(),
        "1.5".into(),
        "blob".into(),
        FilterValue::Json(json.clone()),
    ]);
    e.execute_raw("INSERT INTO t VALUES (3, ?, ?, ?, ?, ?, ?)", values)
        .await
        .unwrap();
    let cases: Vec<(&str, FilterValue, u64)> = vec![
        ("i = ?", "50".into(), 1),
        ("i = ?", "50.0".into(), 1),
        ("i < ?", "5".into(), 0),
        ("i > ?", "5".into(), 1),
        ("i = ?", "x".into(), 0),
        ("id IN (?)", "3".into(), 1),
        ("id > ?", "2".into(), 1),
        ("r = ?", "0.5".into(), 1),
        ("r < ?", "0.1".into(), 0),
        ("d = ?", "1.50".into(), 1),
        ("d IN (?, 7)", "1.50".into(), 1),
        ("d + 0 IN (?)", "1.50".into(), 1),
        ("COALESCE(d, 0) = ?", "1.50".into(), 1),
        ("t = CAST(? AS DECIMAL)", "1.50".into(), 1),
        ("CAST(? AS DECIMAL) >= t", "1.50".into(), 1),
        ("t = ?", 1.5.into(), 1),
        ("t = ?", 2.into(), 0),
        ("b = ?", "blob".into(), 1),
        ("j = ?", json.to_string().into(), 1),
        ("j = ?", "{\"a\": [0.1], \"b\": 1}".into(), 1),
        ("NULLIF(i, ?) IS NULL", "50".into(), 1),
        ("i IN (SELECT ?)", "50".into(), 1),
    ];
    for pass in 0..2 {
        for (filter, value, expected) in &cases {
            let sql = format!("SELECT COUNT(*) FROM t WHERE {filter}");
            let n = e.count(&sql, vec![value.clone()]).await.unwrap();
            assert_eq!(n, *expected, "{filter} with {value:?} (pass {pass})");
        }
        for c in ["i", "r", "d", "t", "b", "j"] {
            ok(&e, &format!("CREATE INDEX IF NOT EXISTS t_{c} ON t ({c})")).await;
        }
    }
    let sql = "SELECT COUNT(*) AS v FROM t GROUP BY i HAVING SUM(d) IN ('1.5') AND SUM(d) = '1.5'";
    assert_eq!(vs(&e, sql).await, ints([1]));
}

#[tokio::test]
async fn long_and_deep_statements_do_not_overflow_the_stack() {
    let e = users().await;
    let sum = |n: usize| format!("SELECT {} AS v", vec!["1"; n].join(" + "));
    assert_eq!(vs(&e, &sum(900)).await, ints([900]));
    let err = fails(&e, &sum(5_000)).await;
    assert!(err.to_string().contains("nested too deeply"), "{err}");
    fails(
        &e,
        &format!("SELECT {}1 = 1{}", "NOT (".repeat(30), ")".repeat(30)),
    )
    .await;
    fails(
        &e,
        &format!("SELECT {}1{}", "(".repeat(5_000), ")".repeat(5_000)),
    )
    .await;
    ok(
        &e,
        &format!(
            "DELETE FROM users WHERE {}",
            vec!["id = 99"; 60_000].join(" OR ")
        ),
    )
    .await;
    fails(
        &e,
        &format!(
            "DELETE FROM users WHERE {}",
            vec!["id = 99"; 200_000].join(" OR ")
        ),
    )
    .await;
    // As deep as is accepted, with the fewest tokens per level.
    for (first, rest, times) in [
        ("1", " OR 1", 199_000),
        ("1", " AND 1", 199_000),
        ("1", " = 1", 199_000),
        ("1", " IS NULL", 199_000),
        ("1", " IS 1", 199_000),
        ("1", " IS NOT 1", 149_000),
        ("1", " - 1", 44_000),
        ("", "NOT ", 49_000),
        ("", "- ", 49_000),
    ] {
        let sql = format!(
            "SELECT COUNT(*) FROM users WHERE {first}{}",
            rest.repeat(times)
        );
        let sql = if first.is_empty() { sql + "1" } else { sql };
        if matches!(rest, " OR 1" | " AND 1") {
            assert_eq!(e.count(&sql, vec![]).await.unwrap(), 5);
        } else {
            fails(&e, &sql).await;
        }
    }
    // Around the size that gets a larger stack.
    for (first, rest) in [
        ("1", " = 1"),
        ("1", " OR 1"),
        ("1", " IS NULL"),
        ("1", " + 1"),
    ] {
        for n in [5, 12, 30, 50, 57] {
            ok(
                &e,
                &format!("UPDATE users SET age = age WHERE {first}{}", rest.repeat(n)),
            )
            .await;
        }
    }
    let deep = format!(
        "CREATE TABLE d (v INTEGER DEFAULT ({}))",
        vec!["1"; 200].join(" + ")
    );
    fails(&e, &deep).await;
    assert_eq!(ids(&e, "").await.len(), 5);
}

/// `CASE`, and comparisons that take `NULL` for a value.
#[tokio::test]
async fn case_and_null_safe_comparisons() {
    let e = users().await;
    for (sql, expected) in [
        ("1 IS NOT 1", 0),
        ("1 IS NOT 2", 1),
        ("1 IS NOT DISTINCT FROM 1", 1),
        ("1 IS DISTINCT FROM NULL", 1),
        ("NULL IS NOT (1 - 1)", 1),
        ("(1 + 1) IS 2", 1),
        ("'1' IS NOT '1' OR 2 IS 2", 1),
    ] {
        let case = format!("SELECT CASE WHEN {sql} THEN 1 ELSE 0 END AS v");
        assert_eq!(vs(&e, &case).await, ints([expected]), "{sql}");
    }
    let nulls = "SELECT CASE WHEN CAST(NULL AS INTEGER) IS NOT CAST(NULL AS INTEGER) \
                 THEN 1 ELSE 0 END AS v";
    assert_eq!(vs(&e, nulls).await, ints([0]));
    for (case, expected) in [
        ("CASE WHEN NULL THEN 1 WHEN 2 > 1 THEN 2 ELSE 3 END", 2),
        ("CASE 3 WHEN 1 THEN 10 WHEN 3 THEN 30 END", 30),
        ("COALESCE(CASE WHEN 1 = 2 THEN 1 END, 7)", 7),
        ("CASE NULL WHEN NULL THEN 1 ELSE 2 END", 2),
        ("CASE '2' WHEN 1 THEN 1 WHEN '2' THEN 2 END", 2),
    ] {
        let sql = format!("SELECT {case} AS v");
        assert_eq!(vs(&e, &sql).await, ints([expected]), "{case}");
    }
    // The operand is evaluated once, however many conditions there are.
    let nested = (0..16).fold("1".to_string(), |inner, _| {
        format!("CASE {inner} WHEN 7 THEN 0 WHEN 8 THEN 0 WHEN 1 THEN 1 END")
    });
    assert_eq!(vs(&e, &format!("SELECT {nested} AS v")).await, ints([1]));
    let update = "UPDATE users SET age = CASE WHEN age IS NOT 5 THEN 5 ELSE age + 1 END \
                  WHERE id = 1";
    ok(&e, update).await;
    ok(&e, update).await;
    assert_eq!(
        vs(&e, "SELECT age AS v FROM users WHERE id = 1").await,
        ints([6])
    );
}

/// Run per row, these would take minutes.
#[tokio::test]
async fn expensive_shapes_stay_fast() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(
        &e,
        "CREATE TABLE n (a INTEGER, b INTEGER, PRIMARY KEY (a, b))",
    )
    .await;
    let rows: Vec<_> = (0..5_000).map(|i| format!("({i}, {i})")).collect();
    ok(&e, &format!("INSERT INTO n VALUES {}", rows.join(", "))).await;
    let start = std::time::Instant::now();
    for (filter, expected) in [
        ("a IN (SELECT b FROM n)", 5_000),
        ("a = (SELECT MAX(b) FROM n)", 1),
        ("a NOT IN (SELECT b FROM n WHERE b > 9)", 10),
    ] {
        let n = e
            .count(&format!("SELECT COUNT(*) FROM n WHERE {filter}"), vec![])
            .await;
        assert_eq!(n.unwrap(), expected, "{filter}");
    }
    let list = (0..3_000)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("SELECT COUNT(*) FROM n WHERE a IN ({list}) AND b IN ({list}) AND b > 1");
    assert_eq!(e.count(&sql, vec![]).await.unwrap(), 2_998);
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "{:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn clauses_are_never_ignored() {
    let e = users().await;
    for sql in [
        "SELECT age, COUNT(*) FROM users GROUP BY 1",
        "SELECT * FROM users TABLESAMPLE BERNOULLI (1)",
        "SELECT * FROM users WITH (NOLOCK)",
        "SELECT * FROM users INDEXED BY nope",
        "SELECT * FROM users SORT BY id DESC",
        "SELECT * FROM users CLUSTER BY id",
        "SELECT SUM(age) IGNORE NULLS FROM users",
        "SELECT COUNT(DISTINCT *) FROM users",
        "CREATE TABLE u (a INTEGER, UNIQUE NULLS NOT DISTINCT (a))",
        "CREATE UNIQUE INDEX u ON users (age) NULLS NOT DISTINCT",
        "INSERT INTO users (email) VALUES ('x'), ('y') LIMIT 1",
        "CREATE TABLE inh (a INTEGER) INHERITS (users)",
        "INSERT OR IGNORE INTO users (email) VALUES ('a') ON CONFLICT (email) DO UPDATE SET age = 1",
        "CREATE TABLE two (a INTEGER PRIMARY KEY, b INTEGER PRIMARY KEY)",
        "CREATE TABLE par (a INTEGER, v TEXT DEFAULT ?1)",
    ] {
        fails(&e, sql).await;
    }
    assert_eq!(ids(&e, "").await.len(), 5);
}

#[tokio::test]
async fn small_sqlite_differences() {
    let e = users().await;
    assert_eq!(
        ids(&e, "WHERE age NOT IN () ORDER BY id").await,
        ints(1..=5)
    );
    assert!(ids(&e, "WHERE age IN ()").await.is_empty());
    let min = vs(&e, "SELECT -9223372036854775808 AS v").await;
    assert_eq!(min, ints([i64::MIN]));
    let rows = maps(&e, "SELECT MAX(age) AS m, email FROM users").await;
    assert_eq!(rows[0]["email"], "e".into());
    ok(&e, "CREATE TABLE f (v REAL)").await;
    ok(&e, "CREATE INDEX f_v ON f (v)").await;
    ok(&e, "INSERT INTO f VALUES (1152921504606846976)").await;
    let sql = "SELECT COUNT(*) AS v FROM f WHERE v = 1152921504606846976";
    assert_eq!(vs(&e, sql).await, ints([1]));
}

/// Prax emits column names without quotes in several places.
#[tokio::test]
async fn keyword_names_work_unquoted() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(
        &e,
        "CREATE TABLE lateral (id INTEGER PRIMARY KEY, interval INTEGER, trim TEXT, top TEXT)",
    )
    .await;
    ok(
        &e,
        "INSERT INTO lateral (interval, trim, top) VALUES (5, 'a', 'b')",
    )
    .await;
    ok(
        &e,
        "UPDATE lateral SET interval = interval + 1 WHERE interval = 5",
    )
    .await;
    let rows = maps(
        &e,
        "SELECT top, id, interval, trim FROM lateral ORDER BY interval ASC",
    )
    .await;
    assert_eq!(
        (&rows[0]["interval"], &rows[0]["top"]),
        (&6.into(), &"b".into())
    );
    let sql = "SELECT COUNT(DISTINCT interval) AS v FROM lateral GROUP BY interval";
    assert_eq!(vs(&e, sql).await, ints([1]));
    ok(&e, "DELETE FROM lateral").await;
}

/// A nested transaction that is cancelled or panics takes the outer one
/// with it, also if the outer closure carries on.
#[tokio::test]
async fn incomplete_nested_transactions_abort() {
    let e = users().await;
    let result = e
        .transaction(|tx| async move {
            let inner = tx.transaction(|inner| async move {
                run(&inner, "DELETE FROM users").await?;
                std::future::pending::<QueryResult<()>>().await
            });
            assert!(
                tokio::time::timeout(Duration::from_millis(200), inner)
                    .await
                    .is_err()
            );
            Ok(())
        })
        .await;
    assert!(result.unwrap_err().to_string().contains("aborted"));
    assert_eq!(ids(&e, "").await.len(), 5);
}

/// Cancelling during a statement rolls back once it ends, even if an engine
/// clone escaped.
#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_running_statement_releases_the_writer() {
    let e = users().await;
    let (send, receive) = tokio::sync::oneshot::channel();
    let rows: Vec<_> = (0..30_000).map(|i| format!("('n{i}')")).collect();
    let sql = format!("INSERT INTO users (email) VALUES {}", rows.join(", "));
    let transaction = e.transaction(|tx| async move {
        let _ = send.send(tx.clone());
        run(&tx, &sql).await
    });
    let cancelled = tokio::time::timeout(Duration::from_millis(50), transaction).await;
    assert!(
        cancelled.is_err(),
        "the insert finished too quickly to be cancelled"
    );
    let escaped = receive.await.unwrap();
    assert_eq!(ok(&e, "DELETE FROM users WHERE id = 1").await, 1);
    let err = fails(&escaped, "DELETE FROM users").await;
    assert_eq!(*err.error_code(), ErrorCode::TransactionClosed);
    assert_eq!(ids(&e, "").await.len(), 4);
}

/// Index entries must be found again from the stored row.
#[tokio::test]
async fn json_index_entries_do_not_go_stale() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(&e, "CREATE TABLE j (id INTEGER PRIMARY KEY, d JSON UNIQUE)").await;
    let docs: Vec<_> = (2..500)
        .map(|i| FilterValue::Json(serde_json::json!({"x": f64::from(i).sqrt(), "a": i})))
        .collect();
    for d in &docs {
        e.execute_raw("INSERT INTO j (d) VALUES (?)", vec![d.clone()])
            .await
            .unwrap();
    }
    ok(&e, "DELETE FROM j").await;
    for d in &docs {
        let n = e
            .count("SELECT COUNT(*) FROM j WHERE d = ?", vec![d.clone()])
            .await;
        assert_eq!(n.unwrap(), 0);
    }
    let doc = |f: f64| vec![FilterValue::Json(serde_json::json!({"a": f}))];
    e.execute_raw("INSERT INTO j (d) VALUES (?)", doc(0.0))
        .await
        .unwrap();
    e.execute_raw("UPDATE j SET d = ?", doc(-0.0))
        .await
        .unwrap();
    ok(&e, "DELETE FROM j").await;
    for f in [0.0, -0.0] {
        let n = e.count("SELECT COUNT(*) FROM j WHERE d = ?", doc(f)).await;
        assert_eq!(n.unwrap(), 0);
    }
}

#[tokio::test]
async fn unnamed_unique_constraints_never_collide() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(&e, "CREATE TABLE a (b_c INTEGER UNIQUE)").await;
    ok(&e, "CREATE TABLE a_b (c INTEGER UNIQUE)").await;
    ok(
        &e,
        "CREATE TABLE dup (id INTEGER PRIMARY KEY UNIQUE, email TEXT UNIQUE, UNIQUE (email))",
    )
    .await;
    for (table, column) in [("a", "b_c"), ("a_b", "c"), ("dup", "email")] {
        ok(
            &e,
            &format!("INSERT INTO {table} ({column}) VALUES (1)")
                .replace("(1)", if column == "email" { "('1')" } else { "(1)" }),
        )
        .await;
        fails(
            &e,
            &format!("INSERT INTO {table} ({column}) SELECT {column} FROM {table}"),
        )
        .await;
    }
}

#[tokio::test]
async fn defaults_are_stored_exactly() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(&e, r"CREATE TABLE d (id INTEGER PRIMARY KEY, a TEXT DEFAULT 'a''''b', b TEXT DEFAULT '\''', c INTEGER DEFAULT -3, d TEXT DEFAULT (UPPER('x')))").await;
    ok(&e, "INSERT INTO d (id) VALUES (1)").await;
    let row = maps(&e, "SELECT * FROM d").await.remove(0);
    assert_eq!(row["a"], "a''b".into());
    assert_eq!(row["b"], "\\'".into());
    assert_eq!(row["c"], (-3).into());
    assert_eq!(row["d"], "X".into());
}

#[tokio::test]
async fn numbering_skips_integral_floats() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(&e, "CREATE TABLE k (id PRIMARY KEY, v TEXT)").await;
    ok(&e, "INSERT INTO k (id) VALUES (2.0)").await;
    for _ in 0..3 {
        ok(&e, "INSERT INTO k (v) VALUES ('x')").await;
    }
    assert_eq!(
        vs(&e, "SELECT id AS v FROM k WHERE v = 'x'").await,
        ints([3, 4, 5])
    );
}

#[tokio::test]
async fn function_results_have_the_type_they_compare_as() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(
        &e,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, d DECIMAL, s TEXT)",
    )
    .await;
    ok(&e, "INSERT INTO t VALUES (1, '5', '-5'), (2, NULL, NULL)").await;
    for (filter, values, expected) in [
        ("COALESCE(d, '0') < ?", vec!["9"], vec![1, 2]),
        ("IFNULL(d, ?) IN (?, ?)", vec!["0", "0.0", "5"], vec![1, 2]),
        ("COALESCE(d, '0') = (SELECT '0')", vec![], vec![2]),
        ("COALESCE(d, ?) = ?", vec!["0", "0"], vec![2]),
        ("COALESCE(s, 0) = 0", vec![], vec![2]),
        ("ABS(CAST(s AS DECIMAL)) = ?", vec!["5"], vec![1]),
        ("d = (SELECT MAX(COALESCE(d, '0')) FROM t)", vec![], vec![1]),
        ("d + 0 BETWEEN ? AND ?", vec!["5.0", "10"], vec![1]),
        ("NOT (d + 0 BETWEEN ? AND NULL)", vec!["6"], vec![1]),
        ("d + 0 BETWEEN ? AND NULL", vec!["5"], vec![]),
    ] {
        let sql = format!("SELECT id AS v FROM t WHERE {filter} ORDER BY id");
        let rows = e
            .aggregate_query(&sql, p(values.iter().map(|v| (*v).into())))
            .await
            .unwrap();
        let found: Vec<_> = rows.iter().map(|r| r["v"].clone()).collect();
        assert_eq!(found, ints(expected), "{filter}");
    }
    // Text is not a number in arithmetic either.
    fails(&e, "SELECT id FROM t WHERE ABS(s) = 5").await;
    let sql = "SELECT COUNT(*) AS v FROM t WHERE d IS NULL HAVING COALESCE(SUM(d), '0') = '0'";
    assert_eq!(vs(&e, sql).await, ints([1]));
    e.execute_raw("UPDATE t SET id = 1000 WHERE id = 1", vec![])
        .await
        .unwrap();
    assert!(ids_of(&e, "1_000").await.is_empty());
    assert_eq!(ids_of(&e, "1000").await, ints([1000]));
}

async fn ids_of(e: &RedbEngine, id: &str) -> Vec<FilterValue> {
    let rows = e
        .aggregate_query("SELECT id FROM t WHERE id = ?", vec![id.into()])
        .await;
    rows.unwrap().iter().map(|r| r["id"].clone()).collect()
}

#[tokio::test]
async fn nesting_that_commas_or_keywords_hide() {
    let e = users().await;
    for n in 1..50 {
        let nest = |a: &str, b: &str| format!("SELECT {}1{} AS v", a.repeat(n), b.repeat(n));
        for (a, b) in [
            ("COALESCE(NULL, ", ")"),
            ("1 IN (2, ", ")"),
            ("COALESCE(NULL, NOT ", ")"),
            ("(SELECT ", ")"),
            ("(1, ", ")"),
        ] {
            let _ = run(&e, &nest(a, b)).await;
        }
        for (prefix, statement) in [
            ("EXPLAIN ", "SELECT 1"),
            ("PREPARE a AS ", "SELECT 1"),
            ("INSERT INTO users ", "SELECT 1"),
            ("CREATE TABLE a AS ", "SELECT 1"),
            (
                "CREATE TRIGGER a BEFORE INSERT ON a BEGIN ",
                "SELECT 1; END",
            ),
            ("SELECT CASE WHEN 1 THEN ", "1"),
            ("WITH a AS (SELECT 1) ", "SELECT 1"),
            ("CREATE VIEW a AS ", "SELECT 1"),
        ] {
            let _ = run(&e, &format!("{}{statement}", prefix.repeat(n))).await;
        }
    }
    for (prefix, unit, suffix) in [
        ("SELECT 1; ", "EXPLAIN ", "SELECT 1"),
        ("SELECT 1; ", "WHILE 1 ", ""),
        (
            "CREATE TRIGGER a BEFORE INSERT ON a BEGIN ",
            "EXPLAIN ",
            "SELECT 1; END",
        ),
        ("CREATE PROCEDURE a AS BEGIN ", "EXPLAIN ", "SELECT 1; END"),
        ("CREATE TABLE a AS ", "EXPLAIN ", "SELECT 1"),
        ("WITH a AS (", "EXPLAIN ", "SELECT 1) SELECT 1"),
        ("INSERT INTO users ", "EXPLAIN ", "SELECT 1"),
    ] {
        for n in [20, 45, 100, 5_000] {
            fails(&e, &format!("{prefix}{}{suffix}", unit.repeat(n))).await;
        }
    }
    assert_eq!(vs(&e, ";; SELECT 1 AS v ; ;").await, ints([1]));
    for n in [1_000, 39_000, 100_000] {
        fails(
            &e,
            &format!("SELECT 1, 2{}", " UNION SELECT 1, 2".repeat(n)),
        )
        .await;
    }
    let start = std::time::Instant::now();
    let chain = format!("SELECT 1{} AS v", " BETWEEN 0 AND 1".repeat(900));
    assert_eq!(vs(&e, &chain).await.len(), 1);
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn constant_sort_and_group_keys_are_rejected() {
    let e = users().await;
    for key in ["1", "(1)", "+1", "-1", "'x'", "((+1))"] {
        fails(
            &e,
            &format!("SELECT age, COUNT(*) FROM users GROUP BY {key}"),
        )
        .await;
        fails(&e, &format!("SELECT id FROM users ORDER BY {key} DESC")).await;
    }
    let sql = "SELECT 1 AS v FROM users ORDER BY v";
    assert_eq!(vs(&e, sql).await, ints([1; 5]));
    fails(&e, "CREATE TABLE u (a INTEGER UNIQUE NULLS NOT DISTINCT)").await;
}

#[tokio::test]
async fn json_too_deep_to_read_back_is_rejected() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(&e, "CREATE TABLE j (id INTEGER PRIMARY KEY, d JSON)").await;
    let nested = |n: usize| {
        let deep = (0..n).fold(serde_json::json!(1), |j, _| serde_json::json!([j]));
        vec![FilterValue::Json(deep)]
    };
    let sql = "INSERT INTO j (d) VALUES (?)";
    e.execute_raw(sql, nested(127)).await.unwrap();
    let err = e.execute_raw(sql, nested(128)).await.unwrap_err();
    assert!(err.to_string().contains("nested"), "{err}");
    let object = serde_json::json!({"doc": nested(127)[0].to_json_value()});
    assert!(
        e.execute_raw(sql, vec![FilterValue::Json(object)])
            .await
            .is_err()
    );
    assert_eq!(vs(&e, "SELECT id AS v FROM j").await, ints([1]));
    assert_eq!(ok(&e, "DELETE FROM j").await, 1);
}

/// The lock can be handed to a waiting statement that is then dropped.
#[tokio::test(flavor = "multi_thread")]
async fn dropping_a_waiting_statement_releases_the_writer() {
    let e = RedbEngine::open(RedbConfig::in_memory().write_timeout(Duration::from_secs(2)))
        .await
        .unwrap();
    ok(&e, "CREATE TABLE n (v INTEGER)").await;
    let sql = format!("INSERT INTO n VALUES (0){}", ", (1)".repeat(30_000));
    let (send, receive) = tokio::sync::oneshot::channel();
    let mut transaction = Box::pin(e.transaction(|tx| async move {
        let _ = send.send(tx.clone());
        run(&tx, &sql).await
    }));
    let polled = tokio::time::timeout(Duration::from_millis(20), &mut transaction).await;
    assert!(
        polled.is_err(),
        "the insert finished too quickly to be cancelled"
    );
    let escaped = receive.await.unwrap();
    let mut waiting = Box::pin(run(&escaped, "DELETE FROM n"));
    assert!(
        tokio::time::timeout(Duration::ZERO, &mut waiting)
            .await
            .is_err()
    );
    drop(transaction);
    tokio::time::sleep(Duration::from_secs(3)).await;
    drop(waiting);
    assert_eq!(ok(&e, "INSERT INTO n VALUES (1)").await, 1);
    drop(escaped);
}

#[tokio::test]
async fn a_nested_transaction_left_running_aborts_the_outer_one() {
    let e = users().await;
    let (send, receive) = tokio::sync::oneshot::channel::<()>();
    let result = e
        .transaction(|tx| async move {
            tokio::spawn(async move {
                tx.transaction(|inner| async move {
                    run(&inner, "DELETE FROM users WHERE id = 1").await?;
                    let _ = send.send(());
                    std::future::pending::<QueryResult<()>>().await
                })
                .await
            });
            receive.await.unwrap();
            Ok(())
        })
        .await;
    assert!(result.unwrap_err().to_string().contains("aborted"));
    assert_eq!(ids(&e, "").await.len(), 5);
}

/// Also writes that are rejected before they run.
#[tokio::test]
async fn every_failed_write_aborts_the_transaction() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(&e, "CREATE TABLE j (id INTEGER PRIMARY KEY, d JSON)").await;
    let deep = (0..128).fold(serde_json::json!(1), |j, _| serde_json::json!([j]));
    for (sql, params) in [
        (
            "INSERT INTO j (d) VALUES (?)",
            vec![FilterValue::Json(deep)],
        ),
        ("INSERT INTO j (d) VALUES (", vec![]),
        ("ANALYZE", vec![]),
        ("INSERT INTO nope VALUES (1)", vec![]),
        ("INSERT INTO j (d) VALUES (?1)", vec![]),
    ] {
        let result = e
            .transaction(|tx| async move {
                run(&tx, "INSERT INTO j (id) VALUES (1)").await?;
                assert!(tx.execute_raw(sql, params).await.is_err());
                Ok(())
            })
            .await;
        assert!(result.unwrap_err().to_string().contains("aborted"), "{sql}");
    }
    assert!(vs(&e, "SELECT id AS v FROM j").await.is_empty());
    // A failed read leaves the transaction usable.
    e.transaction(|tx| async move {
        assert!(tx.count("SELECT nope FROM j", vec![]).await.is_err());
        run(&tx, "INSERT INTO j (id) VALUES (1)").await
    })
    .await
    .unwrap();
}

/// The abort must be visible as soon as the failed statement lets go of the
/// transaction, even if nobody waits for the statement.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_write_that_was_dropped_is_never_committed() {
    let e = RedbEngine::in_memory().await.unwrap();
    ok(&e, "CREATE TABLE t (id INTEGER PRIMARY KEY)").await;
    for i in 0..5_000_u64 {
        let _ = e
            .transaction(|tx| async move {
                let failing = run(&tx, "INSERT INTO t VALUES (1), (1)");
                let _ = tokio::time::timeout(Duration::ZERO, failing).await;
                let start = std::time::Instant::now();
                while start.elapsed() < Duration::from_micros(i % 8) {
                    std::hint::spin_loop();
                }
                Ok(())
            })
            .await;
        // Committing is fine only if the insert never ran.
        assert!(ids_of(&e, "1").await.is_empty(), "attempt {i}");
    }
}
