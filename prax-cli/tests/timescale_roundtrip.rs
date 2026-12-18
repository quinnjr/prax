//! Docker-gated TimescaleDB round-trip tests.
//!
//! Each test introspects a live TimescaleDB through the same calls `prax
//! migrate` uses (`introspect_database` + `schema_from_database` for the
//! structure, `introspect_postgres_catalog` for the extension and Timescale
//! state), generates the migration, applies it with `batch_execute`, then
//! introspects again and asserts the re-diff is **empty**. The `probe_*` tests
//! pin the TimescaleDB behaviour the implementation relies on (catalog view
//! shapes, which DDL the server rejects, how intervals decode).
//!
//! Every test is `#[ignore]` and self-skips unless `PRAX_E2E=1` and
//! `TIMESCALE_URL` is set, following the workspace convention. With
//! `PRAX_REQUIRE_TIMESCALE=1` (set by the `timescale-e2e` CI job) a missing
//! `TIMESCALE_URL` fails instead of skipping. Each test owns
//! a fresh schema `prax_t_<name>` (dropped at the end) and the tests run
//! one at a time, because each first drops the `prax_t_*` schemas a failed
//! run left behind.
//!
//! The suite needs a **dedicated database**: it has database-wide side effects
//! (it stops the database's background workers and drops every
//! `prax_t_*` schema). Never point `TIMESCALE_URL` at a shared database.
//! Run via docker compose:
//!
//! ```sh
//! docker compose up -d timescaledb
//! PRAX_E2E=1 TIMESCALE_URL=postgres://prax:prax_test_password@localhost:5434/prax_test \
//!   cargo test -p prax-orm-cli --features postgres --test timescale_roundtrip -- --ignored
//! ```
//!
//! The floor version runs the same way with
//! `TIMESCALE_IMAGE=timescale/timescaledb:2.18.2-pg17 docker compose up -d timescaledb`.

#![cfg(feature = "postgres")]

use prax_cli::commands::introspect::{
    IntrospectionOptions, PostgresCatalog, format_as_prax_with, introspect_database,
    introspect_postgres_catalog,
};
use prax_cli::commands::migrate::{DiffSource, generate_migration_sql};
use prax_cli::commands::schema_from_db::schema_from_database;
use prax_cli::commands::timescale_pull::render_extras;
use prax_cli::config::Config;
use prax_migrate::timescale::catalog::{ColumnstoreSettings, aggregate_record};
use prax_migrate::timescale::{
    SET_NOT_NULL_ON_COLUMNSTORE_SINCE, TimescaleChangeKind, opts_into_timescale, quote_literal,
    timescale_version_at_least,
};
use prax_migrate::{
    IntrospectionConfig, MigrateResult, MigrationError, SchemaDiff, SchemaDiffer, TimescaleCatalog,
};
use prax_schema::ast::PgInterval;
use tokio::sync::{Mutex, MutexGuard};
use tokio_postgres::{Client, NoTls};

/// Serializes the tests: each one starts by dropping every leftover `prax_t_*`
/// schema, which would pull the schema out from under a concurrent test.
static SERIAL: Mutex<()> = Mutex::const_new(());

const PROVIDER: &str = "postgresql";
const DAY_MICROS: i64 = 86_400_000_000;
const HOUR_MICROS: i64 = 3_600_000_000;

/// A live TimescaleDB session scoped to one test schema.
struct Ts {
    client: Client,
    url: String,
    schema: String,
    _serial: MutexGuard<'static, ()>,
}

/// The output of a generated migration.
struct Generated {
    up: String,
    skipped: Vec<String>,
    warnings: Vec<String>,
}

/// Database error text including the server message, which
/// `tokio_postgres::Error`'s `Display` omits.
fn pg_err(e: &tokio_postgres::Error) -> String {
    match e.as_db_error() {
        Some(db) => format!("{} ({})", db.message(), db.code().code()),
        None => e.to_string(),
    }
}

impl Ts {
    /// Connect and create a fresh schema `prax_t_<name>`, or `None` when the live
    /// suite is not enabled.
    async fn connect(name: &str) -> Option<Self> {
        if std::env::var("PRAX_E2E").ok().as_deref() != Some("1") {
            eprintln!("skipping: PRAX_E2E not set");
            return None;
        }
        let Ok(url) = std::env::var("TIMESCALE_URL") else {
            // The dedicated CI job must fail loudly, not pass vacuously. Other
            // PRAX_E2E jobs have no TimescaleDB service and skip.
            assert!(
                std::env::var("PRAX_REQUIRE_TIMESCALE").ok().as_deref() != Some("1"),
                "PRAX_REQUIRE_TIMESCALE=1 but TIMESCALE_URL is not set"
            );
            eprintln!("skipping: TIMESCALE_URL not set");
            return None;
        };
        let serial = SERIAL.lock().await;
        let (client, connection) = tokio_postgres::connect(&url, NoTls)
            .await
            .expect("connect to TIMESCALE_URL");
        tokio::spawn(async move {
            let _ = connection.await;
        });

        // Remove once a 2.30.x matrix run passes without it; observed
        // 2026-10-10 on TimescaleDB 2.30.2 (retention job segfault during
        // DROP SCHEMA); no upstream issue filed yet.
        //
        // Policy jobs start running in background workers as soon as they are
        // added and race the end-of-test DROP SCHEMA: on 2.30.2 a retention
        // job hitting a dropped hypertable segfaulted, restarting the server
        // under the next test. The tests only read policy configuration, so
        // stop this database's job scheduler (idempotent; it stays stopped
        // until started again or the server restarts).
        client
            .batch_execute("SELECT _timescaledb_functions.stop_background_workers()")
            .await
            .unwrap_or_else(|e| panic!("stop background workers: {}", pg_err(&e)));

        // A test that panicked earlier leaves its schema behind.
        let leftovers = client
            .query(
                "SELECT nspname::text FROM pg_namespace WHERE nspname LIKE 'prax\\_t\\_%'",
                &[],
            )
            .await
            .expect("list leftover test schemas");
        for row in leftovers {
            let old: String = row.get(0);
            client
                .batch_execute(&format!("DROP SCHEMA \"{old}\" CASCADE"))
                .await
                .unwrap_or_else(|e| panic!("drop leftover schema {old}: {}", pg_err(&e)));
        }

        let schema = format!("prax_t_{name}");
        // Postgres silently truncates identifiers past 63 bytes, which would make
        // the introspection queries (bound to the full name) see no schema.
        assert!(
            schema.len() <= 63,
            "test schema name `{schema}` exceeds Postgres's 63-byte identifier limit"
        );
        client
            .batch_execute(&format!(
                "CREATE SCHEMA \"{schema}\"; SET search_path TO \"{schema}\", public"
            ))
            .await
            .unwrap_or_else(|e| panic!("create schema {schema}: {}", pg_err(&e)));
        Some(Self {
            client,
            url,
            schema,
            _serial: serial,
        })
    }

    /// Point the session (search path, introspection and diffs) at another
    /// existing schema.
    async fn use_schema(&mut self, schema: &str) {
        self.exec(&format!("SET search_path TO \"{schema}\", public"))
            .await;
        self.schema = schema.to_string();
    }

    /// Drop the test schema.
    async fn finish(self) {
        self.exec(&format!("DROP SCHEMA \"{}\" CASCADE", self.schema))
            .await;
    }

    /// Run SQL in the test schema, panicking with the server message and the
    /// SQL on failure.
    async fn exec(&self, sql: &str) {
        if let Err(e) = self.client.batch_execute(sql).await {
            panic!("SQL failed: {}\n--- SQL ---\n{sql}", pg_err(&e));
        }
    }

    /// Run SQL in the test schema and return the server message on failure.
    async fn try_exec(&self, sql: &str) -> Result<(), String> {
        self.client.batch_execute(sql).await.map_err(|e| pg_err(&e))
    }

    /// Run a statement inside `BEGIN … ROLLBACK`; the server message if it
    /// failed.
    async fn try_rolled_back(&self, sql: &str) -> Result<(), String> {
        let result = self.try_exec(&format!("BEGIN; {sql};")).await;
        self.exec("ROLLBACK").await;
        result
    }

    /// Run a query returning one `bigint`.
    async fn count(&self, sql: &str) -> i64 {
        self.client
            .query_one(sql, &[])
            .await
            .unwrap_or_else(|e| panic!("query failed: {}\n{sql}", pg_err(&e)))
            .get(0)
    }

    /// Run a query returning one text column.
    async fn strings(&self, sql: &str) -> Vec<String> {
        self.client
            .query(sql, &[])
            .await
            .unwrap_or_else(|e| panic!("query failed: {}\n{sql}", pg_err(&e)))
            .iter()
            .map(|r| r.get(0))
            .collect()
    }

    /// The installed TimescaleDB version.
    async fn version(&self) -> String {
        self.strings("SELECT extversion::text FROM pg_extension WHERE extname = 'timescaledb'")
            .await
            .pop()
            .expect("timescaledb is installed")
    }

