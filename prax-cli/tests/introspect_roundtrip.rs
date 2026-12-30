//! Docker-gated round-trip introspection integration tests.
//!
//! For each SQL backend these tests seed a known schema in a live database,
//! introspect it through the CLI's `introspect_database` dispatcher, map the
//! result to a `prax_schema::Schema`, and assert:
//!
//! 1. Diffing a matching `.prax` against the introspected source is **empty**
//!    (the no-spurious-churn property — the single most important test).
//! 2. Diffing a `.prax` that adds one column yields exactly that delta.
//!
//! Every test is `#[ignore]` and self-skips unless `PRAX_E2E=1`, following the
//! workspace convention. Run via docker compose:
//!
//! ```sh
//! docker compose up -d postgres mysql mssql
//! PRAX_E2E=1 POSTGRES_URL=... MYSQL_URL=... MSSQL_URL=... SQLITE_URL=file:./e2e.db \
//!   cargo test -p prax-orm-cli --features postgres,mysql,sqlite,mssql \
//!   --test introspect_roundtrip -- --ignored
//! ```

#![cfg(test)]

#[allow(unused_imports)]
use prax_cli::commands::introspect::{IntrospectionOptions, introspect_database};
#[allow(unused_imports)]
use prax_cli::commands::schema_from_db::{postgres_schema_from_database, schema_from_database};
#[allow(unused_imports)]
use prax_migrate::{IntrospectionConfig, SchemaDiffer};

/// Whether E2E tests should run.
#[allow(dead_code)]
fn e2e() -> bool {
    std::env::var("PRAX_E2E").ok().as_deref() == Some("1")
}

/// Build the diff of `target_prax` against a `.prax` introspected from `db`.
#[allow(dead_code)]
fn diff_against_source(target_prax: &str, source: prax_schema::Schema) -> prax_migrate::SchemaDiff {
    let target = prax_schema::parse_schema(target_prax).expect("target .prax parses");
    SchemaDiffer::new(target)
        .with_source(source)
        .diff()
        .expect("diff")
}

/// A table `prefix` with an index and a unique index on a column `b`, listed
/// as `b` says (`b(sort: Desc)`).
#[allow(dead_code)]
fn index_order_schema(prefix: &str, b: &str) -> String {
    format!(
        "model Doc {{\n  id Int @id\n  a Int\n  b Int\n  @@index([a, {b}], map: \
         \"{prefix}_ab\")\n  @@unique([{b}], map: \"{prefix}_b\")\n  @@map(\"{prefix}\")\n}}\n"
    )
}

/// The diff creating [`index_order_schema`] with `b` descending.
#[allow(dead_code)]
fn create_descending(prefix: &str, backend: prax_migrate::SqlBackend) -> prax_migrate::SchemaDiff {
    let target = prax_schema::parse_schema(&index_order_schema(prefix, "b(sort: Desc)")).unwrap();
    SchemaDiffer::new(target)
        .with_backend(backend)
        .diff()
        .expect("diff")
}

/// `db`, created by [`create_descending`]'s SQL, diffs empty against its
/// schema, differs from the ascending one, and is pulled as descending. On a
/// server that ignores `DESC` (MySQL 5.7) it is ascending, and both schemas
/// match it.
#[allow(dead_code)]
fn check_descending(prefix: &str, db: &prax_query::introspection::DatabaseSchema) {
    let source = schema_from_database(db, IntrospectionConfig::default())
        .expect("map")
        .schema;
    let same = diff_against_source(&index_order_schema(prefix, "b(sort: Desc)"), source.clone());
    assert!(same.is_empty(), "{}", same.summary());
    let is_kept = !db.tables[0].ignores_index_order;
    let ascending = diff_against_source(&index_order_schema(prefix, "b"), source);
    assert_eq!(ascending.alter_models.len(), usize::from(is_kept));
    let pulled = prax_query::introspection::generate_prax_schema(db);
    let index = if is_kept {
        "@@index([a, b(sort: Desc)])"
    } else {
        "@@index([a, b])"
    };
    assert!(pulled.contains(index), "{pulled}");
}

/// A model of table `table` with the columns `fields`.
#[allow(dead_code)]
fn sized_schema(table: &str, fields: &[&str]) -> String {
    format!(
        "model Sized {{\n  id Int @id\n  {}\n  @@map(\"{table}\")\n}}\n",
        fields.join("\n  ")
    )
}

/// [`sized_schema`] with an enum `Status` its fields may be of.
#[allow(dead_code)]
fn with_status(table: &str, fields: &[&str]) -> String {
    format!(
        "enum Status {{\n  Open\n  Closed\n}}\n{}",
        sized_schema(table, fields)
    )
}

// ============================================================================
// PostgreSQL
// ============================================================================

#[cfg(feature = "postgres")]
mod postgres {
    use super::*;

    fn url() -> Option<String> {
        std::env::var("POSTGRES_URL")
            .or_else(|_| std::env::var("DATABASE_URL"))
            .ok()
    }

    async fn exec(url: &str, sql: &str) {
        let (client, connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
            .await
            .expect("connect postgres");
        tokio::spawn(async move {
            let _ = connection.await;
        });
        client.batch_execute(sql).await.expect("exec ddl");
    }

    const SEED: &str = "
        DROP TABLE IF EXISTS pg_rt_posts CASCADE;
        DROP TABLE IF EXISTS pg_rt_users CASCADE;
        CREATE TABLE pg_rt_users (
            id BIGINT PRIMARY KEY,
            email TEXT NOT NULL UNIQUE
        );
        CREATE TABLE pg_rt_posts (
            id BIGINT PRIMARY KEY,
            title TEXT NOT NULL,
            author_id BIGINT NOT NULL,
            CONSTRAINT pg_rt_posts_author_fk FOREIGN KEY (author_id) REFERENCES pg_rt_users (id)
        );
    ";

    fn prax_v1() -> &'static str {
        r#"
        model User {
            id    BigInt @id
            email String @unique
            @@map("pg_rt_users")
        }
        model Post {
            id        BigInt @id
            title     String
            author_id BigInt
            author    User   @relation(fields: [author_id], references: [id], map: "pg_rt_posts_author_fk")
            @@map("pg_rt_posts")
        }
        "#
    }

    #[tokio::test]
    #[ignore = "requires running PostgreSQL via docker-compose"]
    async fn postgres_catalog_without_timescale() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let url = url().expect("POSTGRES_URL required");
        exec(&url, "CREATE EXTENSION IF NOT EXISTS vector;").await;

        let catalog = prax_cli::commands::introspect::introspect_postgres_catalog(
            "postgres", &url, None, true,
        )
        .await
        .expect("catalog")
        .expect("postgres provider yields a catalog");
        assert!(
            catalog.extensions.iter().any(|e| e == "vector"),
            "extensions: {:?}",
            catalog.extensions
        );
        assert!(catalog.timescale.is_none());
    }

    #[tokio::test]
    #[ignore = "requires running PostgreSQL via docker-compose"]
    async fn roundtrip_empty_and_delta() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let url = url().expect("POSTGRES_URL required");
        exec(&url, SEED).await;

        let opts = IntrospectionOptions {
            table_filter: Some("pg_rt_*".to_string()),
            ..Default::default()
        };
        let db = introspect_database("postgres", &url, &opts)
            .await
            .expect("introspect");
        // As `migrate dev` maps a PostgreSQL source.
        let source = postgres_schema_from_database(&db, IntrospectionConfig::default())
            .expect("map")
            .schema;

        let empty = diff_against_source(prax_v1(), source.clone());
        assert!(
            empty.is_empty(),
            "expected empty diff, got: {}",
            empty.summary()
        );

        // v2 adds a nullable column on users.
        let v2 = r#"
        model User {
            id    BigInt  @id
            email String  @unique
            bio   String?
            @@map("pg_rt_users")
        }
        model Post {
            id        BigInt @id
            title     String
            author_id BigInt
            author    User   @relation(fields: [author_id], references: [id], map: "pg_rt_posts_author_fk")
            @@map("pg_rt_posts")
        }
        "#;
        let delta = diff_against_source(v2, source);
        assert!(delta.create_models.is_empty(), "no new tables");
        assert_eq!(delta.alter_models.len(), 1, "one altered model");
        assert_eq!(delta.alter_models[0].add_fields.len(), 1);
        assert_eq!(delta.alter_models[0].add_fields[0].column_name, "bio");
        exec(&url, "DROP TABLE IF EXISTS pg_rt_posts, pg_rt_users;").await;
    }
}

// ============================================================================
// MySQL
// ============================================================================

#[cfg(feature = "mysql")]
mod mysql {
    use super::*;
    use prax_mysql::{MysqlPool, MysqlRawEngine};

    fn url() -> Option<String> {
        std::env::var("MYSQL_URL").ok()
    }

    async fn engine(url: &str) -> MysqlRawEngine {
        let pool = MysqlPool::builder()
            .url(url)
            .build()
            .await
            .expect("connect mysql");
        MysqlRawEngine::new(pool)
    }

