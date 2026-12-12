//! The derived client against an in-memory redb database: CRUD, upsert,
//! batches, aggregates, relation loading and nested writes. redb is embedded,
//! so unlike the other `client_*` tests this one always runs.

use prax_orm::{Model, PraxClient, client};
use prax_query::filter::FilterValue;
use prax_query::raw::Sql;
use prax_redb::RedbEngine;

#[derive(Model, Debug, Clone, PartialEq)]
#[prax(table = "posts")]
pub struct Post {
    #[prax(id, auto)]
    pub id: i32,
    pub title: String,
    pub views: i32,
    pub author_id: i32,
}

#[derive(Model, Debug, Clone, PartialEq)]
#[prax(table = "users")]
pub struct User {
    #[prax(id, auto)]
    pub id: i32,
    #[prax(unique)]
    pub email: String,
    pub name: Option<String>,
    #[prax(relation(target = "Post", foreign_key = "author_id"))]
    pub posts: Vec<Post>,
}

client!(User, Post);

async fn setup() -> PraxClient<RedbEngine> {
    let engine = RedbEngine::in_memory().await.unwrap();
    engine.ensure_table::<Post>().await.unwrap();
    let c = PraxClient::new(engine);
    c.execute_raw(Sql::new(
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE, name TEXT)",
    ))
    .await
    .unwrap();
    c
}

#[tokio::test]
async fn crud() {
    let c = setup().await;
    let alice = c
        .user()
        .create()
        .set("email", "alice@example.com")
        .set("name", "Alice")
        .exec()
        .await
        .unwrap();
    assert_eq!((alice.id, alice.name.as_deref()), (1, Some("Alice")));

    let updated = c
        .user()
        .update()
        .r#where(user::id::equals(alice.id))
        .set("name", "Alicia")
        .exec()
        .await
        .unwrap();
    assert_eq!(updated[0].name.as_deref(), Some("Alicia"));

    let found = c
        .user()
        .find_unique()
        .r#where(user::email::equals("alice@example.com".to_string()))
        .exec()
        .await
        .unwrap();
    assert_eq!(found, updated[0]);

    let deleted = c
        .user()
        .delete_many()
        .r#where(user::email::contains("example.com"))
        .exec()
        .await
        .unwrap();
    assert_eq!(deleted, 1);
    assert_eq!(c.user().count().exec().await.unwrap(), 0);
}

#[tokio::test]
async fn upsert_by_unique_column() {
    let c = setup().await;
    for (updated_name, expected) in [("B", "A"), ("C", "C")] {
        let u = c
            .user()
            .upsert()
            .on_conflict(["email"])
            .create_set("email", "u@example.com")
            .create_set("name", "A")
            .update_set("name", updated_name)
            .exec()
            .await
            .unwrap();
        assert_eq!((u.id, u.name.as_deref()), (1, Some(expected)));
    }
}

#[tokio::test]
async fn create_many_and_aggregate() {
    let c = setup().await;
    let rows = [1, 5, 7, 3].map(|v| vec![FilterValue::from("t"), v.into(), 1.into()]);
    let created = c
        .post()
        .create_many()
        .columns(["title", "views", "author_id"])
        .rows(rows)
        .exec()
        .await
        .unwrap();
    assert_eq!(created, 4);
    let stats = c
        .post()
        .aggregate()
        .count()
        .sum("views")
        .avg("views")
        .min("views")
        .max("views")
        .exec()
        .await
        .unwrap();
    assert_eq!(stats.count, Some(4));
    assert_eq!(stats.sum_as_f64("views"), Some(16.0));
    assert_eq!(stats.avg.get("views").copied(), Some(4.0));
}

#[tokio::test]
async fn nested_writes_and_includes() {
    let c = setup().await;
    let post = |title: &str| {
        vec![
            ("title".to_string(), FilterValue::from(title)),
            ("views".to_string(), FilterValue::from(0)),
        ]
    };
    c.user()
        .create()
        .set("email", "a@example.com")
        .with(user::posts::create(vec![post("p1"), post("p2")]))
        .exec()
        .await
        .unwrap();

    let users = c
        .user()
        .find_many()
        .include(user::posts::fetch())
        .exec()
        .await
        .unwrap();
    let titles: Vec<&str> = users[0].posts.iter().map(|p| p.title.as_str()).collect();
    assert_eq!(titles, ["p1", "p2"]);

    // The duplicate email fails the parent insert, so no post may appear.
    let result = c
        .user()
        .create()
        .set("email", "a@example.com")
        .with(user::posts::create(vec![post("p3")]))
        .exec()
        .await;
    assert!(result.unwrap_err().is_constraint_violation());
    assert_eq!(c.post().count().exec().await.unwrap(), 2);
}