    /// Introspect the test schema, including its Timescale catalog.
    async fn introspect(&self) -> (prax_schema::Schema, PostgresCatalog) {
        self.introspect_with(true).await
    }

    /// Introspect the test schema the way `prax migrate` does: the Timescale
    /// catalog is read only `with_timescale`.
    async fn introspect_with(
        &self,
        with_timescale: bool,
    ) -> (prax_schema::Schema, PostgresCatalog) {
        let options = IntrospectionOptions {
            schema: Some(self.schema.clone()),
            ..Default::default()
        };
        let db = introspect_database(PROVIDER, &self.url, &options)
            .await
            .expect("introspect database");
        let source = schema_from_database(&db, IntrospectionConfig::default())
            .expect("map introspected schema")
            .schema;
        let catalog =
            introspect_postgres_catalog(PROVIDER, &self.url, Some(&self.schema), with_timescale)
                .await
                .expect("read catalog")
                .expect("postgres provider yields a catalog");
        (source, catalog)
    }

    /// The Timescale catalog of the test schema.
    async fn catalog(&self) -> TimescaleCatalog {
        self.introspect()
            .await
            .1
            .timescale
            .expect("timescaledb is installed")
    }

    /// Diff `prax` against the database, as `prax migrate` does: the installed
    /// extensions and the Timescale catalog are always passed, and the differ
    /// decides whether the target opts in.
    async fn try_diff(&self, prax: &str) -> MigrateResult<SchemaDiff> {
        let target = prax_schema::validate_schema(prax)
            .unwrap_or_else(|e| panic!("target schema validates: {e}\n{prax}"));
        let (source, catalog) = self.introspect().await;
        let mut differ = SchemaDiffer::new(target)
            .with_source(source)
            .with_installed_extensions(catalog.extensions);
        if let Some(ts) = catalog.timescale {
            differ = differ.with_timescale_catalog(ts);
        }
        differ.diff()
    }

    async fn diff(&self, prax: &str) -> SchemaDiff {
        self.try_diff(prax)
            .await
            .unwrap_or_else(|e| panic!("diff: {e}"))
    }

    /// Generate the migration for `prax` through the CLI's own
    /// `generate_migration_sql`, which gates destructive changes unless
    /// `allow_destructive`. `up` is the SQL without the header and `--` note
    /// comment lines.
    async fn generate(&self, prax: &str, allow_destructive: bool) -> Generated {
        let target = prax_schema::validate_schema(prax)
            .unwrap_or_else(|e| panic!("target schema validates: {e}\n{prax}"));
        let (schema, catalog) = self.introspect_with(opts_into_timescale(&target)).await;
        let source = DiffSource {
            schema,
            catalog: Some(catalog),
            canonical: None,
            migrated_extensions: None,
            view_dependencies: None,
            view_definitions: None,
        };
        let config = Config::default_for_provider(PROVIDER);
        let migration = generate_migration_sql(&target, Some(source), &config, allow_destructive)
            .unwrap_or_else(|e| panic!("generate migration: {e}"));
        let up = if migration.has_statements {
            migration
                .sql
                .lines()
                .filter(|l| !l.trim_start().starts_with("--"))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            String::new()
        };
        Generated {
            up,
            skipped: migration.skipped,
            warnings: migration.warnings,
        }
    }

    /// Introspect → generate → apply → introspect → diff. Returns the applied
    /// `up` SQL and the re-diff.
    async fn roundtrip(&self, prax: &str, allow_destructive: bool) -> (String, SchemaDiff) {
        let generated = self.generate(prax, allow_destructive).await;
        self.exec(&generated.up).await;
        (generated.up, self.diff(prax).await)
    }

    /// Round-trip `prax` and assert the re-diff is empty.
    async fn apply_clean(&self, prax: &str, allow_destructive: bool) -> String {
        let (up, rediff) = self.roundtrip(prax, allow_destructive).await;
        assert_empty(&rediff, &up);
        up
    }

    /// Convert `limit` chunks of `"Metric"` to the columnstore (all when
    /// `None`).
    async fn convert_chunks(&self, limit: Option<u32>) {
        let limit = limit.map_or_else(String::new, |n| format!(" LIMIT {n}"));
        self.exec(&format!(
            "DO $$ DECLARE c regclass; BEGIN \
             FOR c IN SELECT show_chunks('\"Metric\"'){limit} LOOP \
             CALL convert_to_columnstore(c); END LOOP; END $$"
        ))
        .await;
    }

    /// Number of `"Metric"` chunks in the columnstore.
    async fn compressed_chunks(&self) -> i64 {
        self.count(&format!(
            "SELECT count(*) FROM timescaledb_information.chunks \
             WHERE hypertable_schema = '{}' AND hypertable_name = 'Metric' AND is_compressed",
            self.schema
        ))
        .await
    }

    /// The test schema as `prax db pull` renders it.
    async fn pull(&self) -> String {
        let options = IntrospectionOptions {
            schema: Some(self.schema.clone()),
            ..Default::default()
        };
        let db = introspect_database(PROVIDER, &self.url, &options)
            .await
            .expect("introspect database");
        let timescale = introspect_postgres_catalog(PROVIDER, &self.url, Some(&self.schema), true)
            .await
            .expect("read catalog")
            .and_then(|c| c.timescale);
        let extras = timescale.as_ref().map(render_extras).unwrap_or_default();
        format_as_prax_with(
            &db,
            &Config::default_for_provider(PROVIDER),
            &["timescaledb"],
            &extras,
        )
    }
}

#[track_caller]
fn assert_empty(diff: &SchemaDiff, up: &str) {
    assert!(
        diff.is_empty(),
        "expected an empty re-diff, got: {}\n{:#?}\n--- applied SQL ---\n{up}",
        diff.summary(),
        diff.timescale.changes
    );
}

/// Whether `diff` failed with `InvalidMigration`.
fn is_invalid_migration(diff: &MigrateResult<SchemaDiff>) -> bool {
    matches!(diff, Err(MigrationError::InvalidMigration(_)))
}

// ============================================================================
// Fixtures
// ============================================================================

const DATASOURCE: &str = r#"
datasource db {
  provider   = "postgresql"
  url        = env("DATABASE_URL")
  extensions = [timescaledb]
}
"#;

/// A `Metric` model with `extra` fields and `attrs` model attributes.
fn metric(extra: &str, attrs: &str) -> String {
    format!(
        r#"
model Metric {{
  time     DateTime
  deviceId String
  value    Float
{extra}
  @@id([deviceId, time])
{attrs}
}}
"#
    )
}

/// 100 hourly rows over four devices.
const INSERT_METRICS: &str = "INSERT INTO \"Metric\" (\"time\", \"deviceId\", \"value\") \
     SELECT now() - make_interval(hours => i), 'd' || (i % 4), i \
     FROM generate_series(1, 100) i";

const HOURLY_SQL: &str = r#"
SELECT time_bucket('1 hour', "time") AS bucket, "deviceId", avg("value") AS "avgValue"
FROM "Metric"
GROUP BY 1, 2
"#;

/// The `HourlyMetric` aggregate over `"Metric"` with the given SQL.
fn hourly(sql: &str) -> String {
    hourly_with(
        r#"scheduleInterval: "1 hour", startOffset: "3 days", endOffset: "1 hour""#,
        sql,
    )
}

/// The `HourlyMetric` aggregate with the given policy arguments.
fn hourly_with(policy: &str, sql: &str) -> String {
    format!(
        r#"
view HourlyMetric {{
  bucket   DateTime
  deviceId String
  avgValue Float

  @@timescale.continuous(source: Metric, {policy})
}}

@@sql("HourlyMetric", """{sql}""")
"#
    )
}

/// The `DailyMetric` aggregate over `HourlyMetric`.
const DAILY: &str = r#"
view DailyMetric {
  day      DateTime
  deviceId String
  avgValue Float

  @@timescale.continuous(source: HourlyMetric, scheduleInterval: "1 day", startOffset: "7 days", endOffset: "1 day")
}

@@sql("DailyMetric", """
SELECT time_bucket('1 day', bucket) AS day, "deviceId", avg("avgValue") AS "avgValue"
FROM "HourlyMetric"
GROUP BY 1, 2
""")
"#;

/// The reference example: hypertable, columnstore, policies and aggregates.
fn spec_example() -> String {
    let model = metric(
        "",
        r#"  @@timescale.hypertable(time, chunkInterval: "1 day", space: hash(deviceId, 4))
  @@timescale.columnstore(segmentBy: [deviceId], orderBy: [desc(time)], after: "7 days")
  @@timescale.retention(dropAfter: "90 days")"#,
    );
    format!("{DATASOURCE}{model}{}", hourly(HOURLY_SQL))
}

/// A plain `"Metric"` hypertable created with raw SQL.
const RAW_HYPERTABLE: &str = r#"
CREATE TABLE "Metric" ("time" timestamptz NOT NULL, "deviceId" text NOT NULL,
  "value" double precision NOT NULL, PRIMARY KEY ("deviceId", "time"));