    fn prax_v1() -> &'static str {
        r#"
        model User {
            id    BigInt @id
            email String @unique
            @@map("my_rt_users")
        }
        model Post {
            id        BigInt @id
            title     String
            author_id BigInt
            author    User   @relation(fields: [author_id], references: [id], map: "my_rt_posts_author_fk")
            @@map("my_rt_posts")
        }
        "#
    }

    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn roundtrip_empty_and_delta() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let url = url().expect("MYSQL_URL required");
        let eng = engine(&url).await;
        for stmt in [
            "DROP TABLE IF EXISTS my_rt_posts",
            "DROP TABLE IF EXISTS my_rt_users",
            "CREATE TABLE my_rt_users (id BIGINT PRIMARY KEY, email VARCHAR(255) NOT NULL UNIQUE)",
            "CREATE TABLE my_rt_posts (id BIGINT PRIMARY KEY, title TEXT NOT NULL, author_id BIGINT NOT NULL, \
             CONSTRAINT my_rt_posts_author_fk FOREIGN KEY (author_id) REFERENCES my_rt_users (id))",
        ] {
            eng.raw_sql_execute(stmt, &[]).await.expect("seed ddl");
        }

        // MySQL scopes information_schema by database; pass the DB name.
        let db_name = url
            .rsplit('/')
            .next()
            .and_then(|s| s.split('?').next())
            .unwrap_or("prax_test")
            .to_string();
        let opts = IntrospectionOptions {
            schema: Some(db_name),
            table_filter: Some("my_rt_*".to_string()),
            ..Default::default()
        };
        let db = introspect_database("mysql", &url, &opts)
            .await
            .expect("introspect");
        let source = schema_from_database(&db, IntrospectionConfig::default())
            .expect("map")
            .schema;

        let empty = diff_against_source(prax_v1(), source.clone());
        assert!(
            empty.is_empty(),
            "expected empty diff, got: {}",
            empty.summary()
        );

        let v2 = r#"
        model User {
            id    BigInt  @id
            email String  @unique
            bio   String?
            @@map("my_rt_users")
        }
        model Post {
            id        BigInt @id
            title     String
            author_id BigInt
            author    User   @relation(fields: [author_id], references: [id], map: "my_rt_posts_author_fk")
            @@map("my_rt_posts")
        }
        "#;
        let delta = diff_against_source(v2, source);
        assert!(delta.create_models.is_empty(), "no new tables");
        assert_eq!(delta.alter_models.len(), 1, "one altered model");
        assert_eq!(delta.alter_models[0].add_fields[0].column_name, "bio");
    }

    /// A `DESC` index column (MySQL 8) is created and read back as one.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn descending_index_columns_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let url = url().expect("MYSQL_URL required");
        let eng = engine(&url).await;
        eng.raw_sql_execute("DROP TABLE IF EXISTS my_desc", &[])
            .await
            .expect("drop");
        let diff = create_descending("my_desc", prax_migrate::SqlBackend::MySql);
        let up = prax_migrate::MySqlGenerator.generate(&diff).up;
        for stmt in up.split(';').filter(|s| !s.trim().is_empty()) {
            eng.raw_sql_execute(stmt, &[]).await.expect("ddl");
        }
        let db_name = url.rsplit('/').next().unwrap().split('?').next().unwrap();
        let opts = IntrospectionOptions {
            schema: Some(db_name.to_string()),
            table_filter: Some("my_desc*".to_string()),
            ..Default::default()
        };
        let db = introspect_database("mysql", &url, &opts)
            .await
            .expect("introspect");
        check_descending("my_desc", &db);
        eng.raw_sql_execute("DROP TABLE my_desc", &[])
            .await
            .expect("drop");
    }

    /// A foreign key referencing a descending `@@unique`, which MySQL
    /// accepts, is created with new tables and on existing ones, is
    /// enforced, and is undone. So is a changed order of an index the
    /// foreign key needs, which MySQL refuses to drop on its own.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_foreign_key_to_a_descending_unique_round_trips() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let url = url().expect("MYSQL_URL required");
        let eng = engine(&url).await;
        let run = async |sql: &str| {
            for stmt in sql.split(';').filter(|s| !s.trim().is_empty()) {
                eng.raw_sql_execute(stmt, &[])
                    .await
                    .unwrap_or_else(|e| panic!("{stmt}: {e}"));
            }
        };
        let introspected = async || {
            let db_name = url.rsplit('/').next().unwrap().split('?').next().unwrap();
            let opts = IntrospectionOptions {
                schema: Some(db_name.to_string()),
                table_filter: Some("my_fkd_*".to_string()),
                ..Default::default()
            };
            let db = introspect_database("mysql", &url, &opts)
                .await
                .expect("introspect");
            schema_from_database(&db, IntrospectionConfig::default())
                .expect("map")
                .schema
        };
        let migrate = |target: &str, source: Option<prax_schema::Schema>| {
            let mut differ = SchemaDiffer::new(prax_schema::parse_schema(target).unwrap())
                .with_backend(prax_migrate::SqlBackend::MySql);
            if let Some(source) = source {
                differ = differ.with_source(source);
            }
            prax_migrate::MySqlGenerator.generate(&differ.diff().expect("diff"))
        };
        let schema = |unique: &str, relation: &str, index: &str| {
            format!(
                "model Org {{\n  id Int @id\n  code Int\n  {unique}\n  @@map(\"my_fkd_orgs\")\n}}\n\
                 model Member {{\n  id Int @id\n  code Int\n  n Int\n  {relation}\n  \
                 @@index([code, {index}], map: \"my_fkd_idx\")\n  @@map(\"my_fkd_members\")\n}}\n"
            )
        };
        let bare = schema("", "", "n");
        let unique = "@@unique([code(sort: Desc)], map: \"my_fkd_code\")";
        let relation = "org Org @relation(fields: [code], references: [code], map: \"my_fkd_fk\")";
        let full = schema(unique, relation, "n");
        let reordered = schema(unique, relation, "n(sort: Desc)");
        run("DROP TABLE IF EXISTS my_fkd_members; DROP TABLE IF EXISTS my_fkd_orgs").await;

        // New tables, and back.
        let created = migrate(&full, None);
        run(&created.up).await;
        let same = diff_against_source(&full, introspected().await);
        assert!(same.is_empty(), "{}", same.summary());
        run("INSERT INTO my_fkd_orgs VALUES (1, 7); INSERT INTO my_fkd_members VALUES (1, 7, 0)")
            .await;
        let orphan = "INSERT INTO my_fkd_members VALUES (2, 8, 0)";
        assert!(eng.raw_sql_execute(orphan, &[]).await.is_err());

        // The order of the index the foreign key needs, changed and back.
        let changed = migrate(&reordered, Some(introspected().await));
        run(&changed.up).await;
        let same = diff_against_source(&reordered, introspected().await);
        assert!(same.is_empty(), "{}", same.summary());
        run(&changed.down).await;
        let same = diff_against_source(&full, introspected().await);
        assert!(same.is_empty(), "{}", same.summary());
        run(&created.down).await;
        assert!(introspected().await.models.is_empty());

        // Existing tables, and both removed again, and back.
        run(&migrate(&bare, None).up).await;
        run(&migrate(&full, Some(introspected().await)).up).await;
        let same = diff_against_source(&full, introspected().await);
        assert!(same.is_empty(), "{}", same.summary());
        let removed = migrate(&bare, Some(introspected().await));
        run(&removed.up).await;
        let same = diff_against_source(&bare, introspected().await);
        assert!(same.is_empty(), "{}", same.summary());
        run(&removed.down).await;
        let same = diff_against_source(&full, introspected().await);
        assert!(same.is_empty(), "{}", same.summary());
        run("DROP TABLE my_fkd_members; DROP TABLE my_fkd_orgs").await;
    }

    /// A `@db.*` type's length and precision are read back: a schema with
    /// them diffs empty against the table it created.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn sized_types_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let url = url().expect("MYSQL_URL required");
        let eng = engine(&url).await;
        let run = async |sql: &str| {
            for stmt in sql.split(';').filter(|s| !s.trim().is_empty()) {
                eng.raw_sql_execute(stmt, &[])
                    .await
                    .unwrap_or_else(|e| panic!("{e}: {stmt}"));
            }
        };
        let read = async || {
            let db_name = url.rsplit('/').next().unwrap().split('?').next().unwrap();
            let opts = IntrospectionOptions {
                schema: Some(db_name.to_string()),
                table_filter: Some("my_sized*".to_string()),
                ..Default::default()
            };
            let db = introspect_database("mysql", &url, &opts)
                .await
                .expect("introspect");
            schema_from_database(&db, IntrospectionConfig::default())
                .expect("map")
                .schema
        };
        let schema =
            |fields: &[&str]| prax_schema::parse_schema(&sized_schema("my_sized", fields)).unwrap();
        let migrate = async |target: &prax_schema::Schema| {
            let diff = SchemaDiffer::new(target.clone())
                .with_source(read().await)
                .with_backend(prax_migrate::SqlBackend::MySql)
                .diff()
                .expect("diff");
            (
                prax_migrate::MySqlGenerator.generate(&diff).up,
                diff.warnings.clone(),
            )
        };
        run("DROP TABLE IF EXISTS my_sized").await;
        let mut fields = vec![
            "a String @db.VarChar(64)",
            "b Decimal @db.Decimal(10, 2)",
            "c Time @db.Time(3)",
            "d String @db.VarChar(20)",
            "e String @db.Char(8)",
            "f Decimal @db.Decimal(12)",
            "g Bytes @db.Binary(16)",
            "h Bytes @db.VarBinary(32)",
            "i Int @db.SmallInt",
            "j Int @db.TinyInt",
            "k Float @db.Real",
            "l String @unique @db.VarChar(40)",
            "m String",
            "n String @db.NVarChar(20)",
            "o DateTime @db.Timestamp(3)",
            "p String @db.TinyText",
            "q String @db.MediumText",
            "r String @db.LongText",
            "s Int @db.Year",
            "t Int @db.MediumInt",
            "u Bytes @db.Bit(8)",
            "v Boolean @db.Boolean",
        ];
        run(&migrate(&schema(&fields)).await.0).await;
        let (up, warnings) = migrate(&schema(&fields)).await;
        assert_eq!((up.as_str(), warnings), ("", Vec::new()));

        // Another length, precision or nullability is one change, made once.
        for (i, field, change) in [
            (
                0,
                "a String @db.VarChar(128)",
                "ALTER TABLE `my_sized` MODIFY COLUMN `a` VARCHAR(128) NOT NULL;",
            ),
            (
                1,
                "b Decimal @db.Decimal(12, 4)",
                "ALTER TABLE `my_sized` MODIFY COLUMN `b` DECIMAL(12, 4) NOT NULL;",
            ),
            (
                2,
                "c Time @db.Time(6)",
                "ALTER TABLE `my_sized` MODIFY COLUMN `c` TIME(6) NOT NULL;",
            ),
            (
                3,
                "d String? @db.VarChar(20)",
                "ALTER TABLE `my_sized` MODIFY COLUMN `d` varchar(20) NULL;",
            ),
        ] {
            fields[i] = field;
            let (up, _) = migrate(&schema(&fields)).await;
            // The table has a `TIMESTAMP` without a default: MariaDB's.
            let explicit = "SET STATEMENT explicit_defaults_for_timestamp = 1 FOR ";
            assert_eq!(up.trim_start_matches(explicit), change, "{field}");
            run(&up).await;
            assert_eq!(migrate(&schema(&fields)).await.0, "", "{field}");
        }

        // A plain `String` accepts the column at any length, as before.
        fields[0] = "a String";
        assert_eq!(migrate(&schema(&fields)).await.0, "");
        run("DROP TABLE my_sized").await;
    }

    /// One table of a live database, migrated to one schema after another.
    struct Table {
        url: String,
        eng: MysqlRawEngine,
        name: &'static str,
        /// The tables read: this one, unless told otherwise.
        filter: String,
    }

    impl Table {
        /// The table `name`, not there yet.
        async fn new(name: &'static str) -> Self {
            let url = url().expect("MYSQL_URL required");
            let eng = engine(&url).await;
            let table = Self {
                url,
                eng,
                name,
                filter: name.to_string(),
            };
            table.run(&format!("DROP TABLE IF EXISTS {name}")).await;
            table
        }

        async fn run(&self, sql: &str) {
            for stmt in sql.split(";\n").filter(|s| !s.trim().is_empty()) {
                self.eng
                    .raw_sql_execute(stmt.trim().trim_end_matches(';'), &[])
                    .await
                    .unwrap_or_else(|e| panic!("{e}: {stmt}"));
            }
        }

        /// The table as it is.
        async fn read(&self) -> prax_query::introspection::DatabaseSchema {
            let name = self.url.rsplit('/').next().unwrap();
            let opts = IntrospectionOptions {
                schema: Some(name.split('?').next().unwrap().to_string()),
                table_filter: Some(self.filter.clone()),
                ..Default::default()
            };
            introspect_database("mysql", &self.url, &opts)
                .await
                .expect("introspect")
        }

        /// The `up` that gives the table the columns `fields`.
        async fn up(&self, fields: &[&str]) -> String {
            self.up_to(&with_status(self.name, fields)).await
        }

        /// The `up` that makes the table the one of `schema`.
        async fn up_to(&self, schema: &str) -> String {
            let source = schema_from_database(&self.read().await, IntrospectionConfig::default())
                .expect("map")
                .schema;
            let diff = SchemaDiffer::new(prax_schema::validate_schema(schema).unwrap())
                .with_source(source)
                .with_backend(prax_migrate::SqlBackend::MySql)
                .diff()
                .expect("diff");
            assert!(diff.warnings.is_empty(), "{:?}", diff.warnings);
            prax_migrate::MySqlGenerator.generate(&diff).up
        }

        /// Migrate to `fields`, once: the next diff is empty.
        async fn migrate(&self, fields: &[&str]) -> String {
            let up = self.up(fields).await;
            self.run(&up).await;
            assert_eq!(self.up(fields).await, "", "after {up}");
            up
        }

        /// `expr` of the `information_schema` row of `column`.
        async fn column(&self, column: &str, expr: &str) -> String {
            let sql = format!(
                "SELECT CAST({expr} AS CHAR) AS v FROM information_schema.columns \
                 WHERE table_schema = DATABASE() AND table_name = '{}' AND column_name = '{column}'",
                self.name
            );
            let rows = self.eng.raw_sql_query(&sql, &[]).await.expect("query");
            rows[0].json()["v"].as_str().unwrap_or("NULL").to_string()
        }

        async fn is_mariadb(&self) -> bool {
            let rows = self.eng.raw_sql_query("SELECT VERSION() AS v", &[]).await;
            let rows = rows.expect("version");
            rows[0].json()["v"].as_str().unwrap().contains("MariaDB")
        }

        /// MySQL 5.7, whose text and JSON columns take no default.
        async fn is_5_7(&self) -> bool {
            let rows = self.eng.raw_sql_query("SELECT VERSION() AS v", &[]).await;
            rows.expect("version")[0].json()["v"]
                .as_str()
                .unwrap()
                .starts_with("5.7")
        }
    }

    /// Only the nullability of a column without a `@db.*` type changes: its
    /// type, default, collation, comment and `ON UPDATE` are kept.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn nullability_alone_is_changed() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_null").await;
        table
            .run(
                "CREATE TABLE my_null (id INT PRIMARY KEY, \
                 a VARCHAR(40) COLLATE utf8mb4_bin NOT NULL DEFAULT 'x' COMMENT 'it''s (a)', \
                 b INT NOT NULL, c TEXT NOT NULL, \
                 d TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP, \
                 e VARCHAR(20) NOT NULL DEFAULT 'y') DEFAULT CHARSET=utf8mb4",
            )
            .await;
        let required = [
            "a String @default(\"x\")",
            "b Int",
            "c String",
            "d DateTime @default(now())",
            "e String @default(\"y\") @db.VarChar(20)",
        ];
        assert_eq!(table.up(&required).await, "");
        let kept = async || {
            for (column, expr, value) in [
                ("a", "column_type", "varchar(40)"),
                ("a", "collation_name", "utf8mb4_bin"),
                ("a", "column_comment", "it's (a)"),
                ("c", "column_type", "text"),
                ("d", "column_type", "timestamp"),
                ("e", "column_type", "varchar(20)"),
            ] {
                assert_eq!(table.column(column, expr).await, value, "{column} {expr}");
            }
            for (column, value) in [("a", "x"), ("e", "y")] {
                let default = table.column(column, "column_default").await;
                assert_eq!(default.trim_matches('\''), value);
            }
            let extra = table.column("d", "extra").await.to_lowercase();
            assert!(extra.contains("on update current_timestamp"), "{extra}");
        };
        let optional = [
            "a String? @default(\"x\")",
            "b Int?",
            "c String?",
            "d DateTime? @default(now())",
            "e String? @default(\"y\") @db.VarChar(20)",
        ];
        table.migrate(&optional).await;
        kept().await;
        table.run("INSERT INTO my_null (id) VALUES (1)").await;
        table.run("DELETE FROM my_null").await;
        table.migrate(&required).await;
        kept().await;
        table.run("DROP TABLE my_null").await;
    }

    /// A column given another scalar type gets the type `CREATE TABLE`
    /// gives it, not PostgreSQL's.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_column_is_retyped() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_retype").await;
        for (from, to, column_type) in [
            ("a Int?", "a DateTime?", "datetime"),
            ("a Int?", "a String?", "varchar(255)"),
            ("a Int?", "a Float?", "double"),
            ("a String?", "a Bytes?", "blob"),
            ("a Int?", "a Status?", "varchar(255)"),
        ] {
            table.migrate(&[from]).await;
            let up = table.migrate(&[to]).await;
            assert!(up.contains("MODIFY COLUMN"), "{up}");
            assert_eq!(table.column("a", "column_type").await, column_type);
            table.run("DROP TABLE my_retype").await;
        }
    }

    /// `@db.Text` is a `TEXT` column, in a new table and one that has it as
    /// the `VARCHAR(255)` prax used to create.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn db_text_is_text() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_text").await;
        let default = if table.is_5_7().await {
            "b String? @db.Text"
        } else {
            "b String @db.Text @default(\"it's\")"
        };
        let fields = ["a String @db.Text", default];
        table.migrate(&fields).await;
        assert_eq!(table.column("a", "column_type").await, "text");
        assert_eq!(table.column("b", "column_type").await, "text");
        table
            .run("INSERT INTO my_text (id, a) VALUES (1, REPEAT('x', 300))")
            .await;
        if !table.is_5_7().await {
            let rows = table.eng.raw_sql_query("SELECT b FROM my_text", &[]).await;
            assert_eq!(rows.expect("rows")[0].json()["b"], "it's");
            // The default alone.
            table
                .migrate(&["a String @db.Text", "b String @db.Text @default(\"z\")"])
                .await;
        }
        table.run("DROP TABLE my_text").await;

        table.migrate(&["a String", "b String?"]).await;
        assert_eq!(table.column("a", "column_type").await, "varchar(255)");
        table.migrate(&["a String @db.Text", "b String?"]).await;
        assert_eq!(table.column("a", "column_type").await, "text");
        // One that holds more is left alone.
        table
            .run("ALTER TABLE my_text MODIFY a LONGTEXT NOT NULL")
            .await;
        assert_eq!(table.up(&["a String @db.Text", "b String?"]).await, "");
        table.run("DROP TABLE my_text").await;
    }

    /// A `Json` column is read back as one, on MariaDB too, where it is a
    /// `longtext` with a check. A plain `longtext` is not JSON.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn json_columns_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_json").await;
        table.migrate(&["a Json", "b Json? @db.Json"]).await;
        table.migrate(&["a Json?", "b Json @db.Json"]).await;
        assert!(
            table
                .eng
                .raw_sql_execute("INSERT INTO my_json VALUES (1, '{', '{}')", &[])
                .await
                .is_err()
        );
        let maria = table.column("a", "column_type").await == "longtext";
        if maria {
            // Declared as the text it was read as until now.
            assert_eq!(table.up(&["a String?", "b Json @db.Json"]).await, "");
        }
        table.run("DROP TABLE my_json").await;
        table.migrate(&["a String @db.LongText"]).await;
        let up = table.up(&["a Json"]).await;
        assert!(up.contains("MODIFY COLUMN `a` JSON NOT NULL"), "{up}");
        table.run("DROP TABLE my_json").await;
    }

    /// Every kind of default is read back as the one the schema gives, set
    /// and removed on its own, and pulled as one the same table is made of.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn defaults_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_dflt").await;
        let mut fields = vec![
            "a String @default(\"x\")",
            "b String @default(\"it's a \\\\ b\")",
            "c String @default(\"5\")",
            "d String @default(\"CURRENT_TIMESTAMP\")",
            "e String @default(\"\")",
            "f Int @default(-5)",
            "g Float @default(1.5)",
            "h Decimal @default(2.5) @db.Decimal(10, 2)",
            "i Boolean @default(true)",
            "j Boolean @default(false)",
            "k DateTime @default(now())",
            "l DateTime @default(now()) @db.Timestamp(3)",
            "m Status @default(Open)",
            "n DateTime? @default(now()) @db.Timestamp(6)",
        ];
        let expressions = !table.is_5_7().await;
        if expressions {
            fields.push("o String @default(uuid())");
            fields.push("p String @db.Text @default(\"true\")");
        }
        table.migrate(&fields).await;
        table.run("INSERT INTO my_dflt (id) VALUES (1)").await;
        let row = "SELECT b, c, d, e, m FROM my_dflt";
        let row = table.eng.raw_sql_query(row, &[]).await.expect("row")[0]
            .json()
            .clone();
        for (column, value) in [
            ("b", "it's a \\ b"),
            ("c", "5"),
            ("d", "CURRENT_TIMESTAMP"),
            ("e", ""),
            ("m", "Open"),
        ] {
            assert_eq!(row[column], value, "{column}");
        }

        // Pulled, it is the same table.
        let pulled = prax_query::introspection::generate_prax_schema(&table.read().await);
        assert_eq!(table.up_to(&pulled).await, "", "{pulled}");

        // The default alone, changed and removed.
        let changes = [
            (0, "a String @default(\"y\")"),
            (0, "a String"),
            (0, "a String @default(\"7\")"),
            (5, "f Int"),
            (8, "i Boolean @default(false)"),
            (10, "k DateTime"),
            (10, "k DateTime @default(now())"),
            (11, "l DateTime @db.Timestamp(3)"),
            (11, "l DateTime @default(now()) @db.Timestamp(3)"),
            (13, "n DateTime? @db.Timestamp(6)"),
            (13, "n DateTime? @default(now()) @db.Timestamp(6)"),
        ];
        for (i, field) in changes {
            fields[i] = field;
            let up = table.migrate(&fields).await;
            assert!(!up.is_empty(), "{field}");
        }
        if expressions {
            for field in ["o String", "o String @default(uuid())"] {
                fields[14] = field;
                assert!(!table.migrate(&fields).await.is_empty(), "{field}");
            }
        }
        table.run("DROP TABLE my_dflt").await;
    }

    /// Without `explicit_defaults_for_timestamp` (off on MySQL 5.7) the
    /// server gives the first required `TIMESTAMP` a default and an `ON
    /// UPDATE` of its own: no change. One the schema gives is still set and
    /// removed.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn an_implicit_timestamp_default_is_no_change() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_impl").await;
        for field in [
            "a DateTime @db.Timestamp",
            "a DateTime? @db.Timestamp",
            "a DateTime @db.Timestamp",
            "a DateTime @db.Timestamp(3)",
            "a DateTime? @default(now()) @db.Timestamp(3)",
            "a DateTime @default(now()) @db.Timestamp(3)",
        ] {
            table.migrate(&[field]).await;
        }
        table.run("DROP TABLE my_impl").await;
        // A second one gets a zero time, where the server allows it.
        let mode = "SELECT @@sql_mode AS mode";
        let mode = table.eng.raw_sql_query(mode, &[]).await.expect("mode");
        let mode = mode[0].json()["mode"].as_str().unwrap().to_string();
        if !mode.contains("NO_ZERO_DATE") {
            let two = ["a DateTime @db.Timestamp", "b DateTime @db.Timestamp(3)"];
            table.migrate(&two).await;
            table.run("DROP TABLE my_impl").await;
        }
        let default = "a DateTime @default(now()) @db.Timestamp";
        table.migrate(&[default]).await;
        let removed = table.migrate(&["a DateTime @db.Timestamp"]).await;
        assert!(!removed.is_empty());
        assert_eq!(table.column("a", "column_default").await, "NULL");
        table.migrate(&[default]).await;
        table.run("DROP TABLE my_impl").await;
    }

    /// Another type leaves the rest of the column as it is: its collation,
    /// comment, `ON UPDATE`, `AUTO_INCREMENT` and `INVISIBLE`, those that
    /// the new type can have.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_type_change_keeps_the_column() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_keep").await;
        let invisible = if table.is_5_7().await {
            ""
        } else {
            "INVISIBLE"
        };
        table
            .run(&format!(
                "CREATE TABLE my_keep (id INT AUTO_INCREMENT PRIMARY KEY, \
                 a VARCHAR(40) COLLATE utf8mb4_bin NOT NULL DEFAULT 'x' COMMENT 'it''s (a)', \
                 b VARCHAR(40) COLLATE utf8mb4_bin COMMENT 'b', \
                 c TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP, \
                 d TIMESTAMP NULL ON UPDATE CURRENT_TIMESTAMP, \
                 e INT NULL {invisible} COMMENT 'e', \
                 f VARCHAR(40) COLLATE utf8mb4_bin) DEFAULT CHARSET=utf8mb4"
            ))
            .await;
        let model = |id: &str, fields: &[&str]| {
            sized_schema("my_keep", fields).replace("id Int @id", &format!("id {id} @id @auto"))
        };
        let plain = [
            "a String @default(\"x\")",
            "b String?",
            "c DateTime @default(now())",
            "d DateTime?",
            "e Int?",
            "f String?",
        ];
        assert_eq!(table.up_to(&model("Int", &plain)).await, "");
        let retyped = model(
            "BigInt",
            &[
                "a String @default(\"x\") @db.VarChar(80)",
                "b Int?",
                "c DateTime @default(now()) @db.Timestamp(3)",
                "d String?",
                "e BigInt?",
                "f String? @db.Text",
            ],
        );
        let up = table.up_to(&retyped).await;
        table.run(&up).await;
        assert_eq!(table.up_to(&retyped).await, "", "after {up}");
        let mut lost = Vec::new();
        for (column, expr, value) in [
            ("id", "SUBSTR(column_type, 1, 6)", "bigint"),
            ("id", "extra", "auto_increment"),
            ("a", "column_type", "varchar(80)"),
            ("a", "collation_name", "utf8mb4_bin"),
            ("a", "column_comment", "it's (a)"),
            ("b", "SUBSTR(column_type, 1, 3)", "int"),
            ("b", "column_comment", "b"),
            ("c", "column_type", "timestamp(3)"),
            ("d", "column_type", "varchar(255)"),
            ("d", "extra", ""),
            ("e", "SUBSTR(column_type, 1, 6)", "bigint"),
            ("e", "column_comment", "e"),
            ("e", "extra", invisible),
            ("f", "column_type", "text"),
            ("f", "collation_name", "utf8mb4_bin"),
        ] {
            let is = table.column(column, expr).await;
            if is != value {
                lost.push(format!("{column} {expr}: {is}, was {value}"));
            }
        }
        let extra = table.column("c", "extra").await.to_lowercase();
        if !extra.contains("on update current_timestamp(3)") {
            lost.push(format!("c extra: {extra}"));
        }
        assert!(lost.is_empty(), "{lost:#?}");
        table.run("DROP TABLE my_keep").await;
    }

    /// An `INVISIBLE` column stays one, and an `AUTO_INCREMENT` one counts
    /// on, through a change of nullability or default.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn invisible_and_auto_increment_columns_are_restated() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_restate").await;
        if table.is_5_7().await {
            eprintln!("MySQL 5.7 has no INVISIBLE columns");
        } else {
            table
                .run(
                    "CREATE TABLE my_restate (id INT PRIMARY KEY, \
                     a INT NOT NULL DEFAULT 3 INVISIBLE COMMENT 'a')",
                )
                .await;
            for field in [
                "a Int? @default(3)",
                "a Int @default(3)",
                "a Int @default(4)",
            ] {
                assert!(!table.migrate(&[field]).await.is_empty(), "{field}");
                assert_eq!(table.column("a", "extra").await, "INVISIBLE");
                assert_eq!(table.column("a", "column_comment").await, "a");
            }
            table.run("DROP TABLE my_restate").await;
        }

        table
            .run("CREATE TABLE my_restate (id INT PRIMARY KEY, n INT AUTO_INCREMENT UNIQUE)")
            .await;
        for field in [
            "n Int? @auto @unique(map: \"n\")",
            "n Int @auto @unique(map: \"n\")",
        ] {
            table.migrate(&[field]).await;
            assert_eq!(table.column("n", "extra").await, "auto_increment");
        }
        table
            .run("INSERT INTO my_restate (id) VALUES (1), (2)")
            .await;
        let rows = "SELECT CAST(MAX(n) AS CHAR) AS n FROM my_restate";
        let rows = table.eng.raw_sql_query(rows, &[]).await.expect("max");
        assert_eq!(rows[0].json()["n"], "2");
        table.run("DROP TABLE my_restate").await;
    }

    /// What `@db.Text` is refused for, MySQL refuses.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_text_key_is_refused() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_tkey").await;
        let rows = table.eng.raw_sql_query("SELECT VERSION() AS v", &[]).await;
        let maria = rows.expect("version")[0].json()["v"]
            .as_str()
            .unwrap()
            .contains("MariaDB");
        for (fields, ddl) in [
            (vec!["a String @unique @db.Text"], "UNIQUE (a)"),
            (vec!["a String @db.Text", "@@index([a])"], "INDEX (a)"),
            (
                vec!["a String @db.Text", "@@index([id, a])"],
                "INDEX (id, a)",
            ),
            (
                vec!["a String @db.Text", "@@index([a], type: FullText)"],
                "FULLTEXT (a)",
            ),
        ] {
            let schema = prax_schema::validate_schema(&sized_schema("my_tkey", &fields)).unwrap();
            let refused = SchemaDiffer::new(schema)
                .with_backend(prax_migrate::SqlBackend::MySql)
                .diff()
                .is_err();
            let ddl = format!("CREATE TABLE my_tkey (id INT PRIMARY KEY, a TEXT NOT NULL, {ddl})");
            let result = table.eng.raw_sql_execute(&ddl, &[]).await;
            println!("{ddl}: {result:?}");
            if !maria {
                assert_eq!(result.is_err(), refused, "{ddl}: {result:?}");
            }
            table.run("DROP TABLE IF EXISTS my_tkey").await;
        }
        for ddl in [
            "CREATE TABLE my_tkey (a TEXT NOT NULL, PRIMARY KEY (a))",
            "CREATE TABLE my_tkey (id VARCHAR(255) PRIMARY KEY, a TEXT NOT NULL, \
             FOREIGN KEY (a) REFERENCES my_tkey (id))",
        ] {
            let result = table.eng.raw_sql_execute(ddl, &[]).await;
            assert!(result.is_err(), "{ddl}");
        }
    }

    /// A column's own CHECK, which MariaDB drops with a `MODIFY` that does
    /// not say it again, is kept through every change of the column.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_column_check_is_kept() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_check").await;
        if table.is_5_7().await {
            eprintln!("MySQL 5.7 ignores CHECK");
            return;
        }
        table
            .run(
                "CREATE TABLE my_check (id INT PRIMARY KEY, a INT NOT NULL CHECK (a > 0), \
                 b VARCHAR(40) NOT NULL DEFAULT 'q' COMMENT 'x CHECK (1' \
                 CHECK (b <> 'it''s' AND b <> ' CHECK ('), \
                 c DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP CHECK (c > '2000-01-01'), \
                 j JSON NOT NULL, CHECK (a < 100))",
            )
            .await;
        let mut fields = [
            "a Int",
            "b String @default(\"q\")",
            "c DateTime @default(now())",
            "j Json",
        ];
        assert_eq!(table.up(&fields).await, "");
        let checked = async || {
            for row in [
                "a = 0",
                "a = 100",
                "b = 'it''s'",
                "b = ' CHECK ('",
                "c = '1999-01-01'",
                "j = '{'",
            ] {
                let valid = "id = 1, a = 1, b = 'b', c = '2020-01-01', j = '{}'";
                let valid = valid.split(", ").filter(|v| v[..1] != row[..1]);
                let row = [row]
                    .into_iter()
                    .chain(valid)
                    .collect::<Vec<_>>()
                    .join(", ");
                let insert = format!("INSERT INTO my_check SET {row}");
                assert!(
                    table.eng.raw_sql_execute(&insert, &[]).await.is_err(),
                    "{row}"
                );
            }
        };
        checked().await;
        for (i, field) in [
            (0, "a Int?"),
            (0, "a BigInt"),
            (1, "b String? @default(\"q\")"),
            (1, "b String @default(\"q\") @db.VarChar(80)"),
            (1, "b String @default(\"r\") @db.VarChar(80)"),
            (2, "c DateTime"),
            (2, "c DateTime @default(now())"),
            (2, "c DateTime? @default(now())"),
            (3, "j Json?"),
        ] {
            fields[i] = field;
            assert!(!table.migrate(&fields).await.is_empty(), "{field}");
            checked().await;
        }
        assert_eq!(table.column("b", "column_comment").await, "x CHECK (1");
        table.run("DROP TABLE my_check").await;
    }

    /// The default of an `ENUM` column is pulled as the variant it is.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_pulled_enum_default_is_valid() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_edef").await;
        table
            .run(
                "CREATE TABLE my_edef (id INT PRIMARY KEY, a ENUM('A','B') NOT NULL DEFAULT 'A', \
                 b ENUM('in-progress','in_progress','it''s') NULL DEFAULT 'in-progress', \
                 c ENUM('in-progress','in_progress','it''s') NOT NULL DEFAULT 'it''s')",
            )
            .await;
        let pulled = prax_query::introspection::generate_prax_schema(&table.read().await);
        assert!(pulled.contains("@default(A)"), "{pulled}");
        assert_eq!(table.up_to(&pulled).await, "", "{pulled}");
        table.run("DROP TABLE my_edef").await;
    }

    /// A variant a schema adds is added to an `ENUM` column, whose own stay;
    /// one it removes is left in it.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn an_enum_column_gets_new_variants() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_venum").await;
        table
            .run(
                "CREATE TABLE my_venum (id INT PRIMARY KEY, \
                 a ENUM('A','it''s') COLLATE utf8mb4_bin NOT NULL DEFAULT 'A' COMMENT 'a', \
                 b ENUM('A','B','x\\\\y') NULL) DEFAULT CHARSET=utf8mb4",
            )
            .await;
        table
            .run("INSERT INTO my_venum VALUES (1, 'it''s', 'B')")
            .await;
        let schema = |variants: &str, default: &str| {
            format!(
                "enum E {{\n  A\n  {variants}\n}}\n{}",
                sized_schema("my_venum", &[&format!("a E @default({default})"), "b E?"])
            )
        };
        let same = schema("Its @map(\"it's\")\n  B\n  Xy @map(\"x\\\\y\")", "A");
        let up = table.up_to(&same).await;
        table.run(&up).await;
        assert_eq!(table.up_to(&same).await, "", "after {up}");
        assert_eq!(
            table.column("a", "column_type").await,
            r"enum('A','it''s','B','x\\y')"
        );
        assert_eq!(table.column("a", "collation_name").await, "utf8mb4_bin");
        assert_eq!(table.column("a", "column_comment").await, "a");
        assert_eq!(
            table.column("b", "column_type").await,
            r"enum('A','B','x\\y','it''s')"
        );
        let more = schema("Its @map(\"it's\")\n  B\n  C\n  Xy @map(\"x\\\\y\")", "C");
        let up = table.up_to(&more).await;
        table.run(&up).await;
        assert_eq!(table.up_to(&more).await, "", "after {up}");
        assert_eq!(
            table.column("a", "column_default").await.replace('\'', ""),
            "C"
        );
        assert_eq!(table.up_to(&schema("C", "C")).await, "");
        let rows = "SELECT a, b FROM my_venum";
        let rows = table.eng.raw_sql_query(rows, &[]).await.expect("rows");
        assert_eq!(
            (&rows[0].json()["a"], &rows[0].json()["b"]),
            (&"it's".into(), &"B".into())
        );
        table.run("DROP TABLE my_venum").await;
    }

    /// Lists, stored as JSON, and dates and times, which the server
    /// completes, are read back as declared.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn lists_and_times_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_list").await;
        let mut fields = vec![
            "a String[]",
            "b Int[]",
            "c Status[]",
            "d Json",
            "e DateTime @default(\"2020-01-01\")",
            "f DateTime @default(\"2020-01-01 10:00\") @db.Timestamp(3)",
            "g Time @default(\"10:00\")",
            "h Date @default(\"2020-01-01\")",
            "i DateTime @default(\"2020-01-01T10:00:00.5\") @db.Timestamp(3)",
            "j Decimal @default(1.5) @db.Decimal(10, 4)",
            "k BigInt @default(9007199254740993)",
        ];
        if !table.is_5_7().await {
            fields.extend([
                "l String[] @default([\"a\", \"it's\"])",
                "m Int[] @default([1, 2])",
                "n Status[] @default([Open])",
                "o String[] @default([])",
                "p Json @default(\"{}\")",
            ]);
        }
        table.migrate(&fields).await;
        if !table.is_5_7().await {
            table
                .run("INSERT INTO my_list (id, a, b, c, d) VALUES (1, '[]', '[]', '[]', '1')")
                .await;
            let row = "SELECT CONCAT(l, m, n, o) AS v FROM my_list";
            let row = table.eng.raw_sql_query(row, &[]).await.expect("row");
            let row = row[0].json()["v"].as_str().unwrap().replace(' ', "");
            assert_eq!(row, "[\"a\",\"it's\"][1,2][\"Open\"][]");
        }
        table.run("DROP TABLE my_list").await;
    }

    /// The actions of a foreign key are read: it is no change, and another
    /// action is one.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn foreign_key_actions_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_fka").await;
        let schema = |actions: &str| {
            format!(
                "model T {{\n  id Int @id\n  up Int?\n  parent T? @relation(\"up\", fields: \
                 [up], references: [id]{actions}, map: \"my_fka_up\")\n  children T[] \
                 @relation(\"up\")\n  @@map(\"my_fka\")\n}}\n"
            )
        };
        for (actions, changes) in [
            (", onDelete: Cascade, onUpdate: Cascade", true),
            (", onDelete: SetNull", true),
            (", onDelete: SetNull, onUpdate: Restrict", false),
            (", onDelete: Cascade", true),
            ("", true),
            (", onDelete: NoAction, onUpdate: NoAction", false),
            (", onDelete: Restrict", false),
        ] {
            let up = table.up_to(&schema(actions)).await;
            assert_eq!(!up.is_empty(), changes, "{actions}: {up}");
            table.run(&up).await;
            assert_eq!(table.up_to(&schema(actions)).await, "", "{actions}");
            let pulled = prax_query::introspection::generate_prax_schema(&table.read().await);
            let is_cascade = actions.contains("onDelete: Cascade");
            assert_eq!(pulled.contains("onDelete: Cascade"), is_cascade, "{pulled}");
        }
        table.run("DROP TABLE my_fka").await;
    }

    /// A column is dropped with an index that keeps its name but loses it,
    /// and with one that only it was in.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_column_of_a_changed_index_is_dropped() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_dropix").await;
        table
            .migrate(&[
                "a Int",
                "b Int",
                "c Int",
                "@@index([a, b], map: \"my_dropix_1\")",
                "@@index([b], map: \"my_dropix_2\")",
                "@@index([c], map: \"my_dropix_3\")",
                "@@unique([a, c], map: \"my_dropix_4\")",
            ])
            .await;
        table
            .run("INSERT INTO my_dropix VALUES (1, 1, 1, 1), (2, 1, 2, 2)")
            .await;
        table
            .migrate(&[
                "a Int",
                "@@index([a], map: \"my_dropix_1\")",
                "@@index([a, id], map: \"my_dropix_2\")",
            ])
            .await;
        // An index is dropped with its column made one MySQL does not index.
        table
            .migrate(&["a Int", "d String", "@@index([d], map: \"my_dropix_5\")"])
            .await;
        table.migrate(&["a Int", "d String @db.Text"]).await;
        table.run("DROP TABLE my_dropix").await;
    }

    /// An index a foreign key needs is replaced along with a change of
    /// another of its columns, to a type MySQL indexes and to one it does
    /// not, whichever way the index changes.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn an_index_a_foreign_key_needs_is_replaced() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let mut table = Table::new("my_fkix").await;
        // Tables of their own for each case, without stored statistics:
        // MariaDB writes those of a table later on, on its own, and then
        // fails to make an index of the same name (error 1022).
        let schema = |name: &str, rest: &str| {
            format!(
                "model U {{\n  id Int @id\n  t T[]\n  @@map(\"{name}_u\")\n}}\n\
                 model T {{\n  id Int @id\n  uId Int\n  u U @relation(fields: [uId], \
                 references: [id], map: \"my_fkix_f\")\n  e Int\n  {rest}\n  \
                 @@map(\"{name}\")\n}}\n"
            )
        };
        for (n, (d, index)) in [
            // Another index, whose column does not change or does.
            ("d BigInt", "@@index([uId, e], map: \"new\")"),
            ("d String @db.Text", "@@index([uId, e], map: \"new\")"),
            ("d Json", "@@index([uId], map: \"new\")"),
            ("d BigInt", "@@index([uId, d], map: \"new\")"),
            // The same index, without the column.
            ("d String @db.Text", "@@index([uId], map: \"old\")"),
            ("d BigInt", "@@index([uId(sort: Desc), d], map: \"old\")"),
            // A value too long for the old index.
            (
                "d String @db.VarChar(2000)",
                "@@index([uId, e], map: \"new\")",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("my_fkix{n}");
            table.filter = format!("{name}*");
            table
                .run(&format!(
                    "DROP TABLE IF EXISTS {name};\nDROP TABLE IF EXISTS {name}_u;\n\
                     CREATE TABLE {name}_u (id INT PRIMARY KEY) STATS_PERSISTENT=0;\n\
                     CREATE TABLE {name} (id INT PRIMARY KEY, uId INT NOT NULL, \
                     d VARCHAR(20) NOT NULL, e INT NOT NULL, KEY old (uId, d), \
                     CONSTRAINT my_fkix_f FOREIGN KEY (uId) REFERENCES {name}_u (id)) \
                     STATS_PERSISTENT=0;\n\
                     INSERT INTO {name}_u VALUES (1);\nINSERT INTO {name} VALUES (1, 1, '7', 1)"
                ))
                .await;
            let target = schema(&name, &format!("{d}\n  {index}"));
            let up = table.up_to(&target).await;
            table.run(&up).await;
            let again = table.up_to(&target).await;
            assert_eq!(again, "", "{d} {index}: {up}");
            table
                .run(&format!("DROP TABLE {name};\nDROP TABLE {name}_u"))
                .await;
        }
    }

    /// An index a foreign key needs goes, and nothing in the schema takes its
    /// place: the foreign key gets the index the server would have made for
    /// it, which the next diff does not see.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn an_index_a_foreign_key_needs_is_removed() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let mut table = Table::new("my_fkrm").await;
        let mut wrong = Vec::new();
        for (n, (keys, fields, kept)) in [
            ("KEY old (uId, d)", "d Int\n  e Int", None),
            // With a new type of its other column, or without that column.
            ("KEY old (uId, d)", "d String @db.Text\n  e Int", None),
            ("KEY old (uId, d)", "e Int", None),
            ("UNIQUE KEY old (uId, d)", "d Int\n  e Int", None),
            // One named as the foreign key.
            ("KEY my_fkrm_f (uId, d)", "d Int\n  e Int", None),
            ("KEY my_fkrm_f (uId, d)", "d BigInt\n  e Int", None),
            // One that stays, but no longer begins with the foreign key's.
            (
                "KEY old (uId, d)",
                "d Int\n  e Int\n  @@index([d, uId], map: \"old\")",
                None,
            ),
            // The foreign key has another it can use.
            (
                "KEY my_fkrm_f (uId), KEY old (uId, d)",
                "d Int\n  e Int",
                Some("my_fkrm_f"),
            ),
            (
                "KEY other (uId, e), KEY old (uId, d)",
                "d Int\n  e Int\n  @@index([uId, e], map: \"other\")",
                Some("other"),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let name = format!("my_fkrm{n}");
            table.filter = format!("{name}*");
            table
                .run(&format!(
                    "DROP TABLE IF EXISTS {name};\nDROP TABLE IF EXISTS {name}_u;\n\
                     CREATE TABLE {name}_u (id INT PRIMARY KEY) STATS_PERSISTENT=0;\n\
                     CREATE TABLE {name} (id INT PRIMARY KEY, uId INT NOT NULL, \
                     d INT NOT NULL, e INT NOT NULL, {keys}, CONSTRAINT my_fkrm_f \
                     FOREIGN KEY (uId) REFERENCES {name}_u (id)) STATS_PERSISTENT=0"
                ))
                .await;
            let schema = format!(
                "model U {{\n  id Int @id\n  t T[]\n  @@map(\"{name}_u\")\n}}\n\
                 model T {{\n  id Int @id\n  uId Int\n  u U @relation(fields: [uId], \
                 references: [id], map: \"my_fkrm_f\")\n  {fields}\n  @@map(\"{name}\")\n}}\n"
            );
            let up = table.up_to(&schema).await;
            for statement in up.split(";\n").filter(|s| !s.trim().is_empty()) {
                let statement = statement.trim().trim_end_matches(';');
                if let Err(e) = table.eng.raw_sql_execute(statement, &[]).await {
                    wrong.push(format!("{n} {keys} {fields}: {e}: {up}"));
                }
            }
            let again = table.up_to(&schema).await;
            let sql = format!(
                "SELECT GROUP_CONCAT(DISTINCT index_name) AS v FROM information_schema.statistics \
                 WHERE table_schema = DATABASE() AND table_name = '{name}' AND seq_in_index = 1 \
                 AND column_name = 'uId'"
            );
            let rows = table.eng.raw_sql_query(&sql, &[]).await.expect("query");
            let index = rows[0].json()["v"].as_str().unwrap_or("NULL").to_string();
            if !again.is_empty() || index != kept.unwrap_or("my_fkrm_f") {
                wrong.push(format!("{n} {keys} {fields}: {index}: {up}: {again}"));
            }
            table
                .run(&format!("DROP TABLE {name};\nDROP TABLE {name}_u"))
                .await;
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    }

    /// Whatever the indexes of a foreign key are, those the server made for it
    /// included, one migration makes them the schema's, and its down undoes
    /// it.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn the_indexes_of_a_foreign_key_settle() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let mut table = Table::new("my_fkown").await;
        let named = "CONSTRAINT my_fkown_f FOREIGN KEY";
        let own = "@@index([uId], map: \"my_fkown_f\")";
        let implicit = "@@index([uId], map: \"uId\")";
        let wide = "@@index([uId, d], map: \"x\")";
        let ignores_descending = table.is_mariadb().await || table.is_5_7().await;
        // What a run that failed left: names of foreign keys are the
        // database's, not the table's.
        for n in 0..30 {
            let drop = format!("DROP TABLE IF EXISTS my_fkown{n}t");
            table.run(&format!("{drop};\n{drop}_u")).await;
        }
        let mut wrong = Vec::new();
        // The keys the table has, its foreign key, whether the relation is
        // still there, and the indexes of the schema.
        for (n, (keys, key, related, indexes)) in [
            // The index of an unnamed foreign key is named as the column.
            ("", "FOREIGN KEY", true, String::new()),
            ("", "FOREIGN KEY", true, implicit.to_string()),
            ("", "FOREIGN KEY", true, wide.to_string()),
            ("", "FOREIGN KEY", true, format!("{implicit}\n  {wide}")),
            ("", "FOREIGN KEY", false, String::new()),
            // Another has the name of the foreign key.
            (
                "KEY my_fkown_f (d), KEY old (uId, d),",
                named,
                true,
                String::new(),
            ),
            (
                "KEY a (uId, d), KEY b (d),",
                named,
                true,
                "@@index([d, e], map: \"a\")\n  @@index([uId, e], map: \"b\")".to_string(),
            ),
            // The schema declares the index the server made.
            ("", named, true, own.to_string()),
            ("KEY my_fkown_f (uId),", named, true, own.to_string()),
            ("KEY old (uId),", named, true, own.to_string()),
            (
                "KEY my_fkown_f (uId), KEY old (uId),",
                named,
                true,
                own.to_string(),
            ),
            (
                "",
                named,
                true,
                "@@index([uId, d], map: \"my_fkown_f\")".to_string(),
            ),
            (
                "",
                named,
                true,
                "@@index([uId(sort: Desc)], map: \"my_fkown_f\")".to_string(),
            ),
            ("KEY my_fkown_f (uId DESC),", named, true, own.to_string()),
            ("", named, true, wide.to_string()),
            ("", named, true, format!("{own}\n  {wide}")),
            // The foreign key goes.
            ("", named, false, String::new()),
            ("", named, false, own.to_string()),
            // Full-text indexes come with another.
            (
                "KEY old (uId, d),",
                named,
                true,
                "@@index([uId, e], map: \"new\")\n  @@index([s], map: \"s1\", type: FullText)\n  \
                 @@index([z], map: \"z1\", type: FullText)"
                    .to_string(),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            // MySQL 8 makes no use of a descending index for a foreign key.
            if keys.contains("DESC") && !ignores_descending {
                continue;
            }
            let name = format!("my_fkown{n}t");
            table.filter = format!("{name}*");
            table
                .run(&format!(
                    "CREATE TABLE {name}_u (id INT PRIMARY KEY) STATS_PERSISTENT=0;\n\
                     CREATE TABLE {name} (id INT PRIMARY KEY, uId INT NOT NULL, d INT NOT NULL, \
                     e INT NOT NULL, s TEXT NOT NULL, z TEXT NOT NULL, {keys} {key} (uId) \
                     REFERENCES {name}_u (id)) STATS_PERSISTENT=0"
                ))
                .await;
            let map = match key {
                "FOREIGN KEY" => format!("{name}_ibfk_1"),
                _ => "my_fkown_f".to_string(),
            };
            let relation =
                format!("u U @relation(fields: [uId], references: [id], map: \"{map}\")");
            let (list, relation) = match related {
                true => ("t T[]", relation.as_str()),
                false => ("", ""),
            };
            let schema = format!(
                "model U {{\n  id Int @id\n  {list}\n  @@map(\"{name}_u\")\n}}\n\
                 model T {{\n  id Int @id\n  uId Int\n  d Int\n  e Int\n  s String @db.Text\n  \
                 z String @db.Text\n  {relation}\n  {indexes}\n  @@map(\"{name}\")\n}}\n"
            );
            let sql = async || {
                let source =
                    schema_from_database(&table.read().await, IntrospectionConfig::default());
                let diff = SchemaDiffer::new(prax_schema::validate_schema(&schema).unwrap())
                    .with_source(source.expect("map").schema)
                    .with_backend(prax_migrate::SqlBackend::MySql)
                    .diff()
                    .expect("diff");
                prax_migrate::MySqlGenerator.generate(&diff)
            };
            let execute = async |sql: &str| {
                for statement in sql.split("\n\n").filter(|s| !s.trim().is_empty()) {
                    let statement = statement.trim().trim_end_matches(';');
                    table
                        .eng
                        .raw_sql_execute(statement, &[])
                        .await
                        .map_err(|e| format!("{e}: {statement}"))?;
                }
                Ok::<_, String>(())
            };
            let first = sql().await;
            let case = format!("{n} [{keys}] {key} {related} {indexes}: {}", first.up);
            let check = async || {
                execute(&first.up).await?;
                let again = sql().await.up;
                if !again.is_empty() {
                    return Err(format!("again {again}"));
                }
                execute(&first.down)
                    .await
                    .map_err(|e| format!("down {e}"))?;
                let up = sql().await.up;
                if up != first.up {
                    return Err(format!("after the down {}: {up}", first.down));
                }
                execute(&up)
                    .await
                    .map_err(|e| format!("after the down {e}"))
            };
            if let Err(e) = check().await {
                wrong.push(format!("{case}\n  -> {e}"));
            }
            table
                .run(&format!("DROP TABLE {name};\nDROP TABLE {name}_u"))
                .await;
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    }

    /// The indexes of table `T`, `$t` in what follows, before each migration
    /// and after its down.
    struct Settling {
        /// The keys the table is created with; it is not there if none.
        keys: String,
        /// The relations, indexes and primary key it is migrated to, in turn.
        schemas: Vec<String>,
        /// Whether the migrations have a down: one that adds a foreign key
        /// has none.
        reversible: bool,
    }

    /// What goes wrong when a table of its own, `name`, goes through `case`:
    /// one migration is enough for each schema, and its down brings back the
    /// indexes there were.
    async fn settle(table: &mut Table, name: &str, case: &Settling) -> Vec<String> {
        for t in ["", "_u", "_v"] {
            table.run(&format!("DROP TABLE IF EXISTS {name}{t}")).await;
        }
        table.filter = format!("{name}*");
        let keys = case.keys.replace("$t", name);
        table
            .run(&format!(
                "CREATE TABLE {name}_u (id INT PRIMARY KEY) STATS_PERSISTENT=0;\n\
                 CREATE TABLE {name}_v (id INT PRIMARY KEY, x INT NOT NULL, \
                 UNIQUE KEY {name}_vk (id, x)) STATS_PERSISTENT=0"
            ))
            .await;
        if !keys.is_empty() {
            table
                .run(&format!(
                    "CREATE TABLE {name} (id INT NOT NULL, uId INT NOT NULL, d INT NOT NULL, \
                     e INT NOT NULL, s VARCHAR(20) NOT NULL, z VARCHAR(20) NOT NULL, {keys}) \
                     STATS_PERSISTENT=0"
                ))
                .await;
        }
        let table = &*table;
        let sql = async |rest: &str| {
            let list = |to: &str| match rest.contains(&format!("{to} @relation")) {
                true => "t T[]",
                false => "",
            };
            let schema = format!(
                "model U {{\n  id Int @id\n  {}\n  @@map(\"{name}_u\")\n}}\n\
                 model V {{\n  id Int @id\n  x Int\n  {}\n  \
                 @@unique([id, x], map: \"{name}_vk\")\n  @@map(\"{name}_v\")\n}}\n\
                 model T {{\n  id Int\n  uId Int\n  d Int\n  e Int\n  s String @db.VarChar(20)\n  \
                 z String @db.VarChar(20)\n  {}\n  @@map(\"{name}\")\n}}\n",
                list("U"),
                list("V"),
                rest.replace("$t", name)
            );
            let source = schema_from_database(&table.read().await, IntrospectionConfig::default());
            let schema = prax_schema::validate_schema(&schema);
            SchemaDiffer::new(schema.map_err(|e| format!("{e:?}"))?)
                .with_source(source.expect("map").schema)
                .with_backend(prax_migrate::SqlBackend::MySql)
                .diff()
                .map(|diff| prax_migrate::MySqlGenerator.generate(&diff))
                .map_err(|e| format!("diff: {e}"))
        };
        let execute = async |what: &str, sql: &str| {
            for statement in sql.split("\n\n").filter(|s| !s.trim().is_empty()) {
                let statement = statement.trim().trim_end_matches(';');
                let done = table.eng.raw_sql_execute(statement, &[]).await;
                done.map_err(|e| format!("{what}: {e}: {statement}"))?;
            }
            Ok::<_, String>(())
        };
        let indexes = async || {
            let sql = format!(
                "SELECT CAST(CONCAT(index_name, ' ', seq_in_index, ' ', column_name, ' ', \
                 index_type, ' ', non_unique) AS CHAR) AS v FROM information_schema.statistics \
                 WHERE table_schema = DATABASE() AND table_name = '{name}' \
                 ORDER BY index_name, seq_in_index"
            );
            let rows = table.eng.raw_sql_query(&sql, &[]).await.expect("query");
            let rows = rows
                .iter()
                .map(|r| r.json()["v"].as_str().unwrap().to_string());
            rows.collect::<Vec<_>>()
        };
        let mut wrong = Vec::new();
        for schema in &case.schemas {
            let check = async || {
                let before = indexes().await;
                let first = sql(schema).await?;
                execute("up", &first.up).await?;
                let again = sql(schema).await?.up;
                if !again.is_empty() {
                    return Err(format!("not settled by {}\n  again {again}", first.up));
                }
                if first.irreversible.is_empty() != case.reversible {
                    return Err(format!("irreversible: {:?}", first.irreversible));
                }
                if !case.reversible {
                    return Ok(());
                }
                execute("down", &first.down).await?;
                let after = indexes().await;
                if after != before {
                    return Err(format!("{before:?} before, {after:?} after {}", first.down));
                }
                let up = sql(schema).await?.up;
                if up != first.up {
                    return Err(format!("{} is after the down {up}", first.up));
                }
                execute("up after the down", &up).await
            };
            if let Err(e) = check().await {
                wrong.push(format!("{name} [{}] {schema}\n  -> {e}", case.keys));
                break;
            }
        }
        for t in ["", "_u", "_v"] {
            table.run(&format!("DROP TABLE IF EXISTS {name}{t}")).await;
        }
        wrong
    }

    /// [`settle`] all `cases`, `(reversible, keys, schemas)`, on tables named
    /// from `name`.
    async fn settle_all(name: &'static str, cases: Vec<(bool, &str, Vec<String>)>) {
        let mut table = Table::new(name).await;
        let mut wrong = Vec::new();
        for (n, (reversible, keys, schemas)) in cases.into_iter().enumerate() {
            let case = Settling {
                keys: keys.to_string(),
                schemas,
                reversible,
            };
            wrong.extend(settle(&mut table, &format!("{name}{n}t"), &case).await);
        }
        assert!(
            wrong.is_empty(),
            "{} wrong:\n{}",
            wrong.len(),
            wrong.join("\n\n")
        );
    }

    /// The relation of `T` to `to`, `U` or `V`, by foreign key `$t_{key}`.
    fn relation_to(to: &str, key: &str) -> String {
        let field = to.to_lowercase();
        format!("{field} {to} @relation(fields: [uId], references: [id], map: \"$t_{key}\")\n  ")
    }

    const NAMED: &str = "PRIMARY KEY (id), CONSTRAINT $t_f FOREIGN KEY (uId) REFERENCES $t_u (id)";
    const UNNAMED: &str = "PRIMARY KEY (id), FOREIGN KEY (uId) REFERENCES $t_u (id)";

    /// The server drops the index it made for a foreign key when another
    /// foreign key comes whose own begins with the same columns: one the
    /// schema has is there after the migration all the same.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_new_foreign_key_leaves_the_declared_indexes() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let id = "@@id([id])\n  ";
        let own = "@@index([uId], map: \"$t_f\")";
        let column = "@@index([uId], map: \"uId\")";
        let wide = "@@index([uId, d], map: \"x\")";
        let (f, g) = (relation_to("U", "f"), relation_to("U", "g"));
        let (unnamed, second) = (relation_to("U", "ibfk_1"), relation_to("V", "g"));
        let cascade = |relation: &str| relation.replace(")\n", ", onDelete: Cascade)\n");
        let second_wide = "v V @relation(fields: [uId, d], references: [id, x], map: \"$t_g\")\n  ";
        let composite = "PRIMARY KEY (id), CONSTRAINT $t_f FOREIGN KEY (uId, d) \
                         REFERENCES $t_v (id, x)";
        let first_wide = "v V @relation(fields: [uId, d], references: [id, x], map: \"$t_f\")\n  ";
        let narrow = relation_to("U", "g");
        settle_all(
            "my_fknew",
            vec![
                // Renamed.
                (true, NAMED, vec![format!("{id}{g}{own}")]),
                (true, NAMED, vec![format!("{id}{g}")]),
                (true, UNNAMED, vec![format!("{id}{g}{column}")]),
                (true, UNNAMED, vec![format!("{id}{g}")]),
                (true, NAMED, vec![format!("{id}{g}{own}\n  {wide}")]),
                // A second one.
                (
                    false,
                    UNNAMED,
                    vec![format!("{id}{unnamed}{second}{column}")],
                ),
                (false, NAMED, vec![format!("{id}{f}{second}{own}")]),
                (false, NAMED, vec![format!("{id}{f}{second}")]),
                (false, UNNAMED, vec![format!("{id}{unnamed}{second}")]),
                (false, NAMED, vec![format!("{id}{f}{second_wide}{own}")]),
                (
                    false,
                    UNNAMED,
                    vec![format!("{id}{unnamed}{second_wide}{column}")],
                ),
                (false, NAMED, vec![format!("{id}{f}{second_wide}")]),
                // The narrower one makes do with the index there is.
                (
                    false,
                    composite,
                    vec![format!(
                        "{id}{first_wide}{narrow}@@index([uId, d], map: \"$t_f\")"
                    )],
                ),
                // Another instead.
                (false, NAMED, vec![format!("{id}{second}{own}")]),
                (false, UNNAMED, vec![format!("{id}{second}{column}")]),
                // Another action.
                (
                    false,
                    UNNAMED,
                    vec![format!("{id}{}{column}", cascade(&unnamed))],
                ),
                (false, NAMED, vec![format!("{id}{}{own}", cascade(&f))]),
                // The name of the index the server would make is taken.
                (
                    false,
                    NAMED,
                    vec![format!("{id}{f}{second}@@index([d], map: \"$t_g\")")],
                ),
                // One whose foreign key is gone is still the server's to drop.
                (
                    true,
                    NAMED,
                    vec![format!("{id}{own}"), format!("{id}{own}\n  {wide}")],
                ),
                (
                    true,
                    UNNAMED,
                    vec![format!("{id}{column}"), format!("{id}{column}\n  {wide}")],
                ),
            ],
        )
        .await;
    }

    /// The server makes no index for a foreign key that one added before it
    /// has one for, keeps those somebody made, and lets one go with whatever
    /// takes its place.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn the_indexes_of_several_foreign_keys_settle() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let id = "@@id([id])\n  ";
        let own = "@@index([uId], map: \"$t_f\")\n  ";
        let own_g = "@@index([uId], map: \"$t_g\")\n  ";
        let column = "@@index([uId], map: \"uId\")\n  ";
        let wide = "@@index([uId, d], map: \"x\")\n  ";
        let wider = "@@index([uId, d, e], map: \"y\")\n  ";
        let (f, g) = (relation_to("U", "f"), relation_to("V", "g"));
        let unnamed = relation_to("U", "ibfk_1");
        let cascade = |relation: &str| relation.replace(")\n", ", onDelete: Cascade)\n");
        let text = |name: &str| format!("@@index([s], map: \"{name}\", type: FullText)\n  ");
        let first_wide = "v V @relation(fields: [uId, d], references: [id, x], map: \"$t_a\")\n  ";
        let narrow = relation_to("U", "g");
        let taken = "@@index([d], map: \"$t_g\")\n  ";
        let keys =
            |keys: &str| format!("{keys}, CONSTRAINT $t_f FOREIGN KEY (uId) REFERENCES $t_u (id)");
        let made = keys("PRIMARY KEY (id), KEY uId (uId), KEY x (uId, d)");
        let made_f = keys("PRIMARY KEY (id), KEY $t_f (uId), KEY x (uId, d)");
        let made_key = keys("PRIMARY KEY (uId, d), KEY uId (uId)");
        let descending = keys("PRIMARY KEY (id), KEY x (uId DESC, d)");
        let plain = keys("PRIMARY KEY (id), KEY c (s)");
        let full_text = keys("PRIMARY KEY (id), FULLTEXT KEY c (s)");
        let unique = keys("PRIMARY KEY (id), UNIQUE KEY c (s)");
        let other = "PRIMARY KEY (id), KEY x (e), FOREIGN KEY (uId) REFERENCES $t_u (id)";
        let second = "CONSTRAINT $t_g FOREIGN KEY (uId) REFERENCES $t_v (id)";
        let two = format!("{NAMED}, {second}");
        let two_made = format!("{made_f}, KEY $t_g (uId), {second}");
        let both = |key: &str| format!("{key}{f}{g}");
        let two_unnamed = format!("{UNNAMED}, FOREIGN KEY (uId) REFERENCES $t_v (id)");
        let unnamed_second = relation_to("V", "ibfk_2");
        settle_all(
            "my_fkmany",
            vec![
                // The index of the first new one is the second's, too.
                (
                    false,
                    "PRIMARY KEY (id)",
                    vec![format!("{id}{first_wide}{narrow}{taken}")],
                ),
                (true, "", vec![format!("{id}{first_wide}{narrow}{taken}")]),
                // Somebody made the index.
                (false, &made, vec![format!("{}{column}{wide}", both(id))]),
                (
                    true,
                    &made,
                    vec![
                        format!("{id}{column}{wide}"),
                        format!("{id}{column}{wide}{wider}"),
                    ],
                ),
                (false, &made_f, vec![format!("{}{own}{wide}", both(id))]),
                (
                    true,
                    &made_f,
                    vec![
                        format!("{id}{own}{wide}"),
                        format!("{id}{own}{wide}{wider}"),
                    ],
                ),
                (
                    true,
                    &made,
                    vec![format!("{id}{column}"), format!("{id}{column}{wider}")],
                ),
                (
                    false,
                    &made_key,
                    vec![format!("{}{column}", both("@@id([uId, d])\n  "))],
                ),
                (
                    true,
                    &made_key,
                    vec![
                        format!("@@id([uId, d])\n  {column}"),
                        format!("@@id([uId, d])\n  {column}{wider}"),
                    ],
                ),
                // A descending one does not show it.
                (
                    false,
                    &descending,
                    vec![format!(
                        "{}{own}@@index([uId(sort: Desc), d], map: \"x\")",
                        both(id)
                    )],
                ),
                // A full-text index takes the name of the server's.
                (
                    true,
                    UNNAMED,
                    vec![format!("{id}{unnamed}{}{wide}", text("uId"))],
                ),
                (true, UNNAMED, vec![format!("{id}{unnamed}{}", text("uId"))]),
                (
                    true,
                    UNNAMED,
                    vec![format!("@@id([uId, d])\n  {unnamed}{}", text("uId"))],
                ),
                (
                    true,
                    other,
                    vec![format!("{id}{unnamed}{}{wide}", text("uId"))],
                ),
                (true, UNNAMED, vec![format!("{id}{}{wide}", text("uId"))]),
                (true, &plain, vec![format!("{id}{f}{}{wide}", text("$t_f"))]),
                (
                    true,
                    &full_text,
                    vec![format!("{id}{f}{}{wide}", text("$t_f"))],
                ),
                (
                    true,
                    &full_text,
                    vec![format!("{id}{f}@@index([s], map: \"$t_f\")\n  {wide}")],
                ),
                (
                    true,
                    &unique,
                    vec![format!("{id}{f}@@index([s], map: \"$t_f\")\n  {wide}")],
                ),
                (true, &plain, vec![format!("{id}{}", text("$t_f"))]),
                (
                    true,
                    &format!("{made_f}, KEY c (s)"),
                    vec![format!("{id}{f}{}{wide}", text("$t_f"))],
                ),
                // The foreign key the index is named after goes, not the other.
                (
                    true,
                    &two,
                    vec![format!("{id}{f}{own_g}"), format!("{id}{f}{own_g}{wider}")],
                ),
                (true, &two, vec![format!("{id}{f}")]),
                (
                    true,
                    &two_unnamed,
                    vec![format!("{id}{unnamed}{unnamed_second}")],
                ),
                (
                    true,
                    &two_unnamed,
                    vec![
                        format!("{id}{unnamed_second}{column}"),
                        format!("{id}{unnamed_second}{column}{wider}"),
                    ],
                ),
                (
                    true,
                    &two,
                    vec![format!("{id}{g}{own_g}"), format!("{id}{g}{own_g}{wider}")],
                ),
                (false, &two, vec![format!("{id}{f}{}{own_g}", cascade(&g))]),
                (
                    true,
                    &two_made,
                    vec![
                        format!("{id}{f}{own}{own_g}{wide}"),
                        format!("{id}{f}{own}{own_g}{wide}{wider}"),
                    ],
                ),
            ],
        )
        .await;
    }

    /// So it does when the new primary key begins with those columns.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_primary_key_takes_over_the_index_of_a_foreign_key() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let own = "@@index([uId], map: \"$t_f\")";
        let column = "@@index([uId], map: \"uId\")";
        let (f, g) = (relation_to("U", "f"), relation_to("U", "g"));
        let unnamed = relation_to("U", "ibfk_1");
        let mut cases = Vec::new();
        for key in ["uId, d", "uId, id", "uId"] {
            let id = format!("@@id([{key}])\n  ");
            for (keys, rest) in [
                (NAMED, f.clone()),
                (NAMED, format!("{f}{own}")),
                (UNNAMED, unnamed.clone()),
                (UNNAMED, format!("{unnamed}{column}")),
            ] {
                cases.push((true, keys, vec![format!("{id}{rest}")]));
            }
        }
        let id = "@@id([uId, d])\n  ";
        let wide = "@@index([uId, e], map: \"x\")";
        cases.extend([
            // With other changes.
            (true, NAMED, vec![format!("{id}{g}")]),
            (true, NAMED, vec![format!("{id}{g}{own}")]),
            (true, NAMED, vec![format!("{id}{f}{wide}")]),
            (true, NAMED, vec![format!("{id}{f}{own}\n  {wide}")]),
            (true, NAMED, vec![id.to_string()]),
            (true, NAMED, vec![format!("{id}{own}")]),
            // It takes over from one of the schema's.
            (
                true,
                "PRIMARY KEY (id), KEY x (uId, e), \
                 CONSTRAINT $t_f FOREIGN KEY (uId) REFERENCES $t_u (id)",
                vec![format!("{id}{f}")],
            ),
            // The other way round.
            (
                true,
                "PRIMARY KEY (uId, d), KEY x (uId), \
                 CONSTRAINT $t_f FOREIGN KEY (uId) REFERENCES $t_u (id)",
                vec![format!("@@id([id])\n  {f}@@index([uId], map: \"x\")")],
            ),
            (
                true,
                "PRIMARY KEY (uId, d), CONSTRAINT $t_f FOREIGN KEY (uId) REFERENCES $t_u (id)",
                vec![format!("@@id([id])\n  {g}")],
            ),
        ]);
        settle_all("my_fkpk", cases).await;
    }

    /// Full-text indexes make way for others of their names, and come back:
    /// MySQL adds one in a statement.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn full_text_indexes_give_up_their_names() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let two = "PRIMARY KEY (id), FULLTEXT KEY a (s), FULLTEXT KEY c (z)";
        let three = "PRIMARY KEY (id), FULLTEXT KEY a (s), FULLTEXT KEY c (z), \
                     FULLTEXT KEY g (s, z)";
        let one = "PRIMARY KEY (id), FULLTEXT KEY a (s)";
        let mixed = "PRIMARY KEY (id), FULLTEXT KEY a (s), KEY b (d)";
        let plain = |columns: &str, name: &str| format!("@@index([{columns}], map: \"{name}\")");
        let text = |columns: &str, name: &str| {
            format!("@@index([{columns}], map: \"{name}\", type: FullText)")
        };
        let cases = [
            // They become plain.
            (two, vec![plain("s", "a"), plain("z", "c")]),
            (
                three,
                vec![plain("s", "a"), plain("z", "c"), plain("s, z", "g")],
            ),
            (two, vec![plain("s", "a")]),
            (two, vec![plain("s", "a"), text("z", "c")]),
            (two, vec![plain("d", "a"), plain("e", "c"), text("s", "x")]),
            // Renamed, one leaves its name to another.
            (one, vec![text("s", "z1"), plain("d", "a")]),
            (
                two,
                vec![
                    text("s", "a1"),
                    text("z", "c1"),
                    plain("d", "a"),
                    plain("e", "c"),
                ],
            ),
            (mixed, vec![text("s", "b"), plain("d", "a")]),
            (mixed, vec![text("s", "b")]),
            (mixed, vec![text("s", "z1"), plain("d", "a")]),
            (two, vec![text("s", "c"), text("z", "x")]),
            (two, vec![text("s", "c"), text("z", "a")]),
            (two, vec![text("s", "x"), text("z", "a")]),
            (one, vec![text("s", "z1"), text("z", "a")]),
            (mixed, vec![text("s", "a"), text("z", "b")]),
        ];
        let cases = cases.into_iter().map(|(keys, indexes)| {
            let schema = format!("@@id([id])\n  {}", indexes.join("\n  "));
            (true, keys, vec![schema])
        });
        settle_all("my_ftname", cases.collect()).await;
    }

    /// A required time without a default is added to a table with rows: what
    /// the server does with them is said before.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_required_time_is_warned_about() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_zero").await;
        let mut wrong = Vec::new();
        for (before, after, text) in [
            ("", "c DateTime @db.Timestamp(0)", "0000-00-00"),
            ("", "c DateTime", "0000-00-00"),
            ("", "c Date", "0000-00-00"),
            (
                "c DateTime? @db.Timestamp(0)",
                "c DateTime @db.Timestamp(0)",
                "NULL",
            ),
        ] {
            let schema = |fields: &str| sized_schema("my_zero", &[fields, "z Int?"]);
            table.run(&table.up_to(&schema(before)).await).await;
            table.run("INSERT INTO my_zero (id) VALUES (1)").await;
            let source = schema_from_database(&table.read().await, IntrospectionConfig::default());
            let diff = SchemaDiffer::new(prax_schema::validate_schema(&schema(after)).unwrap())
                .with_source(source.expect("map").schema)
                .with_backend(prax_migrate::SqlBackend::MySql)
                .diff()
                .expect("diff");
            let sql = prax_migrate::MySqlGenerator.generate(&diff);
            let statement = sql.up.trim_end_matches(';');
            let done = table.eng.raw_sql_execute(statement, &[]).await;
            let value = match done {
                Ok(_) => {
                    let rows = table
                        .eng
                        .raw_sql_query("SELECT CAST(c AS CHAR) AS v FROM my_zero", &[])
                        .await
                        .expect("query");
                    rows[0].json()["v"].to_string()
                }
                Err(e) => e.to_string(),
            };
            eprintln!("{after}: {value}");
            if !sql.warnings.iter().any(|w| w.contains(text)) {
                wrong.push(format!("{after}: {value}: {:?}", sql.warnings));
            }
            table.run("DROP TABLE my_zero").await;
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// Generated columns go before the columns they read.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_generated_column_is_dropped_first() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_gen").await;
        let mut wrong = Vec::new();
        for kind in ["VIRTUAL", "STORED"] {
            table
                .run(&format!(
                    "CREATE TABLE my_gen (id INT PRIMARY KEY, a INT, x INT AS (a + 1) {kind}, \
                     y INT AS (x + a) {kind})"
                ))
                .await;
            let schema = sized_schema("my_gen", &[]);
            let up = table.up_to(&schema).await;
            for statement in up.split("\n\n") {
                let statement = statement.trim_end_matches(';');
                if let Err(e) = table.eng.raw_sql_execute(statement, &[]).await {
                    wrong.push(format!("{kind}: {e}: {statement}"));
                }
            }
            let again = table.up_to(&schema).await;
            if !again.is_empty() {
                wrong.push(format!("{kind}: again {again}"));
            }
            table.run("DROP TABLE my_gen").await;
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The first required `TIMESTAMP` of a table without a default, in a new
    /// table or added to one, does not get one from MariaDB.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_first_timestamp_gets_no_default() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let mut table = Table::new("my_bare").await;
        if table.is_5_7().await {
            return;
        }
        table.filter = "my_bare*".to_string();
        table.run("DROP TABLE IF EXISTS my_bare_u").await;
        let schema = |fields: &str| {
            format!(
                "model U {{\n  id Int @id\n  t T[]\n  @@map(\"my_bare_u\")\n}}\n\
                 model T {{\n  id Int @id\n  uId Int\n  {fields}\n  @@map(\"my_bare\")\n}}\n"
            )
        };
        let relation = "u U @relation(fields: [uId], references: [id], map: \"my_bare_f\")";
        let bare = "c DateTime @db.Timestamp(0)";
        let mut wrong = Vec::new();
        for steps in [
            // A new table; with an index and a foreign key, made after it.
            &[schema(&format!(
                "{bare}\n  u U? @relation(fields: [uId], references: [id])"
            ))][..],
            &[schema(&format!(
                "{bare}\n  b Int @unique\n  {relation}\n  @@index([uId, b])"
            ))],
            // Added to a table, alone and with more.
            &[schema(relation), schema(&format!("{relation}\n  {bare}"))],
            &[
                schema(relation),
                schema(&format!("{relation}\n  {bare}\n  z Int\n  @@index([z])")),
            ],
            // A column that becomes one.
            &[
                schema(&format!("{relation}\n  c DateTime? @db.Timestamp(0)")),
                schema(&format!("{relation}\n  {bare}")),
            ],
        ] {
            let mut ups = Vec::new();
            for step in steps {
                let up = table.up_to(step).await;
                table.run(&up).await;
                ups.push(up);
            }
            let default = table.column("c", "column_default").await;
            let extra = table.column("c", "extra").await.to_lowercase();
            if default != "NULL" || extra.contains("on update") {
                wrong.push(format!("{default} {extra}: {ups:?}"));
            }
            assert_eq!(table.up_to(&steps[steps.len() - 1]).await, "");
            table.run("DROP TABLE my_bare;\nDROP TABLE my_bare_u").await;
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    }

    /// A required `TIMESTAMP` without a default does not get one from
    /// MariaDB when prax changes something else of its table.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_timestamp_without_a_default_stays_so() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let mut table = Table::new("my_ts").await;
        if table.is_5_7().await {
            return;
        }
        table
            .run("CREATE TABLE IF NOT EXISTS my_ts_u (id INT PRIMARY KEY)")
            .await;
        let base = ["c DateTime @db.Timestamp", "b Int"];
        table
            .migrate(&["c DateTime @db.Timestamp @default(now())", "b Int"])
            .await;
        table.migrate(&base).await;
        assert_eq!(table.column("c", "column_default").await, "NULL");
        for fields in [
            &["c DateTime @db.Timestamp", "b Int", "z Int?"][..],
            &["c DateTime @db.Timestamp", "b BigInt", "z Int?"],
            &[
                "c DateTime @db.Timestamp",
                "b BigInt",
                "z Int?",
                "@@index([b], map: \"i\")",
            ],
            &[
                "c DateTime @db.Timestamp",
                "b BigInt",
                "z Int?",
                "@@index([z], map: \"i\")",
            ],
            &["c DateTime @db.Timestamp", "b BigInt @default(3)", "z Int?"],
            &["c DateTime @db.Timestamp", "z Int?"],
            &["c DateTime @db.Timestamp(3)", "z Int?"],
        ] {
            let up = table.migrate(fields).await;
            assert_eq!(table.column("c", "column_default").await, "NULL", "{up}");
            let extra = table.column("c", "extra").await.to_lowercase();
            assert!(!extra.contains("on update"), "{up}");
        }
        // Nor when a foreign key is added.
        table.filter = "my_ts*".to_string();
        let schema = "model U {\n  id Int @id\n  t T[]\n  @@map(\"my_ts_u\")\n}\nmodel T {\n  \
                      id Int @id\n  c DateTime @db.Timestamp(3)\n  z Int?\n  u U? \
                      @relation(fields: [z], references: [id], map: \"my_ts_f\")\n  \
                      @@map(\"my_ts\")\n}\n";
        let up = table.up_to(schema).await;
        assert!(up.contains("FOREIGN KEY"), "{up}");
        table.run(&up).await;
        assert_eq!(table.column("c", "column_default").await, "NULL", "{up}");
        table.run("DROP TABLE my_ts;\nDROP TABLE my_ts_u").await;
    }

    /// A MariaDB `LONGTEXT` whose `CHECK` asks for JSON, and for more, is the
    /// `Json` a schema says it is, and one that asks for something else
    /// becomes it, once.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_checked_json_column_round_trips() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_jchk").await;
        for (check, schema_type) in [
            ("json_valid(j) AND j <> '1'", "Json"),
            ("j <> '1' AND json_valid(j)", "Json"),
            ("json_valid(j)", "Json"),
            ("j <> '1'", "Json"),
            ("j <> '1' OR json_valid(j)", "Json"),
            ("json_valid(j) AND j <> '1'", "String"),
            ("json_valid(j) AND j <> '1'", "String @db.LongText"),
            ("json_valid(j) AND j <> '1'", "Json @db.Json"),
        ] {
            table.run("DROP TABLE IF EXISTS my_jchk").await;
            table
                .run(&format!(
                    "CREATE TABLE my_jchk (id INT PRIMARY KEY, j LONGTEXT NOT NULL \
                     CHECK ({check}))"
                ))
                .await;
            let mut fields = format!("j {schema_type}");
            table.migrate(&[&fields]).await;
            fields.insert(2 + schema_type.find(' ').unwrap_or(schema_type.len()), '?');
            table.migrate(&[&fields]).await;
            let is_maria = table.is_mariadb().await;
            let bad = "INSERT INTO my_jchk (id, j) VALUES (1, '1')";
            if is_maria && !check.contains(" OR ") && check != "json_valid(j)" {
                let refused = table.eng.raw_sql_execute(bad, &[]).await.is_err();
                assert!(refused, "{check} {schema_type}");
            }
            let pulled = prax_query::introspection::generate_prax_schema(&table.read().await);
            assert_eq!(table.up_to(&pulled).await, "", "{pulled}");
        }
        table.run("DROP TABLE my_jchk").await;
    }

    /// A unique key on a MariaDB `TEXT` column, which it makes with a hash,
    /// is the one a plain `String @unique` declares, as the error for
    /// `@db.Text` there says.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_unique_text_column_is_a_plain_string() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_utext").await;
        if !table.is_mariadb().await {
            return;
        }
        table
            .run(
                "CREATE TABLE my_utext (id INT PRIMARY KEY, a TEXT NOT NULL, \
                 b VARCHAR(2000) NOT NULL, UNIQUE KEY my_utext_a_key (a), UNIQUE KEY u (b, id))",
            )
            .await;
        for fields in [["a String @unique", "b String", "@@unique([b, id])"]] {
            assert_eq!(table.up(&fields).await, "");
        }
        table.run("DROP TABLE my_utext").await;
    }

    /// A time with a zone, which MySQL does not take as a default, is
    /// written in UTC.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_default_time_with_a_zone_is_in_utc() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_zone").await;
        table
            .migrate(&[
                "a DateTime @default(\"2020-01-01T10:00:00Z\")",
                "b DateTime @default(\"2020-01-01T01:30:00.25+02:00\") @db.Timestamp(3)",
                "c DateTime @default(\"2019-12-31T23:30:00-01:00\")",
                "d DateTime @default(\"2020-01-01T01:00:00+02:00\") @db.Date",
            ])
            .await;
        for (column, value) in [
            ("a", "2020-01-01 10:00:00"),
            ("b", "2019-12-31 23:30:00.250"),
            ("c", "2020-01-01 00:30:00"),
            ("d", "2019-12-31"),
        ] {
            let read = table.column(column, "column_default").await;
            assert_eq!(read.trim_matches('\''), value, "{column}");
        }
        table
            .migrate(&[
                "a DateTime @default(\"2020-01-01T12:00:00+02:00\")",
                "b DateTime @default(\"2020-02-29T23:59:59-00:01\") @db.Timestamp(3)",
                "c DateTime",
                "d DateTime @default(\"2020-01-01T10:00:00Z\") @db.Date",
            ])
            .await;
        table.run("DROP TABLE my_zone").await;
    }

    /// So is one of a `TIME` column, which has no date to move.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_default_time_of_day_with_a_zone_is_in_utc() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_zonet").await;
        let mut wrong = Vec::new();
        for (field, value) in [
            ("a Time @default(\"10:00:00Z\")", "10:00:00"),
            ("a Time @default(\"01:30:00+02:00\")", "23:30:00"),
            ("a Time @default(\"23:30-01:00\")", "00:30:00"),
            (
                "a Time @default(\"10:00:00.25Z\") @db.Time(3)",
                "10:00:00.250",
            ),
            ("a Time @default(\"10:00:00\")", "10:00:00"),
        ] {
            table.run("DROP TABLE IF EXISTS my_zonet").await;
            let up = table.up(&[field]).await;
            if let Err(e) = table
                .eng
                .raw_sql_execute(up.trim_end_matches(';'), &[])
                .await
            {
                wrong.push(format!("{field}: {e}"));
                continue;
            }
            let read = table.column("a", "column_default").await;
            let again = table.up(&[field]).await;
            if read.trim_matches('\'') != value || !again.is_empty() {
                wrong.push(format!("{field}: {read} {again}"));
            }
        }
        table.run("DROP TABLE IF EXISTS my_zonet").await;
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The default of a `BIT` column is read as a boolean.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_bit_default_round_trips() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_bit").await;
        table
            .run(
                "CREATE TABLE my_bit (id INT PRIMARY KEY, a BIT(1) NOT NULL DEFAULT b'1', \
                 b BIT(1) NULL DEFAULT b'0', c BIT(8) NOT NULL DEFAULT b'101')",
            )
            .await;
        let pulled = prax_query::introspection::generate_prax_schema(&table.read().await);
        assert!(pulled.contains("a Boolean @default(true)"), "{pulled}");
        assert!(pulled.contains("b Boolean? @default(false)"), "{pulled}");
        assert_eq!(table.up_to(&pulled).await, "", "{pulled}");
        // As pulled before.
        let fields = [
            "a Boolean @default(dbgenerated(\"b'1'\"))",
            "b Boolean? @default(false)",
            "c Boolean @default(dbgenerated(\"b'101'\"))",
        ];
        assert_eq!(table.up(&fields).await, "");
        table.run("DROP TABLE my_bit").await;
    }

    /// Two foreign keys to one table are pulled as two relations, with names
    /// of their own.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn two_foreign_keys_to_a_table_are_pulled() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_twofk").await;
        table
            .run(
                "CREATE TABLE my_twofk (id INT PRIMARY KEY, a INT NOT NULL, b INT NULL, \
                 my_twofk INT, c_id INT, c INT, KEY i (a), KEY j (b), KEY k (c_id), \
                 CONSTRAINT my_twofk_1 FOREIGN KEY (a) REFERENCES my_twofk (id) \
                 ON DELETE CASCADE, \
                 CONSTRAINT my_twofk_2 FOREIGN KEY (b) REFERENCES my_twofk (id), \
                 CONSTRAINT my_twofk_3 FOREIGN KEY (c_id) REFERENCES my_twofk (id))",
            )
            .await;
        let pulled = prax_query::introspection::generate_prax_schema(&table.read().await);
        assert_eq!(pulled.matches("@relation(").count(), 3, "{pulled}");
        assert_eq!(table.up_to(&pulled).await, "", "{pulled}");
        table.run("DROP TABLE my_twofk").await;
    }

    /// A text column's default, which MySQL 5.7 does not take, is refused
    /// there with a word on what to do.
    #[tokio::test]
    #[ignore = "requires running MySQL via docker-compose"]
    async fn a_text_default_is_refused_on_5_7() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("my_tdef").await;
        let source = schema_from_database(&table.read().await, IntrospectionConfig::default())
            .expect("map")
            .schema;
        let fields = ["a String @db.Text @default(\"x\")"];
        let schema = prax_schema::validate_schema(&sized_schema("my_tdef", &fields)).unwrap();
        let diff = SchemaDiffer::new(schema)
            .with_source(source)
            .with_backend(prax_migrate::SqlBackend::MySql)
            .diff();
        if table.is_5_7().await {
            let error = diff.expect_err("refused").to_string();
            assert!(error.contains("@db.VarChar"), "{error}");
        } else {
            assert!(diff.is_ok());
        }
    }
}