SELECT create_hypertable('"Metric"', by_range('time', INTERVAL '1 day'), create_default_indexes => false);
"#;

/// Raw two-level aggregate hierarchy over [`RAW_HYPERTABLE`], with policies.
const RAW_HIERARCHY: &str = r#"
CREATE MATERIALIZED VIEW "HourlyMetric" WITH (timescaledb.continuous) AS
SELECT time_bucket('1 hour', "time") AS bucket, "deviceId", avg("value") AS "avgValue"
FROM "Metric" GROUP BY 1, 2 WITH NO DATA;
CREATE MATERIALIZED VIEW "DailyMetric" WITH (timescaledb.continuous) AS
SELECT time_bucket('1 day', bucket) AS day, "deviceId", avg("avgValue") AS "avgValue"
FROM "HourlyMetric" GROUP BY 1, 2 WITH NO DATA;
SELECT add_continuous_aggregate_policy('"HourlyMetric"', start_offset => INTERVAL '3 days',
  end_offset => INTERVAL '1 hour', schedule_interval => INTERVAL '1 hour');
SELECT add_continuous_aggregate_policy('"DailyMetric"', start_offset => INTERVAL '7 days',
  end_offset => INTERVAL '1 day', schedule_interval => INTERVAL '1 day');
"#;

// ============================================================================
// Round trips
// ============================================================================

#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn roundtrip_spec_example_is_empty() {
    let Some(ts) = Ts::connect("roundtrip_spec_example_is_empty").await else {
        return;
    };
    let up = ts.apply_clean(&spec_example(), false).await;
    assert!(up.contains("create_hypertable"), "{up}");
    assert!(up.contains("add_retention_policy"), "{up}");
    assert!(up.contains("add_continuous_aggregate_policy"), "{up}");

    let catalog = ts.catalog().await;
    let metric = &catalog.hypertables["Metric"];
    assert_eq!(metric.space, Some(("deviceId".to_string(), 4)));
    assert!(metric.retention.is_some());
    assert!(
        metric
            .columnstore
            .as_ref()
            .is_some_and(|c| c.after.is_some())
    );
    let hourly = &catalog.aggregates["HourlyMetric"];
    assert_eq!(hourly.source, "Metric");
    assert!(hourly.sql.is_some() && hourly.policy.is_some());
    ts.finish().await;
}

/// The same hypertable and aggregate names in two schemas, with different
/// chunk, columnstore, retention and refresh settings: each schema's catalog
/// sees only its own (the jobs and columnstore-settings queries are scoped to
/// the introspected schema) and each re-diffs empty.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn catalog_queries_are_schema_scoped() {
    let Some(mut ts) = Ts::connect("catalog_queries_are_schema_scoped").await else {
        return;
    };
    let main = ts.schema.clone();
    let other = format!("{main}_other");
    ts.exec(&format!("CREATE SCHEMA \"{other}\"")).await;

    let main_prax = spec_example();
    let other_model = metric(
        "",
        r#"  @@timescale.hypertable(time, chunkInterval: "2 days")
  @@timescale.columnstore(orderBy: [desc(time)], after: "3 days")
  @@timescale.retention(dropAfter: "30 days")"#,
    );
    let other_prax = format!(
        "{DATASOURCE}{other_model}{}",
        hourly_with(
            r#"scheduleInterval: "2 hours", startOffset: "2 days", endOffset: "2 hours""#,
            HOURLY_SQL
        )
    );

    // Apply each schema, then re-diff both with the other one present.
    ts.use_schema(&other).await;
    ts.apply_clean(&other_prax, false).await;
    ts.use_schema(&main).await;
    ts.apply_clean(&main_prax, false).await;
    ts.use_schema(&other).await;
    assert_empty(&ts.diff(&other_prax).await, "(other schema re-diff)");
    let other_catalog = ts.catalog().await;
    ts.use_schema(&main).await;
    assert_empty(&ts.diff(&main_prax).await, "(main schema re-diff)");
    let main_catalog = ts.catalog().await;

    let main_metric = &main_catalog.hypertables["Metric"];
    let other_metric = &other_catalog.hypertables["Metric"];
    assert_eq!(main_metric.retention, Some(PgInterval::new(0, 90, 0)));
    assert_eq!(other_metric.retention, Some(PgInterval::new(0, 30, 0)));
    assert_eq!(
        main_metric
            .columnstore
            .as_ref()
            .map(|c| (&c.settings.segment_by, c.after)),
        Some((
            &vec!["deviceId".to_string()],
            Some(PgInterval::new(0, 7, 0))
        ))
    );
    assert_eq!(
        other_metric
            .columnstore
            .as_ref()
            .map(|c| (&c.settings.segment_by, c.after)),
        Some((&Vec::new(), Some(PgInterval::new(0, 3, 0))))
    );
    let start = |catalog: &TimescaleCatalog| {
        catalog.aggregates["HourlyMetric"]
            .policy
            .as_ref()
            .and_then(|p| p.start_offset)
    };
    assert_eq!(start(&main_catalog), Some(PgInterval::new(0, 3, 0)));
    assert_eq!(start(&other_catalog), Some(PgInterval::new(0, 2, 0)));

    ts.exec(&format!("DROP SCHEMA \"{other}\" CASCADE")).await;
    ts.finish().await;
}

#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn policy_changes_roundtrip() {
    let Some(ts) = Ts::connect("policy_changes_roundtrip").await else {
        return;
    };
    ts.apply_clean(&spec_example(), false).await;

    // Lengthened retention, a new columnstore `after` and a new refresh
    // policy: all ungated, each a remove followed by an add.
    let model = metric(
        "",
        r#"  @@timescale.hypertable(time, chunkInterval: "1 day", space: hash(deviceId, 4))
  @@timescale.columnstore(segmentBy: [deviceId], orderBy: [desc(time)], after: "14 days")
  @@timescale.retention(dropAfter: "120 days")"#,
    );
    let changed = format!(
        "{DATASOURCE}{model}{}",
        hourly_with(
            r#"scheduleInterval: "2 hours", startOffset: "5 days", endOffset: "2 hours", materializedOnly: false"#,
            HOURLY_SQL
        )
    );
    let generated = ts.generate(&changed, false).await;
    assert!(generated.skipped.is_empty(), "{:?}", generated.skipped);
    for call in [
        "remove_columnstore_policy",
        "add_columnstore_policy",
        "remove_retention_policy",
        "add_retention_policy",
        "remove_continuous_aggregate_policy",
        "add_continuous_aggregate_policy",
        "timescaledb.materialized_only = false",
    ] {
        assert!(
            generated.up.contains(call),
            "missing {call}:\n{}",
            generated.up
        );
    }
    ts.exec(&generated.up).await;
    assert_empty(&ts.diff(&changed).await, &generated.up);

    let catalog = ts.catalog().await;
    let metric = &catalog.hypertables["Metric"];
    assert_eq!(metric.retention, Some(PgInterval::new(0, 120, 0)));
    assert_eq!(
        metric.columnstore.as_ref().and_then(|c| c.after),
        Some(PgInterval::new(0, 14, 0))
    );
    let hourly = &catalog.aggregates["HourlyMetric"];
    assert!(!hourly.materialized_only);
    assert_eq!(
        hourly.policy.as_ref().map(|p| p.schedule_interval),
        Some(PgInterval::new(0, 0, 2 * HOUR_MICROS))
    );
    ts.finish().await;
}

#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn roundtrip_map_and_mixed_case_is_empty() {
    let Some(ts) = Ts::connect("roundtrip_map_and_mixed_case_is_empty").await else {
        return;
    };
    let prax = format!(
        r#"{DATASOURCE}
model SensorReading {{
  recordedAt   DateTime @map("recorded_at")
  sensorId     String
  siteCode     String   @map("site_code")
  readingValue Float    @map("ReadingValue")

  @@id([sensorId, recordedAt])
  @@map("sensor_readings")
  @@timescale.hypertable(recordedAt, chunkInterval: "12 hours", space: hash(sensorId, 2))
  @@timescale.columnstore(segmentBy: [siteCode], orderBy: [recordedAt, desc(readingValue)], after: "3 days")
  @@timescale.retention(dropAfter: "30 days")
}}

view SiteHourly {{
  bucket   DateTime
  siteCode String   @map("site_code")
  maxValue Float

  @@map("site_hourly")
  @@timescale.continuous(source: SensorReading, scheduleInterval: "30 minutes", startOffset: "2 days", endOffset: "1 hour", materializedOnly: false)
}}

@@sql("SiteHourly", """
SELECT time_bucket('1 hour', recorded_at) AS bucket, site_code, max("ReadingValue") AS "maxValue"
FROM sensor_readings
GROUP BY 1, 2
""")
"#
    );
    ts.apply_clean(&prax, false).await;

    let catalog = ts.catalog().await;
    let table = &catalog.hypertables["sensor_readings"];
    assert_eq!(table.time_column, "recorded_at");
    assert_eq!(table.space, Some(("sensorId".to_string(), 2)));
    assert_eq!(
        table.columnstore.as_ref().map(|c| &c.settings),
        Some(&ColumnstoreSettings {
            segment_by: vec!["site_code".to_string()],
            order_by: vec![
                ("recorded_at".to_string(), false),
                ("ReadingValue".to_string(), true)
            ],
        })
    );
    let site = &catalog.aggregates["site_hourly"];
    assert_eq!(site.source, "sensor_readings");
    assert!(!site.materialized_only);
    ts.finish().await;
}

#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn convert_populated_table() {
    let Some(ts) = Ts::connect("convert_populated_table").await else {
        return;
    };
    let plain = format!("{DATASOURCE}{}", metric("", ""));
    ts.apply_clean(&plain, false).await;
    ts.exec(INSERT_METRICS).await;

    let hyper = format!(
        "{DATASOURCE}{}",
        metric(
            "",
            r#"  @@timescale.hypertable(time, chunkInterval: "1 day")"#
        )
    );
    let generated = ts.generate(&hyper, false).await;
    assert!(
        generated.up.contains("migrate_data => true"),
        "{}",
        generated.up
    );
    assert!(
        generated
            .warnings
            .iter()
            .any(|w| w.contains("Converting existing table")),
        "{:?}",
        generated.warnings
    );
    ts.exec(&generated.up).await;
    assert_eq!(ts.count("SELECT count(*) FROM \"Metric\"").await, 100);
    assert!(
        ts.count("SELECT count(*) FROM show_chunks('\"Metric\"')")
            .await
            > 1
    );
    assert_empty(&ts.diff(&hyper).await, &generated.up);
    ts.finish().await;
}

/// Converting an existing table whose primary key omits the time column is
/// refused before any SQL runs (TimescaleDB's `create_hypertable` would reject
/// it); once the key is recreated manually, the conversion goes through.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn convert_table_with_key_missing_time_is_refused() {
    let Some(ts) = Ts::connect("convert_table_with_key_missing_time_is_refused").await else {
        return;
    };
    let plain = format!(
        "{DATASOURCE}\nmodel Reading {{\n  id    Int      @id\n  time  DateTime\n  value Float\n}}\n"
    );
    ts.apply_clean(&plain, false).await;
    ts.exec(
        "INSERT INTO \"Reading\" (\"id\", \"time\", \"value\") \
         SELECT i, now() - make_interval(hours => i), i FROM generate_series(1, 50) i",
    )
    .await;

    let hyper = format!(
        "{DATASOURCE}\nmodel Reading {{\n  id    Int\n  time  DateTime\n  value Float\n\n  @@id([id, time])\n  @@timescale.hypertable(time, chunkInterval: \"1 day\")\n}}\n"
    );
    match ts.try_diff(&hyper).await {
        Err(MigrationError::InvalidMigration(msg)) => {
            for needle in [
                "\"Reading\"",
                "primary key (\"id\")",
                "time column \"time\"",
            ] {
                assert!(msg.contains(needle), "{needle}: {msg}");
            }
        }
        other => panic!("expected InvalidMigration, got {other:?}"),
    }
    // What the refusal prevents: TimescaleDB rejects the conversion.
    let rejected = ts
        .try_rolled_back(
            "SELECT create_hypertable('\"Reading\"', by_range('time', INTERVAL '1 day'), \
             create_default_indexes => false, migrate_data => true)",
        )
        .await;
    assert!(
        rejected.is_err(),
        "create_hypertable accepted a key without the time column"
    );

    // The manual fix the message describes (Postgres named the primary key
    // `Reading_pkey`), then the conversion.
    ts.exec(
        "ALTER TABLE \"Reading\" DROP CONSTRAINT \"Reading_pkey\", \
         ADD PRIMARY KEY (\"id\", \"time\")",
    )
    .await;
    let up = ts.apply_clean(&hyper, false).await;
    assert!(up.contains("migrate_data => true"), "{up}");
    assert_eq!(ts.count("SELECT count(*) FROM \"Reading\"").await, 50);
    ts.finish().await;
}

/// A table Prax created and the user turned into a hypertable by hand, still
/// modeled as a plain table: a schema that does not opt into TimescaleDB
/// migrates exactly as before (the Timescale catalog is not even read), and
/// opting in requires declaring the hypertable.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn undeclared_hypertable_ignored_without_opt_in() {
    let Some(ts) = Ts::connect("undeclared_hypertable_ignored_without_opt_in").await else {
        return;
    };
    let plain = metric("", "");
    ts.apply_clean(&plain, false).await;
    ts.exec(
        "SELECT create_hypertable('\"Metric\"', by_range('time', INTERVAL '1 day'), \
         create_default_indexes => false)",
    )
    .await;

    // Not opted in: no Timescale state, so nothing to do, and other changes
    // still migrate.
    let (_, catalog) = ts.introspect_with(false).await;
    assert!(catalog.timescale.is_none());
    assert!(catalog.extensions.iter().any(|e| e == "timescaledb"));
    assert_empty(&ts.diff(&plain).await, &plain);
    let up = ts
        .apply_clean(&metric("  note     String?", ""), false)
        .await;
    assert!(up.contains("ADD COLUMN \"note\""), "{up}");

    // Opted in: the hypertable must be declared.
    let opted_in = format!("{DATASOURCE}{}", metric("  note     String?", ""));
    match ts.try_diff(&opted_in).await {
        Err(MigrationError::InvalidMigration(msg)) => assert!(
            msg.contains("its model does not declare @@timescale.hypertable"),
            "{msg}"
        ),
        other => panic!("expected InvalidMigration, got {other:?}"),
    }
    ts.finish().await;
}

/// An integer-time hypertable with a continuous aggregate over it, created by
/// hand.
const RAW_INTEGER_AGGREGATE: &str = r#"
CREATE TABLE "Ticks" ("t" bigint NOT NULL, "value" double precision NOT NULL, PRIMARY KEY ("t"));
SELECT create_hypertable('"Ticks"', by_range('t', 1000), create_default_indexes => false);
CREATE FUNCTION ticks_now() RETURNS bigint LANGUAGE SQL STABLE
  AS $$ SELECT coalesce(max("t"), 0) FROM "Ticks" $$;
SELECT set_integer_now_func('"Ticks"', 'ticks_now');
CREATE MATERIALIZED VIEW "TickBuckets" WITH (timescaledb.continuous) AS
SELECT time_bucket(100::bigint, "t") AS bucket, avg("value") AS "avgValue"
FROM "Ticks" GROUP BY 1 WITH NO DATA;
"#;

/// A continuous aggregate over a hypertable Prax cannot represent is
/// unsupported: never dropped (even with --allow-destructive), and reported by
/// `db pull` instead of rendered.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn aggregate_over_unsupported_hypertable_is_left_alone() {
    let Some(ts) = Ts::connect("aggregate_over_unsupported_hypertable_is_left_alone").await else {
        return;
    };
    ts.exec(RAW_INTEGER_AGGREGATE).await;
    let catalog = ts.catalog().await;
    assert!(catalog.unsupported_hypertables["Ticks"].contains("integer time"));
    let reason = &catalog.unsupported_aggregates["TickBuckets"];
    assert!(reason.contains("built on \"Ticks\""), "{reason}");
    assert!(catalog.aggregates.is_empty() && !catalog.other_views.contains_key("TickBuckets"));

    // An opted-in schema that leaves both unmanaged.
    let prax = format!("{DATASOURCE}\nmodel Ticks {{\n  t     BigInt @id\n  value Float\n}}\n");
    let diff = ts.diff(&prax).await;
    assert!(diff.timescale.is_empty(), "{:#?}", diff.timescale.changes);
    let generated = ts.generate(&prax, true).await;
    assert!(!generated.up.contains("TickBuckets"), "{}", generated.up);
    assert!(generated.skipped.is_empty(), "{:?}", generated.skipped);

    let pulled = ts.pull().await;
    assert!(
        pulled.contains(
            "// prax: continuous aggregate \"TickBuckets\" was not pulled: it is built on \"Ticks\""
        ),
        "{pulled}"
    );
    assert!(!pulled.contains("view TickBuckets"), "{pulled}");
    if let Err(e) = prax_schema::validate_schema(&pulled) {
        panic!("pulled schema does not validate: {e}\n{pulled}");
    }
    ts.finish().await;
}