// ============================================================================
// SQLite
// ============================================================================

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::*;
    use prax_sqlite::{SqlitePool, SqliteRawEngine};

    #[tokio::test]
    #[ignore = "requires PRAX_E2E (uses a temp file DB, no external service)"]
    async fn roundtrip_empty_and_delta() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        // A dedicated temp file DB — no external service needed, but still
        // gated so the default `cargo test` stays hermetic.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rt.db");
        let url = format!("file:{}", path.display());

        let pool = SqlitePool::builder()
            .url(&url)
            .build()
            .await
            .expect("open sqlite");
        let eng = SqliteRawEngine::new(pool);
        for stmt in [
            "CREATE TABLE sq_rt_users (id INTEGER PRIMARY KEY, email TEXT NOT NULL UNIQUE)",
            "CREATE TABLE sq_rt_posts (id INTEGER PRIMARY KEY, title TEXT NOT NULL, author_id INTEGER NOT NULL, \
             CONSTRAINT sq_rt_posts_author_fk FOREIGN KEY (author_id) REFERENCES sq_rt_users (id))",
        ] {
            eng.raw_sql_execute(stmt, &[]).await.expect("seed ddl");
        }

        // SQLite: single INTEGER PRIMARY KEY auto-increments (rowid alias);
        // the .prax marks id @auto to match. FK is synthesized as
        // fk_<table>_<col> by the introspector (SQLite FKs are unnamed), so
        // the .prax pins that name via @relation(map:).
        let prax_v1 = r#"
        model User {
            id    Int    @id @auto
            email String @unique
            @@map("sq_rt_users")
        }
        model Post {
            id        Int    @id @auto
            title     String
            author_id Int
            author    User   @relation(fields: [author_id], references: [id], map: "fk_sq_rt_posts_author_id")
            @@map("sq_rt_posts")
        }
        "#;

        let opts = IntrospectionOptions {
            table_filter: Some("sq_rt_*".to_string()),
            ..Default::default()
        };
        let db = introspect_database("sqlite", &url, &opts)
            .await
            .expect("introspect");
        let source = schema_from_database(&db, IntrospectionConfig::default())
            .expect("map")
            .schema;

        let empty = diff_against_source(prax_v1, source.clone());
        assert!(
            empty.is_empty(),
            "expected empty diff, got: {}",
            empty.summary()
        );

        let v2 = r#"
        model User {
            id    Int     @id @auto
            email String  @unique
            bio   String?
            @@map("sq_rt_users")
        }
        model Post {
            id        Int    @id @auto
            title     String
            author_id Int
            author    User   @relation(fields: [author_id], references: [id], map: "fk_sq_rt_posts_author_id")
            @@map("sq_rt_posts")
        }
        "#;
        let delta = diff_against_source(v2, source);
        assert!(delta.create_models.is_empty(), "no new tables");
        assert_eq!(delta.alter_models.len(), 1, "one altered model");
        assert_eq!(delta.alter_models[0].add_fields[0].column_name, "bio");
    }

    /// A `DESC` index column is created and read back as one.
    #[tokio::test]
    #[ignore = "requires PRAX_E2E (uses a temp file DB, no external service)"]
    async fn descending_index_columns_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("desc.db").display());
        let pool = SqlitePool::builder()
            .url(&url)
            .build()
            .await
            .expect("open sqlite");
        let eng = SqliteRawEngine::new(pool);
        let diff = create_descending("sq_desc", prax_migrate::SqlBackend::Sqlite);
        let up = prax_migrate::SqliteGenerator.generate(&diff).up;
        for stmt in up.split(';').filter(|s| !s.trim().is_empty()) {
            eng.raw_sql_execute(stmt, &[]).await.expect("ddl");
        }
        let opts = IntrospectionOptions {
            table_filter: Some("sq_desc*".to_string()),
            ..Default::default()
        };
        let db = introspect_database("sqlite", &url, &opts)
            .await
            .expect("introspect");
        check_descending("sq_desc", &db);
    }

    /// A `@unique` column added to a table with rows, rolled back, added
    /// again and dropped.
    #[tokio::test]
    #[ignore = "requires PRAX_E2E (uses a temp file DB, no external service)"]
    async fn a_unique_column_is_added_and_dropped() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("add.db").display());
        let pool = SqlitePool::builder()
            .url(&url)
            .build()
            .await
            .expect("open sqlite");
        let eng = SqliteRawEngine::new(pool);
        let schema = |field: &str| {
            let text = format!("model T {{\n  id Int @id\n  {field}\n  @@map(\"sq_add\")\n}}\n");
            prax_schema::parse_schema(&text).unwrap()
        };
        let run = async |sql: &str| {
            for stmt in sql.split(';').filter(|s| !s.trim().is_empty()) {
                eng.raw_sql_execute(stmt, &[])
                    .await
                    .unwrap_or_else(|e| panic!("{e}: {stmt}"));
            }
        };
        let migrate = async |target: &prax_schema::Schema| {
            let opts = IntrospectionOptions {
                table_filter: Some("sq_add*".to_string()),
                ..Default::default()
            };
            let db = introspect_database("sqlite", &url, &opts)
                .await
                .expect("introspect");
            let source = schema_from_database(&db, IntrospectionConfig::default())
                .expect("map")
                .schema;
            let diff = SchemaDiffer::new(target.clone())
                .with_source(source)
                .with_backend(prax_migrate::SqlBackend::Sqlite)
                .diff()
                .expect("diff");
            prax_migrate::check_sqlite_column_drops(&diff).expect("the drop is allowed");
            prax_migrate::SqliteGenerator.generate(&diff)
        };
        let (plain, unique) = (schema(""), schema("code Int? @unique"));
        run(&migrate(&plain).await.up).await;
        run("INSERT INTO sq_add (id) VALUES (1); INSERT INTO sq_add (id) VALUES (2)").await;
        let added = migrate(&unique).await;
        run(&added.up).await;
        assert_eq!(migrate(&unique).await.up, "");
        run(&added.down).await;
        assert_eq!(migrate(&plain).await.up, "");
        run(&added.up).await;
        run("UPDATE sq_add SET code = 1 WHERE id = 1").await;
        assert!(
            eng.raw_sql_execute("UPDATE sq_add SET code = 1 WHERE id = 2", &[])
                .await
                .is_err()
        );
        run(&migrate(&plain).await.up).await;
        assert_eq!(migrate(&plain).await.up, "");
    }

    /// A `@@unique` of CREATE TABLE is a constraint SQLite cannot drop:
    /// removing it, or giving it an order, is refused. Its name, which
    /// SQLite does not report, is no difference.
    #[tokio::test]
    #[ignore = "requires PRAX_E2E (uses a temp file DB, no external service)"]
    async fn a_unique_constraint_is_kept_or_refused() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("uq.db").display());
        let pool = SqlitePool::builder()
            .url(&url)
            .build()
            .await
            .expect("open sqlite");
        let eng = SqliteRawEngine::new(pool);
        let schema = |unique: &str| {
            let text = format!(
                "model Doc {{\n  id Int @id @auto\n  a Int\n  b Int\n  {unique}\n  \
                 @@map(\"sq_uq\")\n}}\n"
            );
            prax_schema::parse_schema(&text).unwrap()
        };
        let backend = prax_migrate::SqlBackend::Sqlite;
        let plain = "@@unique([a, b], map: \"sq_uq_ab\")";
        let create = SchemaDiffer::new(schema(plain))
            .with_backend(backend)
            .diff()
            .expect("diff");
        for stmt in prax_migrate::SqliteGenerator
            .generate(&create)
            .up
            .split(';')
        {
            if !stmt.trim().is_empty() {
                eng.raw_sql_execute(stmt, &[]).await.expect("ddl");
            }
        }
        let opts = IntrospectionOptions {
            table_filter: Some("sq_uq*".to_string()),
            ..Default::default()
        };
        let db = introspect_database("sqlite", &url, &opts)
            .await
            .expect("introspect");
        let source = schema_from_database(&db, IntrospectionConfig::default())
            .expect("map")
            .schema;
        let diff = |unique: &str| {
            SchemaDiffer::new(schema(unique))
                .with_source(source.clone())
                .with_backend(backend)
                .diff()
        };
        let same = diff(plain).expect("diff");
        assert!(same.is_empty(), "{}", same.summary());
        for unique in ["", "@@unique([a, b(sort: Desc)], map: \"sq_uq_ab\")"] {
            let error = diff(unique).expect_err("refused").to_string();
            assert!(error.contains("rebuild the table"), "{error}");
        }
    }

    /// A NOT NULL column without a default is added to an empty table, as
    /// on PostgreSQL. SQLite refuses it on a table with rows, which the
    /// migration warns about.
    #[tokio::test]
    #[ignore = "requires PRAX_E2E (uses a temp file DB, no external service)"]
    async fn a_required_column_is_added_to_an_empty_table() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("nn.db").display());
        let pool = SqlitePool::builder()
            .url(&url)
            .build()
            .await
            .expect("open sqlite");
        let eng = SqliteRawEngine::new(pool);
        let migrate = async |fields: &[&str]| {
            let db = introspect_database("sqlite", &url, &IntrospectionOptions::default())
                .await
                .expect("introspect");
            let source = schema_from_database(&db, IntrospectionConfig::default())
                .expect("map")
                .schema;
            let target = prax_schema::parse_schema(&sized_schema("sq_nn", fields)).unwrap();
            let diff = SchemaDiffer::new(target)
                .with_source(source)
                .with_backend(prax_migrate::SqlBackend::Sqlite)
                .diff()
                .expect("diff");
            prax_migrate::SqliteGenerator.generate(&diff)
        };
        let run = async |sql: &str| eng.raw_sql_execute(sql, &[]).await;
        run(&migrate(&[]).await.up).await.expect("create");
        let added = migrate(&["a Int"]).await;
        run(&added.up).await.expect("the table is empty");
        assert_eq!(migrate(&["a Int"]).await.up, "");
        run(&added.down).await.expect("down");

        run("INSERT INTO sq_nn (id) VALUES (1)").await.expect("row");
        let refused = run(&added.up).await.expect_err("the table has a row");
        let refused = refused.to_string();
        assert!(refused.contains("NOT NULL column"), "{refused}");
        let [warning] = &added.warnings[..] else {
            panic!("{:?}", added.warnings);
        };
        assert!(warning.contains("has rows"), "{warning}");
        // What the warning says to do.
        for field in ["b Int @default(1)", "c Int?"] {
            let added = migrate(&[field]).await;
            assert!(added.warnings.is_empty(), "{:?}", added.warnings);
            run(&added.up).await.expect(field);
            run(&added.down).await.expect("down");
        }
    }

    /// The `up` and warnings that give table `name` of the database at `url`
    /// the columns `fields`.
    async fn migration(url: &str, name: &str, fields: &[&str]) -> prax_migrate::MigrationSql {
        let db = introspect_database("sqlite", url, &IntrospectionOptions::default())
            .await
            .expect("introspect");
        let source = schema_from_database(&db, IntrospectionConfig::default())
            .expect("map")
            .schema;
        let target = prax_schema::validate_schema(&with_status(name, fields)).unwrap();
        let diff = SchemaDiffer::new(target)
            .with_source(source)
            .with_backend(prax_migrate::SqlBackend::Sqlite)
            .diff()
            .expect("diff");
        assert!(diff.warnings.is_empty(), "{:?}", diff.warnings);
        prax_migrate::SqliteGenerator.generate(&diff)
    }

    /// A `@db.*` type is read back as the column was declared: no change,
    /// and no warning of one. Another length still warns.
    #[tokio::test]
    #[ignore = "requires PRAX_E2E (uses a temp file DB, no external service)"]
    async fn sized_types_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("sized.db").display());
        let pool = SqlitePool::builder().url(&url).build().await.expect("open");
        let eng = SqliteRawEngine::new(pool);
        let fields = [
            "a String @db.VarChar(64)",
            "b Decimal @db.Decimal(10, 2)",
            "c String @db.Char(8)",
            "d DateTime @db.Timestamp(3)",
            "e Int @db.SmallInt",
            "f Float @db.DoublePrecision",
            "g Bytes @db.VarBinary(16)",
            "h String @db.Text",
            "i Boolean @db.Boolean",
            "j String",
        ];
        let created = migration(&url, "sq_sized", &fields).await;
        eng.raw_sql_execute(&created.up, &[]).await.expect("create");
        let same = migration(&url, "sq_sized", &fields).await;
        assert_eq!((same.up.as_str(), same.warnings), ("", Vec::new()));
        let mut longer = fields;
        longer[0] = "a String @db.VarChar(65)";
        let longer = migration(&url, "sq_sized", &longer).await;
        assert_eq!(longer.warnings.len(), 1, "{:?}", longer.warnings);
    }

    /// A column whose default is not a constant is added to an empty table
    /// and refused on one with rows, which the migration warns about.
    #[tokio::test]
    #[ignore = "requires PRAX_E2E (uses a temp file DB, no external service)"]
    async fn a_column_with_a_computed_default_is_warned_about() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("dflt.db").display());
        let pool = SqlitePool::builder().url(&url).build().await.expect("open");
        let eng = SqliteRawEngine::new(pool);
        let run = async |sql: &str| eng.raw_sql_execute(sql, &[]).await;
        run("CREATE TABLE sq_dflt (id INTEGER NOT NULL PRIMARY KEY)")
            .await
            .expect("create");
        for rows in [false, true] {
            if rows {
                run("INSERT INTO sq_dflt VALUES (1)").await.expect("row");
            }
            for (field, constant) in [
                ("a DateTime @default(now())", false),
                ("a DateTime? @default(now())", false),
                ("a String @default(uuid())", false),
                ("a Int @default(dbgenerated(\"(1 + abs(-1))\"))", false),
                ("a Int @default(-1)", true),
                ("a Float @default(1.5)", true),
                ("a Boolean @default(true)", true),
                ("a String @default(\"now() (x)\")", true),
            ] {
                let added = migration(&url, "sq_dflt", &[field]).await;
                let result = run(&added.up).await;
                assert_eq!(result.is_ok(), constant || !rows, "{field}: {result:?}");
                let warned = added.warnings.iter().any(|w| w.contains("has rows"));
                assert_eq!(warned, !constant, "{field}: {:?}", added.warnings);
                if result.is_ok() {
                    run(&added.down).await.expect("down");
                }
            }
        }
    }

    /// An enum field is the text column it created, and a text column may
    /// become one.
    #[tokio::test]
    #[ignore = "requires PRAX_E2E (uses a temp file DB, no external service)"]
    async fn an_enum_is_text() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("enum.db").display());
        let pool = SqlitePool::builder().url(&url).build().await.expect("open");
        let eng = SqliteRawEngine::new(pool);
        let created = migration(&url, "sq_enum", &["a Status @default(Open)", "b String"]).await;
        eng.raw_sql_execute(&created.up, &[]).await.expect("create");
        for fields in [
            ["a Status @default(Open)", "b String"],
            ["a String @default(\"Open\")", "b Status"],
        ] {
            let same = migration(&url, "sq_enum", &fields).await;
            assert_eq!((same.up.as_str(), same.warnings), ("", Vec::new()));
        }
    }

    /// `Json` and lists, stored as text, are read back as declared.
    #[tokio::test]
    #[ignore = "requires PRAX_E2E (uses a temp file DB, no external service)"]
    async fn lists_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("file:{}", dir.path().join("list.db").display());
        let pool = SqlitePool::builder().url(&url).build().await.expect("open");
        let eng = SqliteRawEngine::new(pool);
        let fields = [
            "a String[]",
            "b Int[] @default([1, 2])",
            "c Status[]",
            "d Json",
            "e Status[] @default([Open])",
        ];
        let created = migration(&url, "sq_list", &fields).await;
        assert!(created.up.contains("DEFAULT '[1, 2]'"), "{}", created.up);
        eng.raw_sql_execute(&created.up, &[]).await.expect("create");
        let same = migration(&url, "sq_list", &fields).await;
        assert_eq!((same.up.as_str(), same.warnings), ("", Vec::new()));
    }

    /// A column is dropped with an index that keeps its name but loses it.
    #[tokio::test]
    #[ignore = "requires PRAX_E2E (uses a temp file DB, no external service)"]
    async fn a_column_of_a_changed_index_is_dropped() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("file:{}", dir.path().join("dropix.db").display());
        let pool = SqlitePool::builder().url(&url).build().await.expect("open");
        let eng = SqliteRawEngine::new(pool);
        for fields in [
            vec!["a Int", "b Int", "@@index([a, b], map: \"dropix_1\")"],
            vec!["a Int", "@@index([a], map: \"dropix_1\")"],
        ] {
            let up = migration(&url, "dropix", &fields).await.up;
            for stmt in up.split(";\n").filter(|s| !s.trim().is_empty()) {
                eng.raw_sql_execute(stmt, &[])
                    .await
                    .unwrap_or_else(|e| panic!("{e}: {stmt}"));
            }
            assert_eq!(migration(&url, "dropix", &fields).await.up, "");
        }
    }
}