/// A continuous aggregate reading a hypertable of another schema (the
/// aggregates query qualifies its name) is unsupported: left alone when
/// undeclared, refused when declared.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn aggregate_over_other_schema_is_unsupported() {
    let Some(ts) = Ts::connect("aggregate_over_other_schema_is_unsupported").await else {
        return;
    };
    let other = format!("{}_other", ts.schema);
    let base = format!(
        "{DATASOURCE}{}",
        metric(
            "",
            r#"  @@timescale.hypertable(time, chunkInterval: "1 day")"#
        )
    );
    ts.apply_clean(&base, false).await;
    ts.exec(&format!(
        "CREATE SCHEMA \"{other}\"; \
         CREATE TABLE \"{other}\".\"Metric\" (\"time\" timestamptz NOT NULL, \
           \"deviceId\" text NOT NULL, \"value\" double precision NOT NULL, \
           PRIMARY KEY (\"deviceId\", \"time\")); \
         SELECT create_hypertable('\"{other}\".\"Metric\"', by_range('time', INTERVAL '1 day'), \
           create_default_indexes => false); \
         CREATE MATERIALIZED VIEW \"HourlyMetric\" WITH (timescaledb.continuous) AS \
         SELECT time_bucket('1 hour', \"time\") AS bucket, \"deviceId\", avg(\"value\") AS \"avgValue\" \
         FROM \"{other}\".\"Metric\" GROUP BY 1, 2 WITH NO DATA"
    ))
    .await;

    let catalog = ts.catalog().await;
    let reason = &catalog.unsupported_aggregates["HourlyMetric"];
    assert!(
        reason.contains(&format!(
            "built on \"{other}.Metric\", which is not a hypertable"
        )),
        "{reason}"
    );
    assert!(catalog.hypertables.contains_key("Metric"));

    let generated = ts.generate(&base, true).await;
    assert!(!generated.up.contains("HourlyMetric"), "{}", generated.up);

    let declared = format!("{base}{}", hourly(HOURLY_SQL));
    match ts.try_diff(&declared).await {
        Err(MigrationError::InvalidMigration(msg)) => {
            assert!(msg.contains("\"HourlyMetric\""), "{msg}");
            assert!(msg.contains("not a hypertable in this schema"), "{msg}");
        }
        other => panic!("expected InvalidMigration, got {other:?}"),
    }
    ts.exec(&format!("DROP SCHEMA \"{other}\" CASCADE")).await;
    ts.finish().await;
}

#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn retention_add_skipped_then_applied() {
    let Some(ts) = Ts::connect("retention_add_skipped_then_applied").await else {
        return;
    };
    let hypertable = r#"  @@timescale.hypertable(time, chunkInterval: "1 day")"#;
    ts.apply_clean(&format!("{DATASOURCE}{}", metric("", hypertable)), false)
        .await;

    let with_retention = format!(
        "{DATASOURCE}{}",
        metric(
            "",
            &format!("{hypertable}\n  @@timescale.retention(dropAfter: \"30 days\")")
        )
    );
    let skipped = ts.generate(&with_retention, false).await;
    assert!(
        !skipped.up.contains("add_retention_policy"),
        "{}",
        skipped.up
    );
    assert!(
        skipped
            .skipped
            .iter()
            .any(|n| n.contains("retention") && n.contains("Metric")),
        "{:?}",
        skipped.skipped
    );
    ts.exec(&skipped.up).await;
    let pending = ts.diff(&with_retention).await;
    assert!(
        pending
            .timescale
            .changes
            .iter()
            .any(|c| matches!(c.kind, TimescaleChangeKind::ReplaceRetentionPolicy { .. })),
        "{:#?}",
        pending.timescale.changes
    );

    let up = ts.apply_clean(&with_retention, true).await;
    assert!(up.contains("add_retention_policy"), "{up}");
    assert_eq!(
        ts.catalog().await.hypertables["Metric"].retention,
        Some(PgInterval::new(0, 30, 0))
    );
    ts.finish().await;
}

#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn columnstore_settings_change_and_disable() {
    let Some(ts) = Ts::connect("columnstore_settings_change_and_disable").await else {
        return;
    };
    let model = |columnstore: &str| {
        format!(
            "{DATASOURCE}{}",
            metric(
                "  region   String?\n",
                &format!("  @@timescale.hypertable(time, chunkInterval: \"1 day\")\n{columnstore}")
            )
        )
    };
    let by_device = model(
        r#"  @@timescale.columnstore(segmentBy: [deviceId], orderBy: [desc(time)], after: "30 days")"#,
    );
    ts.apply_clean(&by_device, false).await;
    ts.exec(INSERT_METRICS).await;

    let by_region = model(
        r#"  @@timescale.columnstore(segmentBy: [region], orderBy: [desc(time)], after: "30 days")"#,
    );
    let up = ts.apply_clean(&by_region, false).await;
    assert!(up.contains("timescaledb.segmentby = '\"region\"'"), "{up}");

    ts.convert_chunks(Some(1)).await;
    assert_eq!(ts.compressed_chunks().await, 1);

    let without = model("");
    let gated = ts.generate(&without, false).await;
    assert!(!gated.up.contains("convert_to_rowstore"), "{}", gated.up);
    assert!(!gated.skipped.is_empty());

    let up = ts.apply_clean(&without, true).await;
    assert!(up.contains("convert_to_rowstore"), "{up}");
    assert_eq!(ts.compressed_chunks().await, 0);
    assert_eq!(ts.count("SELECT count(*) FROM \"Metric\"").await, 100);
    assert!(
        ts.catalog().await.hypertables["Metric"]
            .columnstore
            .is_none()
    );
    ts.finish().await;
}

#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn aggregate_sql_change_skipped_then_recreated() {
    let Some(ts) = Ts::connect("aggregate_sql_change_skipped_then_recreated").await else {
        return;
    };
    let model = metric(
        "",
        r#"  @@timescale.hypertable(time, chunkInterval: "1 day")"#,
    );
    let v1 = format!("{DATASOURCE}{model}{}{DAILY}", hourly(HOURLY_SQL));
    ts.apply_clean(&v1, false).await;
    ts.exec(INSERT_METRICS).await;

    let changed_sql = r#"
SELECT time_bucket('1 hour', "time") AS bucket, "deviceId", avg("value") AS "avgValue"
FROM "Metric"
WHERE "value" >= 0
GROUP BY 1, 2
"#;
    let v2 = format!("{DATASOURCE}{model}{}{DAILY}", hourly(changed_sql));

    let skipped = ts.generate(&v2, false).await;
    assert!(
        !skipped.up.contains("DROP MATERIALIZED VIEW"),
        "{}",
        skipped.up
    );
    assert!(
        skipped.skipped.iter().any(|n| n.contains("HourlyMetric")),
        "{:?}",
        skipped.skipped
    );
    ts.exec(&skipped.up).await;
    assert!(!ts.diff(&v2).await.is_empty());

    let up = ts.apply_clean(&v2, true).await;
    let position = |needle: &str| {
        up.find(needle)
            .unwrap_or_else(|| panic!("missing {needle}:\n{up}"))
    };
    assert!(
        position("DROP MATERIALIZED VIEW IF EXISTS \"DailyMetric\"")
            < position("DROP MATERIALIZED VIEW IF EXISTS \"HourlyMetric\"")
    );
    assert!(
        position("CREATE MATERIALIZED VIEW \"HourlyMetric\"")
            < position("CREATE MATERIALIZED VIEW \"DailyMetric\"")
    );
    let catalog = ts.catalog().await;
    assert!(
        catalog.aggregates["HourlyMetric"]
            .sql
            .as_deref()
            .is_some_and(|s| s.contains("WHERE"))
    );
    assert_eq!(catalog.aggregates["DailyMetric"].source, "HourlyMetric");
    ts.finish().await;
}

#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn aggregate_record_survives_hostile_sql() {
    let Some(ts) = Ts::connect("aggregate_record_survives_hostile_sql").await else {
        return;
    };
    let hostile = r#"
SELECT time_bucket('1 hour', "time") AS bucket, "deviceId", avg("value") AS "avgValue"
FROM "Metric"
WHERE "deviceId" <> 'it''s a "quoted" $$ value'
GROUP BY 1, 2
"#;
    let prax = format!(
        "{DATASOURCE}{}{}",
        metric(
            "",
            r#"  @@timescale.hypertable(time, chunkInterval: "1 day")"#
        ),
        hourly(hostile)
    );
    ts.apply_clean(&prax, false).await;
    // The record holds the SQL exactly as the schema resolves it.
    let target = prax_schema::validate_schema(&prax).expect("schema validates");
    let authored = target.views["HourlyMetric"].resolved_sql(&target);
    assert!(authored.is_some_and(|s| s.contains("'it''s a \"quoted\" $$ value'\n")));
    assert_eq!(
        ts.catalog().await.aggregates["HourlyMetric"].sql.as_deref(),
        authored
    );
    ts.finish().await;
}

#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn plain_view_to_aggregate() {
    let Some(ts) = Ts::connect("plain_view_to_aggregate").await else {
        return;
    };
    let model = metric(
        "",
        r#"  @@timescale.hypertable(time, chunkInterval: "1 day")"#,
    );
    ts.apply_clean(&format!("{DATASOURCE}{model}"), false).await;
    ts.exec(
        "CREATE VIEW \"HourlyMetric\" AS SELECT \"deviceId\", avg(\"value\") AS \"avgValue\" \
         FROM \"Metric\" GROUP BY 1",
    )
    .await;

    let up = ts
        .apply_clean(&format!("{DATASOURCE}{model}{}", hourly(HOURLY_SQL)), false)
        .await;
    assert!(
        matches!(
            (
                up.find("DROP VIEW IF EXISTS \"HourlyMetric\""),
                up.find("CREATE MATERIALIZED VIEW \"HourlyMetric\"")
            ),
            (Some(d), Some(c)) if d < c
        ),
        "{up}"
    );
    assert!(ts.catalog().await.aggregates.contains_key("HourlyMetric"));
    ts.finish().await;
}

#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn source_column_type_change_recreates_aggregate() {
    let Some(ts) = Ts::connect("source_column_type_change_recreates_aggregate").await else {
        return;
    };
    let model = |value_type: &str| {
        format!(
            r#"
model Metric {{
  time     DateTime
  deviceId String
  value    {value_type}

  @@id([deviceId, time])
  @@timescale.hypertable(time, chunkInterval: "1 day")
}}
"#
        )
    };
    let v1 = format!("{DATASOURCE}{}{}", model("Int"), hourly(HOURLY_SQL));
    ts.apply_clean(&v1, false).await;
    ts.exec(INSERT_METRICS).await;

    let v2 = format!("{DATASOURCE}{}{}", model("BigInt"), hourly(HOURLY_SQL));
    let skipped = ts.generate(&v2, false).await;
    assert!(!skipped.up.contains("ALTER COLUMN"), "{}", skipped.up);
    assert!(!skipped.skipped.is_empty());

    let up = ts.apply_clean(&v2, true).await;
    assert!(
        up.contains("DROP MATERIALIZED VIEW IF EXISTS \"HourlyMetric\""),
        "{up}"
    );
    assert!(
        up.contains("CREATE MATERIALIZED VIEW \"HourlyMetric\""),
        "{up}"
    );
    assert_eq!(ts.count("SELECT count(*) FROM \"Metric\"").await, 100);
    ts.finish().await;
}

#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn db_pull_output_rediffs_empty() {
    let Some(ts) = Ts::connect("db_pull_output_rediffs_empty").await else {
        return;
    };
    ts.apply_clean(&spec_example(), false).await;

    let pulled = ts.pull().await;
    assert!(pulled.contains("@@timescale.hypertable"), "{pulled}");
    assert!(pulled.contains("@@timescale.continuous"), "{pulled}");
    if let Err(e) = prax_schema::validate_schema(&pulled) {
        panic!("pulled schema does not validate: {e}\n{pulled}");
    }
    let rediff = ts.diff(&pulled).await;
    assert_empty(&rediff, &pulled);
    ts.finish().await;
}

// ============================================================================
// Probes of TimescaleDB behaviour
// ============================================================================

/// Pins: `hypertable_columnstore_settings` has `hypertable`, `segmentby`
/// and `orderby`, and the catalog read decodes them.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn probe_columnstore_settings_view_shape() {
    let Some(ts) = Ts::connect("probe_columnstore_settings_view_shape").await else {
        return;
    };
    let columns = ts
        .strings(
            "SELECT column_name::text FROM information_schema.columns \
             WHERE table_schema = 'timescaledb_information' \
             AND table_name = 'hypertable_columnstore_settings' ORDER BY ordinal_position",
        )
        .await;
    eprintln!("hypertable_columnstore_settings columns: {columns:?}");
    for expected in ["hypertable", "segmentby", "orderby"] {
        assert!(columns.iter().any(|c| c == expected), "{columns:?}");
    }

    ts.exec(RAW_HYPERTABLE).await;
    ts.exec(
        "ALTER TABLE \"Metric\" SET (timescaledb.enable_columnstore = true, \
         timescaledb.segmentby = '\"deviceId\"', timescaledb.orderby = '\"time\" DESC')",
    )
    .await;
    let raw = ts
        .strings(&format!(
            "SELECT concat_ws(' | ', hypertable::text, segmentby, orderby) \
             FROM timescaledb_information.hypertable_columnstore_settings \
             WHERE hypertable = '\"{}\".\"Metric\"'::regclass",
            ts.schema
        ))
        .await;
    eprintln!("hypertable_columnstore_settings row: {raw:?}");
    let catalog = ts.catalog().await;
    assert_eq!(
        catalog.hypertables["Metric"]
            .columnstore
            .as_ref()
            .map(|c| &c.settings),
        Some(&ColumnstoreSettings {
            segment_by: vec!["deviceId".to_string()],
            order_by: vec![("time".to_string(), true)],
        })
    );
    ts.finish().await;
}

/// Pins: enabling the columnstore with `ALTER TABLE` adds no policy.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn probe_alter_table_adds_no_implicit_policy() {
    let Some(ts) = Ts::connect("probe_alter_table_adds_no_implicit_policy").await else {
        return;
    };
    ts.exec(RAW_HYPERTABLE).await;
    ts.exec(
        "ALTER TABLE \"Metric\" SET (timescaledb.enable_columnstore = true, \
         timescaledb.segmentby = '', timescaledb.orderby = '\"time\" DESC')",
    )
    .await;
    let jobs = ts
        .count(&format!(
            "SELECT count(*) FROM timescaledb_information.jobs \
             WHERE hypertable_schema = '{}' AND hypertable_name = 'Metric'",
            ts.schema
        ))
        .await;
    assert_eq!(jobs, 0, "ALTER TABLE … enable_columnstore added a job");
    let catalog = ts.catalog().await;
    let columnstore = catalog.hypertables["Metric"]
        .columnstore
        .clone()
        .expect("columnstore enabled");
    assert_eq!(columnstore.after, None);
    assert!(columnstore.settings.segment_by.is_empty());
    ts.finish().await;
}

/// Pins: `add_columnstore_policy` is a procedure taking `after`, stored
/// as `compress_after`.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn probe_add_columnstore_policy_after_param() {
    let Some(ts) = Ts::connect("probe_add_columnstore_policy_after_param").await else {
        return;
    };
    let kinds = ts
        .strings(
            "SELECT proname || ':' || prokind::text FROM pg_proc \
             WHERE proname IN ('add_columnstore_policy', 'remove_columnstore_policy') \
             ORDER BY 1",
        )
        .await;
    assert_eq!(
        kinds,
        ["add_columnstore_policy:p", "remove_columnstore_policy:p"]
    );
    ts.exec(RAW_HYPERTABLE).await;
    ts.exec(
        "ALTER TABLE \"Metric\" SET (timescaledb.enable_columnstore = true, \
         timescaledb.segmentby = '\"deviceId\"', timescaledb.orderby = '\"time\" DESC'); \
         CALL add_columnstore_policy('\"Metric\"', after => INTERVAL '7 days')",
    )
    .await;
    let config = ts
        .strings(&format!(
            "SELECT config::text FROM timescaledb_information.jobs \
             WHERE hypertable_schema = '{}' AND proc_name = 'policy_compression'",
            ts.schema
        ))
        .await;
    eprintln!("policy_compression config: {config:?}");
    assert!(config[0].contains("\"compress_after\""), "{config:?}");
    let catalog = ts.catalog().await;
    assert_eq!(
        catalog.hypertables["Metric"]
            .columnstore
            .as_ref()
            .and_then(|c| c.after),
        Some(PgInterval::new(0, 7, 0))
    );
    ts.exec("CALL remove_columnstore_policy('\"Metric\"', if_exists => true)")
        .await;
    ts.finish().await;
}

/// Pins: foreign keys referencing a hypertable are accepted on every
/// supported version, so validation rule 6 was dropped: a schema with such a
/// relation validates, applies and round-trips.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn probe_fk_to_hypertable_accepted() {
    let Some(ts) = Ts::connect("probe_fk_to_hypertable_accepted").await else {
        return;
    };
    let prax = format!(
        r#"{DATASOURCE}
model Metric {{
  time     DateTime
  deviceId String
  value    Float
  alerts   Alert[]

  @@id([deviceId, time])
  @@timescale.hypertable(time, chunkInterval: "1 day")
}}

model Alert {{
  id       Int      @id
  deviceId String
  time     DateTime
  metric   Metric   @relation(fields: [deviceId, time], references: [deviceId, time], map: "Alert_metric_fkey")
}}
"#
    );
    ts.apply_clean(&prax, false).await;

    // A foreign key added after the table is already a hypertable.
    let raw = ts
        .try_exec(
            "CREATE TABLE \"RawAlert\" (id int PRIMARY KEY, \"deviceId\" text NOT NULL, \
             \"time\" timestamptz NOT NULL, \
             FOREIGN KEY (\"deviceId\", \"time\") REFERENCES \"Metric\" (\"deviceId\", \"time\"))",
        )
        .await;
    eprintln!("FK to an existing hypertable: {raw:?}");
    assert_eq!(raw, Ok(()));
    ts.finish().await;
}