// ============================================================================
// MSSQL
// ============================================================================

#[cfg(feature = "mssql")]
mod mssql {
    use super::*;
    use prax_mssql::MssqlPool;

    fn url() -> Option<String> {
        std::env::var("MSSQL_URL").ok()
    }

    /// Held by each test for as long as it runs, so that they take turns.
    /// Run at once they deadlock in SQL Server: one changes tables while
    /// another reads the catalog, and the server ends one of the two.
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn prax_v1() -> &'static str {
        r#"
        model User {
            id    BigInt @id
            email String @unique
            @@map("ms_rt_users")
        }
        model Post {
            id        BigInt @id
            title     String
            author_id BigInt
            author    User   @relation(fields: [author_id], references: [id], map: "ms_rt_posts_author_fk")
            @@map("ms_rt_posts")
        }
        "#
    }

    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn roundtrip_empty_and_delta() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let url = url().expect("MSSQL_URL required");
        let _serial = SERIAL.lock().await;
        let pool = MssqlPool::builder()
            .connection_string(url.clone())
            .build()
            .await
            .expect("connect mssql");
        {
            let mut conn = pool.get().await.expect("conn");
            // Drop child first, then parent.
            for stmt in [
                "IF OBJECT_ID('ms_rt_posts','U') IS NOT NULL DROP TABLE ms_rt_posts",
                "IF OBJECT_ID('ms_rt_users','U') IS NOT NULL DROP TABLE ms_rt_users",
                "CREATE TABLE ms_rt_users (id BIGINT PRIMARY KEY, email NVARCHAR(255) NOT NULL UNIQUE)",
                "CREATE TABLE ms_rt_posts (id BIGINT PRIMARY KEY, title NVARCHAR(MAX) NOT NULL, author_id BIGINT NOT NULL, \
                 CONSTRAINT ms_rt_posts_author_fk FOREIGN KEY (author_id) REFERENCES ms_rt_users (id))",
            ] {
                conn.execute(stmt, &[]).await.expect("seed ddl");
            }
        }

        let opts = IntrospectionOptions {
            schema: Some("dbo".to_string()),
            table_filter: Some("ms_rt_*".to_string()),
            ..Default::default()
        };
        let db = introspect_database("mssql", &url, &opts)
            .await
            .expect("introspect");
        let source = schema_from_database(&db, IntrospectionConfig::default())
            .expect("map")
            .schema;

        let empty = diff_against_source(prax_v1(), source.clone());
        assert!(
            empty.is_empty(),
            "expected empty diff, got: {}",
            empty.summary()
        );

        let v2 = r#"
        model User {
            id    BigInt  @id
            email String  @unique
            bio   String?
            @@map("ms_rt_users")
        }
        model Post {
            id        BigInt @id
            title     String
            author_id BigInt
            author    User   @relation(fields: [author_id], references: [id], map: "ms_rt_posts_author_fk")
            @@map("ms_rt_posts")
        }
        "#;
        let delta = diff_against_source(v2, source);
        assert!(delta.create_models.is_empty(), "no new tables");
        assert_eq!(delta.alter_models.len(), 1, "one altered model");
        assert_eq!(delta.alter_models[0].add_fields[0].column_name, "bio");
    }

    /// A `DESC` index column is created and read back as one.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn descending_index_columns_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let url = url().expect("MSSQL_URL required");
        let _serial = SERIAL.lock().await;
        let pool = MssqlPool::builder()
            .connection_string(url.clone())
            .build()
            .await
            .expect("connect mssql");
        let diff = create_descending("ms_desc", prax_migrate::SqlBackend::Mssql);
        let up = prax_migrate::MssqlGenerator.generate(&diff).up;
        {
            let mut conn = pool.get().await.expect("conn");
            conn.execute(
                "IF OBJECT_ID('ms_desc','U') IS NOT NULL DROP TABLE ms_desc",
                &[],
            )
            .await
            .expect("drop");
            // `GO` separates batches for the client; the server rejects it.
            for batch in up.split("\nGO\n").filter(|s| !s.trim().is_empty()) {
                conn.execute(batch, &[]).await.expect("ddl");
            }
        }
        let opts = IntrospectionOptions {
            schema: Some("dbo".to_string()),
            table_filter: Some("ms_desc*".to_string()),
            ..Default::default()
        };
        let db = introspect_database("mssql", &url, &opts)
            .await
            .expect("introspect");
        check_descending("ms_desc", &db);
        let mut conn = pool.get().await.expect("conn");
        conn.execute("DROP TABLE ms_desc", &[]).await.expect("drop");
    }

    /// Keys on SQL Server: a field's `@unique` is created, `String` columns
    /// in one can be indexed and referenced, the created tables diff empty,
    /// a unique a foreign key references is renamed, a unique column is
    /// dropped, and a multi-column `@@unique` reads back as the constraint
    /// it is, so the rollback of its removal restores one.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn unique_keys_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let url = url().expect("MSSQL_URL required");
        let _serial = SERIAL.lock().await;
        let pool = MssqlPool::builder()
            .connection_string(url.clone())
            .build()
            .await
            .expect("connect mssql");
        let backend = prax_migrate::SqlBackend::Mssql;
        let schema = |code: &str, email: &str, pair: &str| {
            prax_schema::parse_schema(&format!(
                "model Org {{\n  id Int @id\n  code String @unique{code}\n  {email}\n  \
                 a String\n  b Int\n  members Member[]\n  {pair}\n  \
                 @@map(\"ms_uq_org\")\n}}\n\
                 model Member {{\n  id Int @id\n  orgCode String\n  org Org \
                 @relation(fields: [orgCode], references: [code], map: \"ms_uq_member_org\")\n  \
                 @@map(\"ms_uq_member\")\n}}\n"
            ))
            .unwrap()
        };
        let run = async |sql: &str| {
            let mut conn = pool.get().await.expect("conn");
            for batch in sql.split("\nGO\n").filter(|s| !s.trim().is_empty()) {
                conn.execute(batch, &[])
                    .await
                    .unwrap_or_else(|e| panic!("{e}: {batch}"));
            }
        };
        let read = async || {
            let opts = IntrospectionOptions {
                schema: Some("dbo".to_string()),
                table_filter: Some("ms_uq_*".to_string()),
                ..Default::default()
            };
            let db = introspect_database("mssql", &url, &opts)
                .await
                .expect("introspect");
            schema_from_database(&db, IntrospectionConfig::default())
                .expect("map")
                .schema
        };
        let migrate = async |target: &prax_schema::Schema| {
            let diff = SchemaDiffer::new(target.clone())
                .with_source(read().await)
                .with_backend(backend)
                .diff()
                .expect("diff");
            prax_migrate::MssqlGenerator.generate(&diff)
        };
        let clean = "DROP TABLE IF EXISTS ms_uq_member\nGO\nDROP TABLE IF EXISTS ms_uq_org";
        run(clean).await;

        let email = "email String @unique";
        let pair = "@@unique([a, b], map: \"ms_uq_ab\")";
        let v1 = schema("", email, pair);
        let created = migrate(&v1).await;
        run(&created.up).await;
        assert_eq!(migrate(&v1).await.up, "");

        // Renamed while `ms_uq_member_org` references it, and back.
        let renamed = schema("(map: \"ms_uq_code\")", email, pair);
        let sql = migrate(&renamed).await;
        assert!(sql.up.contains("sp_rename"), "{}", sql.up);
        run(&sql.up).await;
        assert_eq!(migrate(&renamed).await.up, "");
        run(&sql.down).await;
        assert_eq!(migrate(&v1).await.up, "");

        // A removed pair comes back as the constraint it was.
        let sql = migrate(&schema("", email, "")).await;
        run(&sql.up).await;
        run(&sql.down).await;
        assert!(
            sql.down.contains("ADD CONSTRAINT [ms_uq_ab] UNIQUE"),
            "{}",
            sql.down
        );
        assert_eq!(migrate(&v1).await.up, "");

        // A unique column is dropped, and added again.
        let without = schema("", "", pair);
        run(&migrate(&without).await.up).await;
        assert_eq!(migrate(&without).await.up, "");
        run(&migrate(&v1).await.up).await;
        assert_eq!(migrate(&v1).await.up, "");
        run(clean).await;
    }

    /// Columns with a default, a UNIQUE constraint and both are added to a
    /// table with a row, rolled back, added again and dropped.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn columns_with_constraints_are_added_and_dropped() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let url = url().expect("MSSQL_URL required");
        let _serial = SERIAL.lock().await;
        let pool = MssqlPool::builder()
            .connection_string(url.clone())
            .build()
            .await
            .expect("connect mssql");
        let run = async |sql: &str| {
            let mut conn = pool.get().await.expect("conn");
            for batch in sql.split("\nGO\n").filter(|s| !s.trim().is_empty()) {
                conn.execute(batch, &[])
                    .await
                    .unwrap_or_else(|e| panic!("{e}: {batch}"));
            }
        };
        let schema = |fields: &str| {
            let text = format!("model T {{\n  id Int @id\n{fields}\n  @@map(\"ms_dc\")\n}}\n");
            prax_schema::parse_schema(&text).unwrap()
        };
        let read = async || {
            let opts = IntrospectionOptions {
                schema: Some("dbo".to_string()),
                table_filter: Some("ms_dc*".to_string()),
                ..Default::default()
            };
            let db = introspect_database("mssql", &url, &opts)
                .await
                .expect("introspect");
            schema_from_database(&db, IntrospectionConfig::default())
                .expect("map")
                .schema
        };
        let migrate = async |target: &prax_schema::Schema| {
            let diff = SchemaDiffer::new(target.clone())
                .with_source(read().await)
                .with_backend(prax_migrate::SqlBackend::Mssql)
                .diff()
                .expect("diff");
            prax_migrate::MssqlGenerator.generate(&diff)
        };
        run("DROP TABLE IF EXISTS ms_dc").await;
        let plain = schema("");
        let full = schema(
            "  a Int @default(1)\n  b Int? @unique\n  c Int @unique @default(3)\n  \
             s String @default(\"x\")",
        );
        run(&migrate(&plain).await.up).await;
        run("INSERT INTO ms_dc (id) VALUES (1)").await;
        let added = migrate(&full).await;
        run(&added.up).await;
        run(&added.down).await;
        assert_eq!(read().await.models["MsDc"].fields.len(), 1);
        run(&added.up).await;
        run(&migrate(&plain).await.up).await;
        assert_eq!(read().await.models["MsDc"].fields.len(), 1);
        run("DROP TABLE ms_dc").await;
    }

    /// A `@db.*` type's length and precision are read back: a schema with
    /// them diffs empty against the table it created.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn sized_types_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let url = url().expect("MSSQL_URL required");
        let _serial = SERIAL.lock().await;
        let pool = MssqlPool::builder()
            .connection_string(url.clone())
            .build()
            .await
            .expect("connect mssql");
        let run = async |sql: &str| {
            let mut conn = pool.get().await.expect("conn");
            conn.execute(sql, &[])
                .await
                .unwrap_or_else(|e| panic!("{e}: {sql}"));
        };
        let read = async || {
            let opts = IntrospectionOptions {
                schema: Some("dbo".to_string()),
                table_filter: Some("ms_sized*".to_string()),
                ..Default::default()
            };
            let db = introspect_database("mssql", &url, &opts)
                .await
                .expect("introspect");
            schema_from_database(&db, IntrospectionConfig::default())
                .expect("map")
                .schema
        };
        let schema =
            |fields: &[&str]| prax_schema::parse_schema(&sized_schema("ms_sized", fields)).unwrap();
        let migrate = async |target: &prax_schema::Schema| {
            let diff = SchemaDiffer::new(target.clone())
                .with_source(read().await)
                .with_backend(prax_migrate::SqlBackend::Mssql)
                .diff()
                .expect("diff");
            (
                prax_migrate::MssqlGenerator.generate(&diff).up,
                diff.warnings.clone(),
            )
        };
        run("DROP TABLE IF EXISTS ms_sized").await;
        let mut fields = vec![
            "a String @db.VarChar(64)",
            "b Decimal @db.Decimal(10, 2)",
            "c Time @db.Time(3)",
            "d String @db.VarChar(20)",
            "e String @db.Char(8)",
            "f Decimal @db.Decimal(12)",
            "g Bytes @db.Binary(16)",
            "h Bytes @db.VarBinary(32)",
            "i Int @db.SmallInt",
            "j Int @db.TinyInt",
            "k Float @db.Real",
            "l String @unique @db.VarChar(40)",
            "m String",
            "n String @db.NVarChar(20)",
            "o DateTime @db.DateTime2",
            "u DateTime @db.DateTime2(3)",
            "p String @db.NVarChar",
            "q Decimal @db.Money",
            "r String @db.Xml",
            "s String @unique @db.NVarChar(50)",
            "t Decimal",
        ];
        let created = migrate(&schema(&fields)).await.0;
        assert!(created.contains("[u] DATETIME2(3) NOT NULL"), "{created}");
        run(&created).await;
        let (up, warnings) = migrate(&schema(&fields)).await;
        assert_eq!((up.as_str(), warnings), ("", Vec::new()));

        // Another length, precision or nullability is one change, made once.
        for (i, field, change) in [
            (
                0,
                "a String @db.VarChar(128)",
                "ALTER TABLE [ms_sized] ALTER COLUMN [a] VARCHAR(128) NOT NULL;",
            ),
            (
                1,
                "b Decimal @db.Decimal(12, 4)",
                "ALTER TABLE [ms_sized] ALTER COLUMN [b] DECIMAL(12, 4) NOT NULL;",
            ),
            (
                2,
                "c Time @db.Time(6)",
                "ALTER TABLE [ms_sized] ALTER COLUMN [c] TIME(6) NOT NULL;",
            ),
            (
                3,
                "d String? @db.VarChar(20)",
                "ALTER TABLE [ms_sized] ALTER COLUMN [d] varchar(20) NULL;",
            ),
        ] {
            fields[i] = field;
            let (up, _) = migrate(&schema(&fields)).await;
            assert_eq!(up, change, "{field}");
            run(&up).await;
            assert_eq!(migrate(&schema(&fields)).await.0, "", "{field}");
        }

        // A plain `String` accepts the column at any length, as before.
        fields[0] = "a String";
        assert_eq!(migrate(&schema(&fields)).await.0, "");
        run("DROP TABLE ms_sized").await;
    }

    /// Only the nullability of a column without a `@db.*` type changes: its
    /// type and collation are kept.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn nullability_alone_is_changed() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let url = url().expect("MSSQL_URL required");
        let _serial = SERIAL.lock().await;
        let pool = MssqlPool::builder()
            .connection_string(url.clone())
            .build()
            .await
            .expect("connect mssql");
        let run = async |sql: &str| {
            let mut conn = pool.get().await.expect("conn");
            for batch in sql.split("\nGO\n").filter(|s| !s.trim().is_empty()) {
                conn.execute(batch, &[])
                    .await
                    .unwrap_or_else(|e| panic!("{e}: {batch}"));
            }
        };
        let up = async |fields: &[&str]| {
            let opts = IntrospectionOptions {
                schema: Some("dbo".to_string()),
                table_filter: Some("ms_null".to_string()),
                ..Default::default()
            };
            let db = introspect_database("mssql", &url, &opts)
                .await
                .expect("introspect");
            let source = schema_from_database(&db, IntrospectionConfig::default())
                .expect("map")
                .schema;
            let target = prax_schema::parse_schema(&sized_schema("ms_null", fields)).unwrap();
            let diff = SchemaDiffer::new(target)
                .with_source(source)
                .with_backend(prax_migrate::SqlBackend::Mssql)
                .diff()
                .expect("diff");
            prax_migrate::MssqlGenerator.generate(&diff).up
        };
        run("DROP TABLE IF EXISTS ms_null").await;
        run("CREATE TABLE ms_null (id INT NOT NULL PRIMARY KEY, \
             a NVARCHAR(40) COLLATE Latin1_General_BIN2 NOT NULL, b INT NOT NULL, \
             c NVARCHAR(MAX) NOT NULL)")
        .await;
        let required = ["a String", "b Int", "c String"];
        let optional = ["a String?", "b Int?", "c String?"];
        assert_eq!(up(&required).await, "");
        for fields in [optional, required] {
            let sql = up(&fields).await;
            assert!(
                sql.contains("[a] nvarchar(40) COLLATE Latin1_General_BIN2")
                    && sql.contains("[b] int")
                    && sql.contains("[c] nvarchar(max)"),
                "{sql}"
            );
            run(&sql).await;
            assert_eq!(up(&fields).await, "");
        }
        run("INSERT INTO ms_null (id, a, b, c) VALUES (1, 'a', 1, 'c')").await;
        run("DROP TABLE ms_null").await;
    }

    /// What SQL Server refuses to change a column under, and a schema does
    /// not say all of, is named in a warning, which comes whenever the
    /// change fails and never else.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn a_refused_change_is_warned_about() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("ms_dep").await;
        let clean = "DROP VIEW IF EXISTS ms_dep_v\nGO\nDROP TABLE IF EXISTS ms_dep_f\nGO\n\
                     DROP TABLE IF EXISTS ms_dep\nGO\nDROP TABLE IF EXISTS ms_dep_p";
        let index = "@@index([a], map: \"x\")";
        // Fields of the model, and another model.
        let parent = "p P? @relation(fields: [a], references: [a], map: \"x\")|\
                      model P {\n  a String @id @db.VarChar(20)\n  s Sized[]\n  \
                      @@map(\"ms_dep_p\")\n}\n";
        let child = "f F[]\n  @@unique([a], map: \"ms_dep_u\")|\
                     model F {\n  id Int @id\n  a String? @db.VarChar(20)\n  s Sized? \
                     @relation(fields: [a], references: [a], map: \"x\")\n  \
                     @@map(\"ms_dep_f\")\n}\n";
        for (what, declared, setup) in [
            ("", "", ""),
            (
                "index",
                "@@index([b], map: \"x\")",
                "CREATE INDEX x ON ms_dep (b) INCLUDE (a)",
            ),
            ("index", index, "CREATE CLUSTERED INDEX x ON ms_dep (a)"),
            (
                "index",
                index,
                "CREATE INDEX x ON ms_dep (a) WITH (DATA_COMPRESSION = PAGE)",
            ),
            ("statistics", "", "CREATE STATISTICS x ON ms_dep (a)"),
            (
                "check",
                "",
                "ALTER TABLE ms_dep ADD CONSTRAINT x CHECK (a <> 'z')",
            ),
            (
                "expression",
                "x String? @db.VarChar(21)",
                "ALTER TABLE ms_dep ADD x AS (a + 'b')",
            ),
            // One the migration drops is not in the way.
            ("", "", "ALTER TABLE ms_dep ADD x AS (a + 'b')"),
            (
                "expression",
                "",
                "EXEC('CREATE VIEW ms_dep_v WITH SCHEMABINDING AS SELECT a FROM dbo.ms_dep')",
            ),
            (
                "foreign key",
                parent,
                "CREATE TABLE ms_dep_p (a VARCHAR(20) PRIMARY KEY)\nGO\n\
                 ALTER TABLE ms_dep ADD CONSTRAINT x FOREIGN KEY (a) REFERENCES ms_dep_p (a)",
            ),
            (
                "referencing foreign key",
                child,
                "ALTER TABLE ms_dep ADD CONSTRAINT ms_dep_u UNIQUE (a)\nGO\n\
                 CREATE TABLE ms_dep_f (id INT NOT NULL PRIMARY KEY, a VARCHAR(20) \
                 CONSTRAINT x REFERENCES ms_dep (a))",
            ),
        ] {
            for (null, field) in [
                ("NOT NULL", "a String? @db.VarChar(20)"),
                ("NULL", "a String @db.VarChar(20)"),
                ("NOT NULL", "a String @db.VarChar(40)"),
                ("NOT NULL", "a String @db.VarChar(10)"),
                ("NOT NULL", "a String @db.NVarChar(20)"),
            ] {
                table.run(clean).await;
                table
                    .run(&format!(
                        "CREATE TABLE ms_dep (id INT NOT NULL CONSTRAINT ms_dep_pk PRIMARY KEY \
                         NONCLUSTERED, a VARCHAR(20) {null}, b INT NULL)\nGO\n{setup}"
                    ))
                    .await;
                let opts = IntrospectionOptions {
                    schema: Some("dbo".to_string()),
                    table_filter: Some("ms_dep*".to_string()),
                    ..Default::default()
                };
                let read = introspect_database("mssql", &table.url, &opts).await;
                let source =
                    schema_from_database(&read.expect("read"), IntrospectionConfig::default());
                let (declared, other) = declared.split_once('|').unwrap_or((declared, ""));
                let target = sized_schema("ms_dep", &[field, "b Int?", declared]) + other;
                let diff = SchemaDiffer::new(prax_schema::parse_schema(&target).unwrap())
                    .with_source(source.expect("map").schema)
                    .with_backend(prax_migrate::SqlBackend::Mssql)
                    .diff()
                    .expect("diff");
                let up = prax_migrate::MssqlGenerator.generate(&diff).up;
                let mut conn = table.pool.get().await.expect("conn");
                let mut refused = false;
                for batch in up.split("\nGO\n").filter(|b| !b.trim().is_empty()) {
                    refused |= conn.execute(batch, &[]).await.is_err();
                }
                let case = format!("{what} {null} {field}: {:?}\n{up}", diff.warnings);
                assert_eq!(refused, !diff.warnings.is_empty(), "{case}");
                if refused {
                    assert!(diff.warnings[0].contains(&format!("{what} \"")), "{case}");
                }
            }
        }
        // The primary key itself.
        table.run(clean).await;
        table.migrate(&[]).await;
        let source = schema_from_database(&table.read().await, IntrospectionConfig::default());
        let target = sized_schema("ms_dep", &[]).replace("id Int", "id BigInt");
        let diff = SchemaDiffer::new(prax_schema::parse_schema(&target).unwrap())
            .with_source(source.expect("map").schema)
            .with_backend(prax_migrate::SqlBackend::Mssql)
            .diff()
            .expect("diff");
        assert!(
            diff.warnings[0].contains("primary key \""),
            "{:?}",
            diff.warnings
        );
        let up = prax_migrate::MssqlGenerator.generate(&diff).up;
        let mut conn = table.pool.get().await.expect("conn");
        assert!(conn.execute(&up, &[]).await.is_err(), "{up}");
        drop(conn);
        table.run(clean).await;
    }

    /// One table of a live database, migrated to one schema after another.
    struct Table {
        url: String,
        pool: MssqlPool,
        name: &'static str,
        /// The tables read: this one, unless told otherwise.
        filter: String,
        /// The test's turn, kept until the table is dropped.
        _serial: tokio::sync::MutexGuard<'static, ()>,
    }

    impl Table {
        /// The table `name`, not there yet.
        async fn new(name: &'static str) -> Self {
            let url = url().expect("MSSQL_URL required");
            let serial = SERIAL.lock().await;
            let pool = MssqlPool::builder()
                .connection_string(url.clone())
                .build()
                .await
                .expect("connect mssql");
            let table = Self {
                url,
                pool,
                name,
                filter: name.to_string(),
                _serial: serial,
            };
            table.run(&format!("DROP TABLE IF EXISTS {name}")).await;
            table
        }

        async fn run(&self, sql: &str) {
            let mut conn = self.pool.get().await.expect("conn");
            for batch in sql.split("\nGO\n").filter(|s| !s.trim().is_empty()) {
                conn.execute(batch, &[])
                    .await
                    .unwrap_or_else(|e| panic!("{e}: {batch}"));
            }
        }

        async fn read(&self) -> prax_query::introspection::DatabaseSchema {
            let opts = IntrospectionOptions {
                schema: Some("dbo".to_string()),
                table_filter: Some(self.filter.clone()),
                ..Default::default()
            };
            introspect_database("mssql", &self.url, &opts)
                .await
                .expect("introspect")
        }

        /// The `up` that makes the table the one of `schema`.
        async fn up_to(&self, schema: &str) -> String {
            let source = schema_from_database(&self.read().await, IntrospectionConfig::default())
                .expect("map")
                .schema;
            let diff = SchemaDiffer::new(prax_schema::validate_schema(schema).unwrap())
                .with_source(source)
                .with_backend(prax_migrate::SqlBackend::Mssql)
                .diff()
                .expect("diff");
            assert!(diff.warnings.is_empty(), "{:?}", diff.warnings);
            prax_migrate::MssqlGenerator.generate(&diff).up
        }

        /// Migrate to `fields`, once: the next diff is empty.
        async fn migrate(&self, fields: &[&str]) -> String {
            let schema = with_status(self.name, fields);
            let up = self.up_to(&schema).await;
            self.run(&up).await;
            assert_eq!(self.up_to(&schema).await, "", "after {up}");
            up
        }

        /// The value of the query `sql`, one string.
        async fn value(&self, sql: &str) -> String {
            let mut conn = self.pool.get().await.expect("conn");
            let rows = conn.query(sql, &[]).await.expect("query");
            rows[0].get::<&str, _>(0).unwrap_or("NULL").to_string()
        }
    }

    /// Every kind of default is read back as the one the schema gives, set
    /// and removed on its own, and pulled as one the same table is made of.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn defaults_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("ms_dflt").await;
        let mut fields = vec![
            "a String @default(\"x\")",
            "b String @default(\"it's (b)\")",
            "c String @default(\"5\")",
            "d String @default(\"\")",
            "e Int @default(-5)",
            "f Float @default(1.5)",
            "g Decimal @default(2.5) @db.Decimal(10, 2)",
            "h Boolean @default(true)",
            "i Boolean @default(false)",
            "j DateTime @default(now())",
            "k String @default(uuid())",
            "l DateTime @default(dbgenerated(\"dateadd(day, 1, getdate())\"))",
            "m Status @default(Open)",
        ];
        let created = table.up_to(&with_status("ms_dflt", &fields)).await;
        table.run(&created).await;
        // The server spells an expression its own way, and the schema has to.
        fields[11] = "l DateTime @default(dbgenerated(\"dateadd(day,(1),getdate())\"))";
        assert_eq!(table.migrate(&fields).await, "");
        table.run("INSERT INTO ms_dflt (id) VALUES (1)").await;
        let row =
            "SELECT CONCAT(a, '|', b, '|', c, '|', d, '|', e, '|', h, i, '|', m) FROM ms_dflt";
        assert_eq!(table.value(row).await, "x|it's (b)|5||-5|10|Open");
        let pulled = prax_query::introspection::generate_prax_schema(&table.read().await);
        assert_eq!(table.up_to(&pulled).await, "", "{pulled}");

        for (i, field) in [
            (0, "a String? @default(\"x\")"),
            (0, "a String @default(\"x\")"),
            (0, "a String @default(\"y\")"),
            (0, "a String"),
            (4, "e Int? @default(-5)"),
            (7, "h Boolean @default(false)"),
            (9, "j DateTime? @default(now())"),
            (10, "k String"),
        ] {
            let before = fields[i];
            fields[i] = field;
            let up = table.migrate(&fields).await;
            assert!(!up.is_empty(), "{field}");
            // A change of nullability leaves the default be.
            if before.replace('?', "") == field.replace('?', "") {
                assert!(!up.contains("DROP CONSTRAINT"), "{up}");
            }
        }
        table
            .run("INSERT INTO ms_dflt (id, a, k) VALUES (2, 'a', 'k')")
            .await;
        let row = "SELECT CONCAT(e, '|', IIF(j IS NULL, 'null', 'set')) FROM ms_dflt WHERE id = 2";
        assert_eq!(table.value(row).await, "-5|set");
        table.run("DROP TABLE ms_dflt").await;
    }

    /// Another length keeps the column's collation, and another type its
    /// default, which SQL Server refuses to change the type under.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn a_type_change_keeps_the_collation() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("ms_keep").await;
        table
            .run(
                "CREATE TABLE ms_keep (id INT NOT NULL PRIMARY KEY, \
                 a NVARCHAR(40) COLLATE Latin1_General_BIN2 NOT NULL, \
                 b NVARCHAR(40) COLLATE Latin1_General_BIN2 NULL, \
                 c INT NOT NULL DEFAULT 5)",
            )
            .await;
        table
            .migrate(&[
                "a String @db.NVarChar(80)",
                "b Int?",
                "c BigInt @default(5)",
            ])
            .await;
        let collation = "SELECT collation_name FROM sys.columns \
                         WHERE object_id = OBJECT_ID('ms_keep') AND name = 'a'";
        assert_eq!(table.value(collation).await, "Latin1_General_BIN2");
        table
            .run("INSERT INTO ms_keep (id, a) VALUES (1, 'a')")
            .await;
        let c = "SELECT CAST(c AS NVARCHAR(9)) FROM ms_keep";
        assert_eq!(table.value(c).await, "5");
        table.run("DROP TABLE ms_keep").await;
    }

    /// An enum field is the text column it created, and a text column may
    /// become one.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn an_enum_is_text() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("ms_enum").await;
        table.migrate(&["a Status", "b String", "c Int?"]).await;
        assert_eq!(table.migrate(&["a String", "b Status", "c Int?"]).await, "");
        table.migrate(&["a Status", "b Status", "c Status?"]).await;
        table
            .run("INSERT INTO ms_enum VALUES (1, 'Open', 'Open', 'Closed')")
            .await;
        table.run("DROP TABLE ms_enum").await;
    }

    /// `Json` and lists, stored as text, and a number too large for an
    /// `INT` are read back as declared.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn lists_and_large_numbers_round_trip() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("ms_list").await;
        let mut fields = vec![
            "a String[]",
            "b Int[]",
            "c Status[]",
            "d Json",
            "e Json?",
            "f BigInt @default(9007199254740993)",
            "g BigInt @default(-9007199254740993)",
            "h DateTime @default(\"2020-01-01\")",
            "i String[] @default([\"a\", \"it's\"])",
            "j Json @default(\"{}\")",
            "k String @default(\"5.\")",
            "l Decimal @default(1.5) @db.Decimal(10, 4)",
        ];
        table.migrate(&fields).await;
        let pulled = prax_query::introspection::generate_prax_schema(&table.read().await);
        assert!(pulled.contains("@default(9007199254740993)"), "{pulled}");
        assert_eq!(table.up_to(&pulled).await, "", "{pulled}");
        fields[3] = "d Json?";
        assert!(!table.migrate(&fields).await.is_empty());
        table.run("DROP TABLE ms_list").await;
    }

    /// A column is dropped with an index that keeps its name but loses it.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn a_column_of_a_changed_index_is_dropped() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("ms_dropix").await;
        table
            .migrate(&[
                "a Int",
                "b Int",
                "@@index([a, b], map: \"ms_dropix_1\")",
                "@@index([b], map: \"ms_dropix_2\")",
            ])
            .await;
        table
            .migrate(&[
                "a Int",
                "c Int?",
                "@@index([a], map: \"ms_dropix_1\")",
                "@@index([c], map: \"ms_dropix_2\")",
            ])
            .await;
        table.run("DROP TABLE ms_dropix").await;
    }

    /// A change SQL Server refuses leaves the table as it was, its indexes
    /// and primary key too, and works once what is in the way is gone.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn a_failed_change_keeps_the_indexes() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("ms_fail").await;
        let names = "SELECT STRING_AGG(CONCAT(name, is_unique, is_unique_constraint), ',') \
                     WITHIN GROUP (ORDER BY name) FROM sys.indexes \
                     WHERE object_id = OBJECT_ID('ms_fail')";
        let unique = "CONSTRAINT ms_fail_a_key UNIQUE (a)";
        for (case, stops) in [
            (
                format!("a VARCHAR(20) NOT NULL CONSTRAINT ms_fail_c CHECK (a <> 'q'), {unique}"),
                "id Int @id",
                "a String @unique @db.NVarChar(20)",
                "ALTER TABLE ms_fail DROP CONSTRAINT ms_fail_c",
            ),
            (
                format!("a INT NULL, {unique}"),
                "id Int @id",
                "a Int @unique @default(3)",
                "UPDATE ms_fail SET a = id",
            ),
            // The new index is refused: the values are not unique.
            (
                "a INT NOT NULL, b INT NOT NULL DEFAULT 1, CONSTRAINT x UNIQUE (a, b)".to_string(),
                "id Int @id",
                "a Int\n  b Int @default(2)\n  @@unique([b], map: \"x\")",
                "DELETE FROM ms_fail WHERE id = 2",
            ),
            (
                format!("a INT NOT NULL, {unique}"),
                "id Int",
                "a Int @unique\n  n Int? @id",
                "",
            ),
        ]
        .into_iter()
        .flat_map(|case| [(case.clone(), true), (case, false)])
        {
            let (create, id, field, undo) = case;
            table.run("DROP TABLE IF EXISTS ms_fail").await;
            table
                .run(&format!(
                    "CREATE TABLE ms_fail (id INT NOT NULL CONSTRAINT ms_fail_pk PRIMARY KEY, \
                     {create})\nGO\nINSERT INTO ms_fail (id, a) VALUES (1, NULLIF(2, \
                     COLUMNPROPERTY(OBJECT_ID('ms_fail'), 'a', 'AllowsNull') * 2)), (2, 3)"
                ))
                .await;
            let schema = format!("model T {{\n  {id}\n  {field}\n  @@map(\"ms_fail\")\n}}\n");
            let before = table.value(names).await;
            let source = schema_from_database(&table.read().await, IntrospectionConfig::default());
            let Ok(diff) = SchemaDiffer::new(prax_schema::parse_schema(&schema).unwrap())
                .with_source(source.expect("map").schema)
                .with_backend(prax_migrate::SqlBackend::Mssql)
                .diff()
            else {
                panic!("{schema}");
            };
            let up = prax_migrate::MssqlGenerator.generate(&diff).up;
            // `sqlcmd` goes on after an error, unless it is told not to.
            let mut conn = table.pool.get().await.expect("conn");
            let mut failed = false;
            for batch in up.split("\nGO\n").filter(|b| !b.trim().is_empty()) {
                if !(failed && stops) {
                    failed |= conn.execute(batch, &[]).await.is_err();
                }
            }
            drop(conn);
            if undo.is_empty() {
                // A nullable column made the primary key.
                assert!(failed, "{up}");
                assert_eq!(table.value(names).await, before, "{up}");
                continue;
            }
            assert!(failed, "{up}");
            assert_eq!(table.value(names).await, before, "{up}");
            table.run(undo).await;
            table.run(&up).await;
            assert_eq!(table.up_to(&schema).await, "", "{up}");
        }
        table.run("DROP TABLE ms_fail").await;
    }

    /// A change SQL Server refuses leaves every table as it was, its foreign
    /// keys and defaults too, and the same migration runs once what was in
    /// its way is gone.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn a_failed_change_undoes_the_others() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let mut table = Table::new("ms_undo").await;
        table.filter = "ms_undo*".to_string();
        let clean = "DROP TABLE IF EXISTS ms_undo;\nDROP TABLE IF EXISTS ms_undo_a;\n\
                     DROP TABLE IF EXISTS ms_undo_n;";
        let state = "SELECT CONCAT((SELECT STRING_AGG(CONCAT(t.name, '.', c.name, ' ', y.name, \
                     c.is_nullable, d.definition), ', ') WITHIN GROUP (ORDER BY t.name, c.name) \
                     FROM sys.tables t JOIN sys.columns c ON c.object_id = t.object_id \
                     JOIN sys.types y ON y.user_type_id = c.user_type_id \
                     LEFT JOIN sys.default_constraints d ON d.object_id = c.default_object_id \
                     WHERE t.name LIKE 'ms_undo%'), '; ', \
                     (SELECT STRING_AGG(CONCAT(name, delete_referential_action), ', ') \
                     WITHIN GROUP (ORDER BY name) FROM sys.foreign_keys \
                     WHERE name LIKE '%ms_undo%'), '; ', \
                     (SELECT STRING_AGG(name, ', ') WITHIN GROUP (ORDER BY name) \
                     FROM sys.indexes WHERE name LIKE 'ms_undo_i%'))";
        let relation = |rest: &str| {
            format!("u U @relation(fields: [uId], references: [id]{rest}, map: \"ms_undo_f\")")
        };
        let set = "UPDATE ms_undo SET a = 1";
        let mut wrong = Vec::new();
        for (name, column, u, t, more, undo) in [
            (
                "a foreign key changes",
                "a INT NULL",
                "",
                format!("a Int\n  {}", relation(", onDelete: Cascade")),
                "",
                set,
            ),
            (
                "a column with a default changes",
                "a INT NULL DEFAULT 5",
                "",
                format!("a BigInt @default(5)\n  {}", relation("")),
                "",
                set,
            ),
            (
                "a column with a default goes",
                "a INT NOT NULL DEFAULT 5 CONSTRAINT ms_undo_c CHECK (a > 0)",
                "",
                relation(""),
                "",
                "ALTER TABLE ms_undo DROP CONSTRAINT ms_undo_c",
            ),
            (
                "an index goes",
                "a INT NULL, INDEX ms_undo_i (uId)",
                "",
                format!("a Int\n  {}", relation("")),
                "",
                set,
            ),
            (
                "another table gets a column",
                "a INT NULL",
                "z Int @default(1)\n  y String? @db.VarChar(9)",
                format!("a Int\n  {}", relation(", onDelete: Cascade")),
                "",
                set,
            ),
            (
                "a table is created",
                "a INT NULL",
                "",
                format!(
                    "a Int\n  b Int?\n  g Int? @generated(\"b * 2\") @stored\n  {}\n  \
                     n N? @relation(fields: [b], references: [id], map: \"ms_undo_g\")\n  \
                     @@index([b, a])",
                    relation("")
                ),
                "model N {\n  id Int @id\n  c Int @default(2)\n  t T[]\n  \
                 @@index([c])\n  @@map(\"ms_undo_n\")\n}\n",
                set,
            ),
        ]
        .into_iter()
        .flat_map(|case| [(case.clone(), true), (case, false)])
        .map(|(case, stops)| {
            (
                format!("{} {stops}", case.0),
                case.1,
                case.2,
                case.3,
                case.4,
                case.5,
            )
        }) {
            table.run(clean).await;
            table
                .run(&format!(
                    "CREATE TABLE ms_undo_a (id INT NOT NULL PRIMARY KEY);\n\
                     CREATE TABLE ms_undo (id INT NOT NULL PRIMARY KEY, uId INT NOT NULL \
                     CONSTRAINT ms_undo_f REFERENCES ms_undo_a (id), {column});\n\
                     INSERT INTO ms_undo_a VALUES (1);\n\
                     INSERT INTO ms_undo VALUES (1, 1, NULLIF(1, \
                     COLUMNPROPERTY(OBJECT_ID('ms_undo'), 'a', 'AllowsNull')))"
                ))
                .await;
            let schema = format!(
                "model U {{\n  id Int @id\n  {u}\n  t T[]\n  @@map(\"ms_undo_a\")\n}}\n\
                 model T {{\n  id Int @id\n  uId Int\n  {t}\n  @@map(\"ms_undo\")\n}}\n{more}"
            );
            let before = table.value(state).await;
            let source = schema_from_database(&table.read().await, IntrospectionConfig::default());
            let diff = SchemaDiffer::new(prax_schema::validate_schema(&schema).unwrap())
                .with_source(source.expect("map").schema)
                .with_backend(prax_migrate::SqlBackend::Mssql)
                .diff()
                .expect("diff");
            let up = prax_migrate::MssqlGenerator.generate(&diff).up;
            // `sqlcmd` goes on after an error, unless it is told not to.
            let stops = name.ends_with("true");
            let mut failed = false;
            {
                let mut conn = table.pool.get().await.expect("conn");
                for batch in up.split("\nGO\n").filter(|b| !b.trim().is_empty()) {
                    if !(failed && stops) {
                        failed |= conn.execute(batch, &[]).await.is_err();
                    }
                }
            }
            assert!(failed, "{name}: {up}");
            let after = table.value(state).await;
            if after != before {
                wrong.push(format!("{name}: {before}\n -> {after}"));
            }
            table.run(undo).await;
            let mut conn = table.pool.get().await.expect("conn");
            for batch in up.split("\nGO\n").filter(|b| !b.trim().is_empty()) {
                if let Err(e) = conn.execute(batch, &[]).await {
                    wrong.push(format!("{name}, again: {e}"));
                    break;
                }
            }
            drop(conn);
            if !wrong.iter().any(|w| w.starts_with(&name)) {
                assert_eq!(table.up_to(&schema).await, "", "{name}: {up}");
            }
        }
        table.run(clean).await;
        assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    }

    /// A default that holds the name of a variable prax uses is kept as it
    /// is, in a transaction too.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn a_default_with_a_variable_is_kept() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("ms_dvar").await;
        let field = "a String @default(\"it's @prax_drop_default, @prax_drop_pk\")";
        table
            .migrate(&[
                "a String @default(\"x\") @db.VarChar(60)",
                "b Int",
                "@@index([b], map: \"ms_dvar_i\")",
            ])
            .await;
        let sized = format!("{field} @db.VarChar(80)");
        table
            .migrate(&[&sized, "b BigInt", "@@index([b], map: \"ms_dvar_i\")"])
            .await;
        let default = "SELECT definition FROM sys.default_constraints \
                       WHERE parent_object_id = OBJECT_ID('ms_dvar')";
        assert_eq!(
            table.value(default).await,
            "('it''s @prax_drop_default, @prax_drop_pk')"
        );
        table.run("DROP TABLE ms_dvar").await;
    }

    /// Computed columns go before the columns they read.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn a_computed_column_is_dropped_first() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("ms_gone").await;
        let mut wrong = Vec::new();
        for kind in ["", " PERSISTED"] {
            table
                .run(&format!(
                    "CREATE TABLE ms_gone (id INT PRIMARY KEY, old INT, x AS (old + 1){kind}, \
                     b INT, y AS (b + old){kind})"
                ))
                .await;
            let schema = sized_schema("ms_gone", &["b Int?"]);
            let up = table.up_to(&schema).await;
            let mut conn = table.pool.get().await.expect("conn");
            match conn.execute(up.as_str(), &[]).await {
                Ok(_) => assert_eq!(table.up_to(&schema).await, "", "{up}"),
                Err(e) => wrong.push(format!("{kind}: {e}")),
            }
            table.run("DROP TABLE ms_gone").await;
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// An index is replaced by one on a column the same migration adds, in
    /// one transaction, and back.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn a_replaced_index_takes_a_new_column() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("ms_ixnew").await;
        let schema = |fields: &[&str]| sized_schema("ms_ixnew", fields);
        let old = schema(&["a Int", "@@index([a], map: \"ms_ixnew_x\")"]);
        let new = schema(&[
            "a Int",
            "z Int @default(2)",
            "y Int? @unique",
            "@@index([a, z], map: \"ms_ixnew_x\")",
        ]);
        let other = schema(&["a BigInt", "@@index([a], map: \"ms_ixnew_x\")"]);
        table.run(&table.up_to(&old).await).await;
        table
            .run("INSERT INTO ms_ixnew (id, a) VALUES (1, 1)")
            .await;
        let source = schema_from_database(&table.read().await, IntrospectionConfig::default());
        let diff = SchemaDiffer::new(prax_schema::parse_schema(&new).unwrap())
            .with_source(source.expect("map").schema)
            .with_backend(prax_migrate::SqlBackend::Mssql)
            .diff()
            .expect("diff");
        let sql = prax_migrate::MssqlGenerator.generate(&diff);
        assert!(sql.up.contains("BEGIN TRANSACTION"), "{}", sql.up);
        table.run(&sql.up).await;
        assert_eq!(table.up_to(&new).await, "", "{}", sql.up);
        table.run(&sql.down).await;
        assert_eq!(table.up_to(&old).await, "", "{}", sql.down);
        // Two columns with a default go, and one is changed.
        table.run(&sql.up).await;
        let up = table.up_to(&other).await;
        table.run(&up).await;
        assert_eq!(table.up_to(&other).await, "", "{up}");
        table.run("DROP TABLE ms_ixnew").await;
    }

    /// A column SQL Server refuses to change under its indexes changes:
    /// they are dropped first and created again as they were.
    #[tokio::test]
    #[ignore = "requires running MSSQL via docker-compose"]
    async fn an_indexed_column_is_changed() {
        if !e2e() {
            eprintln!("skipping: PRAX_E2E not set");
            return;
        }
        let table = Table::new("ms_ixalter").await;
        let indexes = [
            "@@index([a(sort: Desc), b], map: \"ms_ixalter_1\")",
            "@@unique([b, c], map: \"ms_ixalter_2\")",
        ];
        let with = |fields: &[&'static str]| [fields, &indexes].concat();
        let mut types = [
            "a DateTime @db.DateTime2",
            "b String @db.VarChar(40)",
            "c Int?",
            "d String @unique @db.VarChar(40)",
        ];
        table.migrate(&with(&types)).await;
        let names = "SELECT STRING_AGG(CONCAT(name, is_unique, is_unique_constraint), ',') \
                     WITHIN GROUP (ORDER BY name) FROM sys.indexes \
                     WHERE object_id = OBJECT_ID('ms_ixalter') AND is_primary_key = 0";
        let before = table.value(names).await;
        for (i, field, recreated) in [
            (0, "a DateTime @db.DateTime2(3)", 1),
            (1, "b String @db.VarChar(20)", 2),
            (1, "b String @db.VarChar(60)", 0),
            (1, "b String? @db.VarChar(60)", 0),
            (1, "b String @db.NVarChar(60)", 2),
            (2, "c Int", 1),
            (3, "d String @unique @db.VarChar(20)", 1),
        ] {
            types[i] = field;
            let up = table.migrate(&with(&types)).await;
            assert_eq!(up.matches("DROP INDEX").count(), recreated, "{up}");
            assert_eq!(table.value(names).await, before, "{up}");
        }
        table.run("DROP TABLE ms_ixalter").await;
    }
}