/// Pins: a column cannot be in both `segmentby` and `orderby`.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn probe_segmentby_orderby_overlap_rejected() {
    let Some(ts) = Ts::connect("probe_segmentby_orderby_overlap_rejected").await else {
        return;
    };
    ts.exec(RAW_HYPERTABLE).await;
    let result = ts
        .try_exec(
            "ALTER TABLE \"Metric\" SET (timescaledb.enable_columnstore = true, \
             timescaledb.segmentby = '\"deviceId\"', \
             timescaledb.orderby = '\"deviceId\", \"time\" DESC')",
        )
        .await;
    eprintln!("segmentby/orderby overlap: {result:?}");
    assert!(
        result
            .as_ref()
            .is_err_and(|e| e.contains("both ordering and segmenting")),
        "{result:?}"
    );
    let overlapping = format!(
        "{DATASOURCE}{}",
        metric(
            "",
            "  @@timescale.hypertable(time)\n  @@timescale.columnstore(segmentBy: [deviceId], orderBy: [deviceId, desc(time)])"
        )
    );
    let err = match prax_schema::validate_schema(&overlapping)
        .expect_err("segmentBy/orderBy overlap is rejected")
    {
        prax_schema::SchemaError::ValidationFailed { errors, .. } => errors
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    };
    assert!(
        err.contains("deviceId") && err.contains("both segmentBy and orderBy"),
        "{err}"
    );
    ts.finish().await;
}

/// Pins: chunk intervals decode to the same `fixed_micros()` whichever
/// unit they were declared in, so the differ compares them that way.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn probe_chunk_interval_decodes_fixed() {
    let Some(ts) = Ts::connect("probe_chunk_interval_decodes_fixed").await else {
        return;
    };
    ts.exec(RAW_HYPERTABLE).await;
    ts.exec(
        "CREATE TABLE \"Hours\" (\"time\" timestamptz NOT NULL); \
         SELECT create_hypertable('\"Hours\"', by_range('time', INTERVAL '24 hours'), \
           create_default_indexes => false)",
    )
    .await;
    let catalog = ts.catalog().await;
    let day = catalog.hypertables["Metric"].chunk_interval;
    let hours = catalog.hypertables["Hours"].chunk_interval;
    eprintln!("chunk intervals: '1 day' -> {day:?}, '24 hours' -> {hours:?}");
    assert_eq!(day.fixed_micros(), Some(DAY_MICROS));
    assert_eq!(hours.fixed_micros(), Some(DAY_MICROS));

    // A schema declaring the other unit does not churn.
    let declared = format!(
        "{DATASOURCE}{}",
        metric(
            "",
            r#"  @@timescale.hypertable(time, chunkInterval: "24 hours")"#
        )
    );
    let diff = ts.diff(&declared).await;
    assert!(
        !diff
            .timescale
            .changes
            .iter()
            .any(|c| matches!(c.kind, TimescaleChangeKind::SetChunkInterval { .. })),
        "{:#?}",
        diff.timescale.changes
    );
    ts.finish().await;
}

/// Pins: policy intervals keep their `(months, days, micros)` parts in
/// `jobs.config` (`1 day` is not stored as `24:00:00`), so they compare
/// structurally.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn probe_policy_interval_parts_preserved() {
    let Some(ts) = Ts::connect("probe_policy_interval_parts_preserved").await else {
        return;
    };
    ts.exec(RAW_HYPERTABLE).await;
    ts.exec(
        "ALTER TABLE \"Metric\" SET (timescaledb.enable_columnstore = true, \
         timescaledb.segmentby = '\"deviceId\"', timescaledb.orderby = '\"time\" DESC'); \
         CALL add_columnstore_policy('\"Metric\"', after => INTERVAL '2 days 12 hours'); \
         SELECT add_retention_policy('\"Metric\"', drop_after => INTERVAL '1 day')",
    )
    .await;
    ts.exec(RAW_HIERARCHY).await;

    let catalog = ts.catalog().await;
    let metric = &catalog.hypertables["Metric"];
    eprintln!(
        "retention {:?}, columnstore after {:?}",
        metric.retention,
        metric.columnstore.as_ref().and_then(|c| c.after)
    );
    assert_eq!(metric.retention, Some(PgInterval::new(0, 1, 0)));
    assert_eq!(
        metric.columnstore.as_ref().and_then(|c| c.after),
        Some(PgInterval::new(0, 2, 12 * HOUR_MICROS))
    );
    let policy = catalog.aggregates["HourlyMetric"]
        .policy
        .clone()
        .expect("refresh policy");
    assert_eq!(policy.start_offset, Some(PgInterval::new(0, 3, 0)));
    assert_eq!(policy.end_offset, Some(PgInterval::new(0, 0, HOUR_MICROS)));
    assert_eq!(policy.schedule_interval, PgInterval::new(0, 0, HOUR_MICROS));

    ts.exec(
        "SELECT remove_retention_policy('\"Metric\"'); \
         SELECT add_retention_policy('\"Metric\"', drop_after => INTERVAL '24 hours')",
    )
    .await;
    assert_eq!(
        ts.catalog().await.hypertables["Metric"].retention,
        Some(PgInterval::new(0, 0, 24 * HOUR_MICROS))
    );
    ts.finish().await;
}

/// Pins: `COMMENT ON VIEW` and `obj_description` work on an aggregate's
/// view, including a multi-line comment.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn probe_comment_on_aggregate_view() {
    let Some(ts) = Ts::connect("probe_comment_on_aggregate_view").await else {
        return;
    };
    ts.exec(RAW_HYPERTABLE).await;
    ts.exec(RAW_HIERARCHY).await;
    let sql = "SELECT 1\nFROM \"Metric\" -- it's \"multi-line\" $$";
    ts.exec(&format!(
        "COMMENT ON VIEW \"HourlyMetric\" IS {}",
        quote_literal(&aggregate_record(sql))
    ))
    .await;
    let catalog = ts.catalog().await;
    assert_eq!(catalog.aggregates["HourlyMetric"].sql.as_deref(), Some(sql));
    assert_eq!(catalog.aggregates["DailyMetric"].sql, None);
    ts.finish().await;
}

/// Pins: the generated columnstore teardown (`CALL convert_to_rowstore`
/// in a `DO` loop over `show_chunks`) works inside a transaction.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn probe_convert_to_rowstore_in_do_block() {
    let Some(ts) = Ts::connect("probe_convert_to_rowstore_in_do_block").await else {
        return;
    };
    let hypertable = r#"  @@timescale.hypertable(time, chunkInterval: "1 day")"#;
    let with_columnstore = format!(
        "{DATASOURCE}{}",
        metric(
            "",
            &format!(
                "{hypertable}\n  @@timescale.columnstore(segmentBy: [deviceId], orderBy: [desc(time)])"
            )
        )
    );
    ts.apply_clean(&with_columnstore, false).await;
    ts.exec(INSERT_METRICS).await;
    ts.convert_chunks(None).await;
    assert!(ts.compressed_chunks().await > 1);

    let without = format!("{DATASOURCE}{}", metric("", hypertable));
    let generated = ts.generate(&without, true).await;
    assert!(
        generated.up.contains("DO $prax$") && generated.up.contains("convert_to_rowstore"),
        "{}",
        generated.up
    );
    let applied = ts
        .try_exec(&format!("BEGIN;\n{}\nCOMMIT;", generated.up))
        .await;
    eprintln!("columnstore teardown in a transaction: {applied:?}");
    assert_eq!(applied, Ok(()), "{}", generated.up);
    assert_eq!(ts.compressed_chunks().await, 0);
    assert_eq!(ts.count("SELECT count(*) FROM \"Metric\"").await, 100);
    assert_empty(&ts.diff(&without).await, &generated.up);
    ts.finish().await;
}

/// Pins: which column alters TimescaleDB rejects on a hypertable with
/// the columnstore enabled and a converted chunk, and that the differ refuses
/// exactly those with `InvalidMigration`.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn probe_columnstore_alter_column_restrictions() {
    let Some(ts) = Ts::connect("probe_columnstore_alter_column_restrictions").await else {
        return;
    };
    let model_with = |extra: &str, segment_by: &str| {
        format!(
            "{DATASOURCE}{}",
            metric(
                extra,
                &format!(
                    "  @@timescale.hypertable(time, chunkInterval: \"1 day\")\n  \
                     @@timescale.columnstore({segment_by}orderBy: [desc(time)])"
                )
            )
        )
    };
    let model = |extra: &str| model_with(extra, "segmentBy: [region], ");
    let base = "  region   String?\n  note     String?\n  extra    Int?\n";
    ts.apply_clean(&model(base), false).await;
    ts.exec(INSERT_METRICS).await;
    ts.exec("UPDATE \"Metric\" SET region = 'r', extra = 1")
        .await;
    ts.convert_chunks(Some(1)).await;
    assert_eq!(ts.compressed_chunks().await, 1);

    let version = ts.version().await;
    let alter_type = ts
        .try_rolled_back("ALTER TABLE \"Metric\" ALTER COLUMN \"value\" TYPE real")
        .await;
    let drop_segmentby = ts
        .try_rolled_back("ALTER TABLE \"Metric\" DROP COLUMN \"region\"")
        .await;
    let drop_other = ts
        .try_rolled_back("ALTER TABLE \"Metric\" DROP COLUMN \"note\"")
        .await;
    let set_not_null = ts
        .try_rolled_back("ALTER TABLE \"Metric\" ALTER COLUMN \"extra\" SET NOT NULL")
        .await;
    let drop_not_null = ts
        .try_rolled_back("ALTER TABLE \"Metric\" ALTER COLUMN \"note\" DROP NOT NULL")
        .await;
    eprintln!(
        "TimescaleDB {version}: TYPE {alter_type:?}; DROP segmentby column {drop_segmentby:?}; \
         DROP other column {drop_other:?}; SET NOT NULL {set_not_null:?}; \
         DROP NOT NULL {drop_not_null:?}"
    );
    assert!(alter_type.is_err());
    assert!(drop_segmentby.is_err());
    assert_eq!(drop_other, Ok(()));
    assert_eq!(drop_not_null, Ok(()));
    // SET NOT NULL is rejected on 2.18 and accepted on 2.30.
    // Verified live only on 2.18.2 and 2.30.2; unprobed 2.19-2.29 are treated
    // as rejecting.
    let since = SET_NOT_NULL_ON_COLUMNSTORE_SINCE;
    assert_eq!(
        set_not_null.is_err(),
        !timescale_version_at_least(&version, since.0, since.1)
    );

    // The differ refuses the rejected alters and allows the others.
    let type_change = model("  region   String?\n  note     String?\n  extra    BigInt?\n");
    assert!(is_invalid_migration(&ts.try_diff(&type_change).await));
    let drop_region = model_with("  note     String?\n  extra    Int?\n", "");
    assert!(is_invalid_migration(&ts.try_diff(&drop_region).await));
    let drop_note = model("  region   String?\n  extra    Int?\n");
    assert!(ts.try_diff(&drop_note).await.is_ok());
    let required = model("  region   String?\n  note     String?\n  extra    Int\n");
    assert_eq!(
        is_invalid_migration(&ts.try_diff(&required).await),
        set_not_null.is_err()
    );
    ts.finish().await;
}

/// Pins: a hierarchical aggregate's `hypertable_name` is its parent's
/// materialization hypertable, so the catalog maps it back to the parent view.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn probe_hierarchical_parent_mapping() {
    let Some(ts) = Ts::connect("probe_hierarchical_parent_mapping").await else {
        return;
    };
    ts.exec(RAW_HYPERTABLE).await;
    ts.exec(RAW_HIERARCHY).await;
    let matched = ts
        .count(&format!(
            "SELECT count(*) FROM timescaledb_information.continuous_aggregates child \
             JOIN timescaledb_information.continuous_aggregates parent \
               ON child.hypertable_name = parent.materialization_hypertable_name \
             WHERE child.view_schema = '{0}' AND parent.view_schema = '{0}' \
               AND child.view_name = 'DailyMetric' AND parent.view_name = 'HourlyMetric'",
            ts.schema
        ))
        .await;
    assert_eq!(matched, 1);
    let catalog = ts.catalog().await;
    assert_eq!(catalog.aggregates["DailyMetric"].source, "HourlyMetric");
    assert_eq!(catalog.aggregates["HourlyMetric"].source, "Metric");
    ts.finish().await;
}

/// Pins: which relation a refresh job's `hypertable_name` names; the
/// catalog accepts the view or its materialization hypertable.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn probe_refresh_job_relation() {
    let Some(ts) = Ts::connect("probe_refresh_job_relation").await else {
        return;
    };
    ts.exec(RAW_HYPERTABLE).await;
    ts.exec(RAW_HIERARCHY).await;
    let names = ts
        .strings(&format!(
            "SELECT CASE WHEN j.hypertable_name = a.view_name THEN 'view' \
                         WHEN j.hypertable_name = a.materialization_hypertable_name \
                           THEN 'materialization hypertable' \
                         ELSE 'other: ' || j.hypertable_name END \
             FROM timescaledb_information.jobs j \
             JOIN timescaledb_information.continuous_aggregates a \
               ON (j.config->>'mat_hypertable_id')::int = ( \
                  SELECT id FROM _timescaledb_catalog.hypertable \
                  WHERE table_name = a.materialization_hypertable_name) \
             WHERE j.proc_name = 'policy_refresh_continuous_aggregate' \
               AND a.view_schema = '{}'",
            ts.schema
        ))
        .await;
    eprintln!("refresh job hypertable_name names the {names:?}");
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.iter().all(|n| !n.starts_with("other")), "{names:?}");
    let catalog = ts.catalog().await;
    assert!(catalog.aggregates["HourlyMetric"].policy.is_some());
    assert!(catalog.aggregates["DailyMetric"].policy.is_some());
    ts.finish().await;
}

/// Removing an enum value a hypertable uses (a column default and a partial
/// unique index naming the enum) recreates the type; the hypertable's
/// index is recreated, TimescaleDB creating it on every chunk again, each
/// valid, so it still refuses a duplicate.
#[tokio::test]
#[ignore = "requires TimescaleDB via docker-compose"]
async fn enum_value_removal_keeps_a_hypertable_index() {
    let Some(ts) = Ts::connect("enum_value_removal").await else {
        return;
    };
    ts.exec(
        "CREATE TYPE mood AS ENUM ('ok', 'meh', 'bad', 'gone'); \
         CREATE TABLE ev (at timestamptz NOT NULL, id int NOT NULL, \
             status mood NOT NULL DEFAULT 'ok'); \
         SELECT create_hypertable('ev', by_range('at', INTERVAL '1 day'), \
             create_default_indexes => false); \
         CREATE UNIQUE INDEX ev_one_ok ON ev (id, at) WHERE status = 'ok'; \
         INSERT INTO ev (at, id) SELECT timestamptz '2024-01-01' + n * INTERVAL '1 day', n \
             FROM generate_series(1, 3) n;",
    )
    .await;
    let chunk_indexes = "SELECT count(*) FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid \
         JOIN pg_class t ON t.oid = x.indrelid \
         JOIN show_chunks('ev') c ON c = t.oid \
         WHERE x.indisvalid AND pg_get_expr(x.indpred, x.indrelid) LIKE '%''ok''::%mood%'";
    assert_eq!(ts.count(chunk_indexes).await, 3);

    let removal = |value: &str| {
        let diff = SchemaDiff {
            alter_enums: vec![prax_migrate::diff::EnumAlterDiff {
                name: "mood".to_string(),
                remove_values: vec![value.to_string()],
                ..Default::default()
            }],
            ..Default::default()
        };
        prax_migrate::sql::PostgresSqlGenerator.generate(&diff).up
    };
    let labels = "SELECT enumlabel::text FROM pg_enum WHERE enumtypid = 'mood'::regtype \
                  ORDER BY enumsortorder";
    ts.exec(&removal("bad")).await;

    assert_eq!(ts.strings(labels).await, ["ok", "meh", "gone"]);
    assert_eq!(
        ts.strings(
            "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'ev'::regclass"
        )
        .await,
        ["'ok'::mood"]
    );
    assert_eq!(
        ts.count(
            "SELECT count(*) FROM pg_index WHERE indexrelid = 'ev_one_ok'::regclass AND indisvalid"
        )
        .await,
        1
    );
    assert_eq!(ts.count(chunk_indexes).await, 3);
    let dup = ts
        .try_exec("INSERT INTO ev (at, id) VALUES (timestamptz '2024-01-02', 1)")
        .await
        .expect_err("the unique index still holds on the chunk");
    assert!(dup.contains("23505"), "{dup}");
    ts.exec("INSERT INTO ev (at, id) VALUES (timestamptz '2024-01-09', 9)")
        .await;
    assert_eq!(ts.count("SELECT count(*) FROM show_chunks('ev')").await, 4);
    assert_eq!(ts.count(chunk_indexes).await, 4);

    // An index made on one chunk alone is no hypertable index TimescaleDB
    // recreates: the removal fails, naming the problem, and nothing changes.
    let chunk: String = ts
        .strings("SELECT c::text FROM show_chunks('ev') c ORDER BY 1 LIMIT 1")
        .await
        .remove(0);
    ts.exec(&format!(
        "CREATE INDEX chunk_meh ON {chunk} (id) WHERE status = 'meh'"
    ))
    .await;
    let err = ts
        .try_exec(&removal("gone"))
        .await
        .expect_err("a chunk's own index is not dropped silently");
    assert!(
        err.contains(&format!(
            "cannot remove values from enum mood: the index _timescaledb_internal.chunk_meh of \
             TimescaleDB chunk {chunk} uses it"
        )),
        "{err}"
    );
    assert_eq!(ts.strings(labels).await, ["ok", "meh", "gone"]);
    assert_eq!(
        ts.count("SELECT count(*) FROM pg_class WHERE relname = 'chunk_meh'")
            .await,
        1
    );
    ts.finish().await;
}
