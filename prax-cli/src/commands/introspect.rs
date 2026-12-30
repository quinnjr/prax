//! Database introspection implementation.
//!
//! This module provides the actual database introspection functionality
//! using the `prax-query` introspection types.

use prax_query::introspection::{DatabaseSchema, RenderExtras, generate_prax_schema_with};
// Used only by the database introspectors; a build with no database
// feature compiles none of them.
#[cfg(any(
    feature = "postgres",
    feature = "mysql",
    feature = "sqlite",
    feature = "mssql"
))]
use prax_query::introspection::{
    ColumnInfo, ForeignKeyInfo, IndexColumn, IndexInfo, NullsOrder, ReferentialAction, SortOrder,
    TableInfo, normalize_type, postgres_column_type, queries,
};
// `ViewInfo` is only constructed by the PostgreSQL introspector (the other
// backends build views differently or not at all); `EnumInfo`/`NormalizedType`
// are also needed by MySQL, which synthesizes one enum per `enum(...)`
// column. Import each only when the relevant feature is compiled to keep
// single-feature builds clean.
#[cfg(feature = "mssql")]
use prax_query::introspection::ColumnDependent;
#[cfg(any(feature = "postgres", feature = "mysql"))]
use prax_query::introspection::EnumInfo;
#[cfg(feature = "mysql")]
use prax_query::introspection::NormalizedType;
#[cfg(feature = "postgres")]
use prax_query::introspection::{CheckConstraint, SequenceInfo, ViewDependencyInfo, ViewInfo};
use prax_query::sql::DatabaseType;

use crate::config::Config;
use crate::error::{CliError, CliResult};

/// Introspection options.
#[derive(Debug, Clone)]
pub struct IntrospectionOptions {
    /// Schema/namespace to introspect.
    pub schema: Option<String>,
    /// Include views.
    pub include_views: bool,
    /// Include materialized views.
    pub include_materialized_views: bool,
    /// Table filter pattern.
    pub table_filter: Option<String>,
    /// Tables to exclude.
    pub exclude_pattern: Option<String>,
    /// Include comments.
    pub include_comments: bool,
    /// Sample size for MongoDB.
    pub sample_size: usize,
    /// The tables the schema declares a model for (`migrate dev`): a
    /// PostgreSQL partition among them is refused.
    pub declared_tables: std::collections::HashSet<String>,
}

impl Default for IntrospectionOptions {
    fn default() -> Self {
        Self {
            schema: None,
            include_views: false,
            include_materialized_views: false,
            table_filter: None,
            exclude_pattern: None,
            include_comments: true,
            sample_size: 100,
            declared_tables: std::collections::HashSet::new(),
        }
    }
}

/// Database introspector trait.
#[allow(async_fn_in_trait)]
pub trait Introspector {
    /// Introspect the database and return schema information.
    async fn introspect(&self, options: &IntrospectionOptions) -> CliResult<DatabaseSchema>;
}

/// Get the database type from provider string.
pub fn get_database_type(provider: &str) -> CliResult<DatabaseType> {
    match provider.to_lowercase().as_str() {
        "postgresql" | "postgres" | "pg" => Ok(DatabaseType::PostgreSQL),
        "mysql" | "mariadb" => Ok(DatabaseType::MySQL),
        "sqlite" | "sqlite3" => Ok(DatabaseType::SQLite),
        "mssql" | "sqlserver" | "sql_server" => Ok(DatabaseType::MSSQL),
        _ => Err(CliError::Config(format!(
            "Unsupported database provider: {}",
            provider
        ))),
    }
}

/// Get default schema for database type.
pub fn default_schema(db_type: DatabaseType) -> &'static str {
    match db_type {
        DatabaseType::PostgreSQL => "public",
        DatabaseType::MySQL => "",
        DatabaseType::SQLite => "",
        DatabaseType::MSSQL => "dbo",
    }
}

/// Installed Postgres extensions and the TimescaleDB catalog, read for the
/// migration differ.
#[derive(Debug, Clone)]
pub struct PostgresCatalog {
    /// Names of the installed extensions.
    pub extensions: Vec<String>,
    /// The installed extensions (but `plpgsql`) the introspected schema
    /// holds or its objects use: a column's type, an index's operator
    /// class or method, a function a column default calls. `db pull`
    /// declares them, so the pulled schema builds a fresh database.
    pub used_extensions: Vec<String>,
    /// TimescaleDB state; `None` when the extension is not installed or the
    /// state was not requested. When the installed version is older than 2.18
    /// only the version is populated.
    pub timescale: Option<prax_migrate::TimescaleCatalog>,
}

/// Read the Postgres extension and, when `with_timescale` is set, the
/// TimescaleDB catalog state.
///
/// Returns `Ok(None)` for non-Postgres providers (and when the `postgres`
/// feature is not compiled in). `schema` defaults to `"public"`. `prax
/// migrate` sets `with_timescale` only when the target schema opts in
/// ([`prax_migrate::timescale::opts_into_timescale`]); `prax db pull` always
/// sets it.
pub async fn introspect_postgres_catalog(
    provider: &str,
    database_url: &str,
    schema: Option<&str>,
    with_timescale: bool,
) -> CliResult<Option<PostgresCatalog>> {
    if !matches!(get_database_type(provider)?, DatabaseType::PostgreSQL) {
        return Ok(None);
    }
    #[cfg(feature = "postgres")]
    {
        let introspector = postgres::PostgresIntrospector::new(database_url.to_string());
        introspector
            .read_catalog(schema.unwrap_or("public"), with_timescale)
            .await
            .map(Some)
    }
    #[cfg(not(feature = "postgres"))]
    {
        let _ = (database_url, schema, with_timescale);
        Ok(None)
    }
}

/// PostgreSQL's form of the schema expressions `requests` (see
/// [`prax_migrate::canonical`]), read over a new connection to
/// `database_url`; `schema` is the schema the introspected tables live in.
///
/// Returns `Ok(None)` for non-Postgres providers (and when the `postgres`
/// feature is not compiled in).
pub async fn canonicalize_postgres(
    provider: &str,
    database_url: &str,
    schema: &str,
    requests: &[prax_migrate::CanonicalRequest],
) -> CliResult<Option<prax_migrate::CanonicalForms>> {
    canonicalize_postgres_with(provider, database_url, schema, requests, &[]).await
}

/// [`canonicalize_postgres`], the views rendered against the tables as
/// `changes` leave them
/// ([`prax_migrate::canonical::canonicalization_sql_with`]).
///
/// # Errors
///
/// As [`canonicalize_postgres`].
pub async fn canonicalize_postgres_with(
    provider: &str,
    database_url: &str,
    schema: &str,
    requests: &[prax_migrate::CanonicalRequest],
    changes: &[prax_migrate::TableChange],
) -> CliResult<Option<prax_migrate::CanonicalForms>> {
    if !matches!(get_database_type(provider)?, DatabaseType::PostgreSQL) {
        return Ok(None);
    }
    #[cfg(feature = "postgres")]
    {
        postgres::PostgresIntrospector::new(database_url.to_string())
            .canonicalize_with(schema, requests, changes)
            .await
            .map(Some)
    }
    #[cfg(not(feature = "postgres"))]
    {
        let _ = (database_url, schema, requests, changes);
        Ok(None)
    }
}

/// Introspect a database, dispatching to the backend matching `provider`.
///
/// This is the single entry point shared by `db pull` and the migration
/// engine's `resolve_source_schema`. Each backend is behind its cargo
/// feature; a provider whose feature was not compiled in returns a clear
/// `Config` error rather than silently doing nothing.
pub async fn introspect_database(
    provider: &str,
    database_url: &str,
    options: &IntrospectionOptions,
) -> CliResult<DatabaseSchema> {
    let db_type = get_database_type(provider)?;
    match db_type {
        DatabaseType::PostgreSQL => {
            #[cfg(feature = "postgres")]
            {
                postgres::PostgresIntrospector::new(database_url.to_string())
                    .introspect(options)
                    .await
            }
            #[cfg(not(feature = "postgres"))]
            {
                let _ = (database_url, options);
                Err(CliError::FeatureUnavailable(
                    "PostgreSQL introspection requires the `postgres` feature: rebuild with \
                     --features postgres."
                        .to_string(),
                ))
            }
        }
        DatabaseType::MySQL => {
            #[cfg(feature = "mysql")]
            {
                mysql::MysqlIntrospector::new(database_url.to_string())
                    .introspect(options)
                    .await
            }
            #[cfg(not(feature = "mysql"))]
            {
                let _ = (database_url, options);
                Err(CliError::FeatureUnavailable(
                    "MySQL introspection requires the `mysql` feature: rebuild with \
                     --features mysql."
                        .to_string(),
                ))
            }
        }
        DatabaseType::SQLite => {
            #[cfg(feature = "sqlite")]
            {
                sqlite::SqliteIntrospector::new(database_url.to_string())
                    .introspect(options)
                    .await
            }
            #[cfg(not(feature = "sqlite"))]
            {
                let _ = (database_url, options);
                Err(CliError::FeatureUnavailable(
                    "SQLite introspection requires the `sqlite` feature: rebuild with \
                     --features sqlite."
                        .to_string(),
                ))
            }
        }
        DatabaseType::MSSQL => {
            #[cfg(feature = "mssql")]
            {
                mssql::MssqlIntrospector::new(database_url.to_string())
                    .introspect(options)
                    .await
            }
            #[cfg(not(feature = "mssql"))]
            {
                let _ = (database_url, options);
                Err(CliError::FeatureUnavailable(
                    "MSSQL introspection requires the `mssql` feature: rebuild with \
                     --features mssql."
                        .to_string(),
                ))
            }
        }
    }
}

/// [`introspect_database`] plus, for PostgreSQL, the catalog
/// [`introspect_postgres_catalog`] reads, both over one connection.
///
/// The catalog is `None` for other providers. `with_timescale` is as for
/// [`introspect_postgres_catalog`].
pub async fn introspect_database_with_catalog(
    provider: &str,
    database_url: &str,
    options: &IntrospectionOptions,
    with_timescale: bool,
) -> CliResult<(DatabaseSchema, Option<PostgresCatalog>)> {
    if !matches!(get_database_type(provider)?, DatabaseType::PostgreSQL) {
        return Ok((
            introspect_database(provider, database_url, options).await?,
            None,
        ));
    }
    #[cfg(feature = "postgres")]
    {
        let (schema, catalog) = postgres::PostgresIntrospector::new(database_url.to_string())
            .introspect_with_catalog(options, with_timescale)
            .await?;
        Ok((schema, Some(catalog)))
    }
    #[cfg(not(feature = "postgres"))]
    {
        // Reports that the `postgres` feature is missing.
        let _ = with_timescale;
        Ok((
            introspect_database(provider, database_url, options).await?,
            None,
        ))
    }
}

/// The length, precision, scale and datetime precision of a PostgreSQL
/// column, as `(max_length, precision, scale, datetime_precision)`:
/// `information_schema`'s values, except for an array (`data_type` `ARRAY`)
/// and a pgvector column (`vector`, `halfvec`, `sparsevec`), which it reports
/// none for. Those are read from `full_type`, PostgreSQL's
/// `format_type(atttypid, atttypmod)` (`character varying(10)[]`,
/// `numeric(10,2)[]`, `timestamp(3) without time zone[]`, `vector(1536)`);
/// a vector's dimensions are carried as its length.
#[cfg_attr(not(feature = "postgres"), allow(dead_code))]
fn postgres_type_modifiers(
    data_type: &str,
    udt_name: &str,
    full_type: Option<&str>,
    reported: (Option<i32>, Option<i32>, Option<i32>, Option<i32>),
) -> (Option<i32>, Option<i32>, Option<i32>, Option<i32>) {
    let is_array = data_type.eq_ignore_ascii_case("ARRAY");
    let element = if is_array {
        udt_name.strip_prefix('_').unwrap_or(udt_name)
    } else {
        udt_name
    };
    let is_vector = matches!(element, "vector" | "halfvec" | "sparsevec");
    if !is_array && !is_vector {
        return reported;
    }
    let Some(full_type) = full_type else {
        return reported;
    };
    // The first `(args)` of the formatted type.
    let args: Vec<i32> = full_type
        .split_once('(')
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(args, _)| {
            args.split(',')
                .filter_map(|a| a.trim().parse().ok())
                .collect()
        })
        .unwrap_or_default();
    let first = args.first().copied();
    match element {
        "vector" | "halfvec" | "sparsevec" | "varchar" | "bpchar" | "bit" | "varbit" => {
            // `character(n)[]` without `(n)` is `character(1)`.
            let len = first.or((element == "bpchar").then_some(1));
            (len, None, None, None)
        }
        "numeric" => (
            None,
            first,
            first.map(|_| args.get(1).copied().unwrap_or(0)),
            None,
        ),
        "time" | "timetz" | "timestamp" | "timestamptz" => (None, None, None, first),
        _ => (None, None, None, None),
    }
}

// ============================================================================
// PostgreSQL Introspector
// ============================================================================

#[cfg(feature = "postgres")]
pub mod postgres {
    use std::collections::HashMap;

    use super::*;
    use prax_migrate::expr::{expression_columns, without_schema};
    use tokio_postgres::types::{FromSql, ToSql};
    use tokio_postgres::{Client, IsolationLevel, NoTls, Row, Transaction};

    /// The oid of PostgreSQL's collation `default`.
    const DEFAULT_COLLATION: i64 = 100;

    /// Upper bound on reading the extension list and the TimescaleDB
    /// catalog (after connecting), so a stuck catalog query cannot hang the CLI.
    const CATALOG_READ_TIMEOUT_SECS: u64 = 60;

    /// The driver config for `connection_string`, as tokio-postgres parses
    /// it (libpq URLs and key=value strings). A URL tokio-postgres refuses
    /// but `prax_postgres::PgConfig` accepts (prax's own parameters, such as
    /// `?search_path=app`) is read the way the migration runtime and the
    /// pool read it, so the CLI connects with every URL they connect with.
    pub(super) fn connection_config(connection_string: &str) -> CliResult<tokio_postgres::Config> {
        match connection_string.parse::<tokio_postgres::Config>() {
            Ok(config) => Ok(config),
            Err(e) => prax_postgres::PgConfig::from_url(connection_string)
                .map(|c| c.to_pg_config())
                .map_err(|_| CliError::Config(format!("Invalid connection string: {}", e))),
        }
    }

    /// PostgreSQL introspector.
    pub struct PostgresIntrospector {
        connection_string: String,
    }

    impl PostgresIntrospector {
        /// Create a new PostgreSQL introspector.
        pub fn new(connection_string: String) -> Self {
            Self { connection_string }
        }

        /// Connect to the database.
        async fn connect(&self) -> CliResult<Client> {
            // Parse the DSN the same way tokio-postgres will, so the sslmode
            // it carries is honored: anything but `disable` goes through the
            // workspace's shared rustls connector (chain + hostname verified
            // against the Mozilla root store). `prefer` still falls back to
            // plaintext when the server declines TLS.
            let config = connection_config(&self.connection_string)?;

            let tls_disabled = matches!(
                config.get_ssl_mode(),
                tokio_postgres::config::SslMode::Disable
            );

            if tls_disabled && !config.get_hosts().iter().all(is_local_host) {
                crate::output::warn(
                    "sslmode=disable with a non-local host: credentials and data will be \
                     sent in plaintext.",
                );
            }

            // The two connector types produce different `Connection`
            // generics, so drive each arm independently and unify on the
            // stream-agnostic `Client`. Each connect is bounded by
            // `INTROSPECT_CONNECT_TIMEOUT_SECS` so an unreachable-but-not-
            // refused host does not hang the CLI (parity with the pool-based
            // backends).
            let connect_timeout =
                std::time::Duration::from_secs(super::INTROSPECT_CONNECT_TIMEOUT_SECS);
            let client = if tls_disabled {
                let (client, connection) =
                    tokio::time::timeout(connect_timeout, config.connect(NoTls))
                        .await
                        .map_err(|_| {
                            CliError::Unreachable(
                                "Failed to connect: connection timed out".to_string(),
                            )
                        })?
                        .map_err(connect_err)?;
                tokio::spawn(async move {
                    if let Err(e) = connection.await {
                        eprintln!("Connection error: {}", e);
                    }
                });
                client
            } else {
                let (client, connection) = tokio::time::timeout(
                    connect_timeout,
                    config.connect(prax_postgres::tls::make_tls_connector()),
                )
                .await
                .map_err(|_| {
                    CliError::Unreachable("Failed to connect: connection timed out".to_string())
                })?
                .map_err(connect_err)?;
                tokio::spawn(async move {
                    if let Err(e) = connection.await {
                        eprintln!("Connection error: {}", e);
                    }
                });
                client
            };

            // Reading a column default or an index predicate
            // (`pg_get_expr`) locks its table: every introspection read
            // waits at most `INTROSPECT_LOCK_TIMEOUT_MS` behind another
            // session's lock.
            client
                .batch_execute(&format!(
                    "SET lock_timeout = {}",
                    super::INTROSPECT_LOCK_TIMEOUT_MS
                ))
                .await
                .map_err(|e| CliError::Database(format!("Failed to set lock_timeout: {e}")))?;
            Ok(client)
        }
    }

    /// A failed connect, by the rule the migration runtime uses: a server
    /// that answered and refused (a SQLSTATE: wrong password, missing
    /// database, too many connections, starting up) is
    /// [`CliError::ConnectionRefused`] with its message; no server response
    /// at all is [`CliError::Unreachable`], which `migrate dev` may treat as
    /// a new database.
    pub(super) fn connect_err(e: tokio_postgres::Error) -> CliError {
        let detail = prax_postgres::describe_pg_error(&e);
        if e.as_db_error().is_some() {
            CliError::ConnectionRefused(detail)
        } else {
            CliError::Unreachable(format!("Failed to connect: {detail}"))
        }
    }

    fn db_err(what: &str, e: tokio_postgres::Error) -> CliError {
        query_error(what, e.code(), &prax_postgres::describe_pg_error(&e))
    }

    /// The error for a failed query of `what`: [`CliError::Locked`] when it
    /// gave up waiting for a lock (`lock_timeout`, SQLSTATE 55P03
    /// `lock_not_available`), which the caller may refine with the tables
    /// another session holds; [`CliError::Database`] for anything else, so
    /// another failure (a `statement_timeout`, a permission error) is never
    /// reported as a lock.
    pub(super) fn query_error(
        what: &str,
        code: Option<&tokio_postgres::error::SqlState>,
        detail: &dyn std::fmt::Display,
    ) -> CliError {
        let message = format!("Failed to query {what}: {detail}");
        if code == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE) {
            CliError::Locked(message)
        } else {
            CliError::Database(message)
        }
    }

    /// Column `idx` of a catalog row; `what` names the query in errors.
    fn get<'a, T: FromSql<'a>>(row: &'a Row, idx: usize, what: &str) -> CliResult<T> {
        row.try_get(idx).map_err(|e| db_err(what, e))
    }

    /// Run one catalog query inside the read transaction and convert each row
    /// with `parse`; `what` names the query in errors.
    async fn fetch<T>(
        tx: &Transaction<'_>,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        what: &str,
        parse: impl Fn(&Row, &str) -> CliResult<T>,
    ) -> CliResult<Vec<T>> {
        let rows = tx.query(sql, params).await.map_err(|e| db_err(what, e))?;
        rows.iter().map(|r| parse(r, what)).collect()
    }

    /// Three nullable interval columns starting at `idx`, or `None` unless all
    /// three are present.
    fn interval_at(row: &Row, idx: usize, what: &str) -> CliResult<Option<(i32, i32, i64)>> {
        let months: Option<i32> = get(row, idx, what)?;
        let days: Option<i32> = get(row, idx + 1, what)?;
        let micros: Option<i64> = get(row, idx + 2, what)?;
        Ok(match (months, days, micros) {
            (Some(m), Some(d), Some(u)) => Some((m, d, u)),
            _ => None,
        })
    }

    /// Read the catalog rows in one `REPEATABLE READ READ ONLY` transaction,
    /// so every query sees the same snapshot: always the extensions, and the
    /// TimescaleDB rows for `schema` when `with_timescale` is set and the
    /// installed TimescaleDB version is supported.
    async fn read_catalog_rows(
        client: &mut Client,
        schema: &str,
        with_timescale: bool,
    ) -> CliResult<prax_migrate::CatalogRows> {
        use prax_migrate::CatalogRows;
        use prax_migrate::timescale::catalog::{
            ExtensionRow, cols, queries as ts, timescale_version_supported,
        };

        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(|e| {
                CliError::Database(format!("Failed to start the catalog read transaction: {e}"))
            })?;

        let mut rows = CatalogRows {
            extensions: fetch(&tx, ts::EXTENSIONS, &[], "extensions", |r, what| {
                Ok(ExtensionRow {
                    name: get(r, cols::extensions::NAME, what)?,
                    version: get(r, cols::extensions::VERSION, what)?,
                })
            })
            .await?,
            ..Default::default()
        };

        // The Timescale queries read views that older servers lack, so they
        // run only at a supported version.
        let supported = with_timescale
            && rows
                .extensions
                .iter()
                .any(|e| e.name == "timescaledb" && timescale_version_supported(&e.version));
        if supported {
            read_timescale_rows(&tx, schema, &mut rows).await?;
        }

        tx.commit().await.map_err(|e| {
            CliError::Database(format!(
                "Failed to finish the catalog read transaction: {e}"
            ))
        })?;
        Ok(rows)
    }

    /// Read the TimescaleDB catalog rows for `schema` into `rows`.
    ///
    /// The queries are independent reads of the transaction's snapshot, so
    /// they run concurrently and tokio-postgres pipelines them on the
    /// connection.
    async fn read_timescale_rows(
        tx: &Transaction<'_>,
        schema: &str,
        rows: &mut prax_migrate::CatalogRows,
    ) -> CliResult<()> {
        use prax_migrate::timescale::catalog::{
            AggregateRow, ColumnRow, ColumnstoreSettingsRow, DimensionRow, HypertableRow, JobRow,
            ViewRow, cols, queries as ts,
        };

        let s: &[&(dyn ToSql + Sync)] = &[&schema];
        let dimensions_sql = ts::dimensions_sql();
        let jobs_sql = ts::jobs_sql();

        (
            rows.hypertables,
            rows.dimensions,
            rows.columnstore_settings,
            rows.jobs,
            rows.aggregates,
            rows.columns,
            rows.views,
        ) = tokio::try_join!(
            fetch(tx, ts::HYPERTABLES, s, "hypertables", |r, what| {
                Ok(HypertableRow {
                    table: get(r, cols::hypertables::TABLE, what)?,
                    columnstore_enabled: get(r, cols::hypertables::COLUMNSTORE_ENABLED, what)?,
                })
            }),
            fetch(tx, &dimensions_sql, s, "dimensions", |r, what| {
                Ok(DimensionRow {
                    table: get(r, cols::dimensions::TABLE, what)?,
                    column: get(r, cols::dimensions::COLUMN, what)?,
                    is_time: get(r, cols::dimensions::IS_TIME, what)?,
                    interval: interval_at(r, cols::dimensions::CHUNK_INTERVAL, what)?,
                    partitions: get(r, cols::dimensions::PARTITIONS, what)?,
                })
            }),
            fetch(
                tx,
                ts::COLUMNSTORE_SETTINGS,
                s,
                "columnstore settings",
                |r, what| {
                    Ok(ColumnstoreSettingsRow {
                        relation: get(r, cols::columnstore_settings::RELATION, what)?,
                        segment_by: get(r, cols::columnstore_settings::SEGMENT_BY, what)?,
                        order_by: get(r, cols::columnstore_settings::ORDER_BY, what)?,
                    })
                }
            ),
            fetch(tx, &jobs_sql, s, "jobs", |r, what| {
                let proc_name: String = get(r, cols::jobs::PROC_NAME, what)?;
                let relation: String = get(r, cols::jobs::RELATION, what)?;
                let Some(schedule_interval) = interval_at(r, cols::jobs::SCHEDULE_INTERVAL, what)?
                else {
                    return Err(CliError::Database(format!(
                        "Malformed TimescaleDB catalog: the {proc_name} job on \"{relation}\" \
                         has no schedule_interval"
                    )));
                };
                Ok(JobRow {
                    drop_after: interval_at(r, cols::jobs::DROP_AFTER, what)?,
                    after: interval_at(r, cols::jobs::COMPRESS_AFTER, what)?,
                    start_offset: interval_at(r, cols::jobs::START_OFFSET, what)?,
                    end_offset: interval_at(r, cols::jobs::END_OFFSET, what)?,
                    proc_name,
                    relation,
                    schedule_interval,
                })
            }),
            fetch(tx, ts::AGGREGATES, s, "continuous aggregates", |r, what| {
                Ok(AggregateRow {
                    view: get(r, cols::aggregates::VIEW, what)?,
                    hypertable_name: get(r, cols::aggregates::HYPERTABLE, what)?,
                    materialization_hypertable: get(
                        r,
                        cols::aggregates::MATERIALIZATION_HYPERTABLE,
                        what,
                    )?,
                    materialized_only: get(r, cols::aggregates::MATERIALIZED_ONLY, what)?,
                    view_definition: get(r, cols::aggregates::VIEW_DEFINITION, what)?,
                    comment: get(r, cols::aggregates::COMMENT, what)?,
                })
            }),
            fetch(tx, ts::COLUMNS, s, "aggregate columns", |r, what| {
                Ok(ColumnRow {
                    relation: get(r, cols::columns::RELATION, what)?,
                    name: get(r, cols::columns::NAME, what)?,
                    udt_name: get(r, cols::columns::UDT_NAME, what)?,
                    nullable: get(r, cols::columns::NULLABLE, what)?,
                })
            }),
            fetch(tx, ts::VIEWS, s, "views", |r, what| {
                Ok(ViewRow {
                    name: get(r, cols::views::NAME, what)?,
                    is_materialized: get(r, cols::views::IS_MATERIALIZED, what)?,
                })
            }),
        )?;
        Ok(())
    }

    impl PostgresIntrospector {
        /// Read installed extensions and, when `with_timescale` is set and
        /// TimescaleDB 2.18+ ([`prax_migrate::timescale::TIMESCALE_MIN_VERSION`])
        /// is installed, its catalog for `schema`.
        ///
        /// The extension query runs first. Without `with_timescale` no
        /// Timescale query runs and `timescale` is `None`. Otherwise the
        /// Timescale queries run only if the extension is installed at a
        /// supported version (the columnstore settings view does not exist on
        /// older servers); an unsupported version yields a catalog holding
        /// just the extension row so the caller can report the version.
        ///
        /// All queries run in one `REPEATABLE READ READ ONLY` transaction, and
        /// the whole read (after connecting) is bounded by
        /// `CATALOG_READ_TIMEOUT_SECS` (60 s).
        ///
        /// # Errors
        ///
        /// Returns `CliError::Database` when a query fails, the read times
        /// out, or the catalog is malformed.
        pub async fn read_catalog(
            &self,
            schema: &str,
            with_timescale: bool,
        ) -> CliResult<PostgresCatalog> {
            let mut client = self.connect().await?;
            Self::read_catalog_with(&mut client, schema, with_timescale).await
        }

        /// PostgreSQL's form of `requests` (see
        /// [`prax_migrate::canonical`]), in one round trip over a new
        /// connection; nothing is left behind (the batch rolls back).
        ///
        /// # Errors
        ///
        /// Returns the connection error, or `CliError::Database` when the
        /// batch fails as a whole.
        pub async fn canonicalize(
            &self,
            schema: &str,
            requests: &[prax_migrate::CanonicalRequest],
        ) -> CliResult<prax_migrate::CanonicalForms> {
            self.canonicalize_with(schema, requests, &[]).await
        }

        /// [`Self::canonicalize`], the views rendered against the tables as
        /// `changes` leave them
        /// ([`prax_migrate::canonical::canonicalization_sql_with`]).
        ///
        /// # Errors
        ///
        /// As [`Self::canonicalize`].
        pub async fn canonicalize_with(
            &self,
            schema: &str,
            requests: &[prax_migrate::CanonicalRequest],
            changes: &[prax_migrate::TableChange],
        ) -> CliResult<prax_migrate::CanonicalForms> {
            let client = self.connect().await?;
            prax_migrate::canonical::canonicalize_with(&client, schema, requests, changes)
                .await
                // As the database's own are read.
                .map(|forms| forms.map_predicates(|sql| without_schema(sql, schema)))
                .map_err(|e| match e {
                    prax_migrate::MigrationError::Database(message) => CliError::Database(message),
                    other => CliError::Database(other.to_string()),
                })
        }

        /// Introspect the database structure (as
        /// [`Introspector::introspect`]) and read the catalog of the same
        /// schema (as [`Self::read_catalog`]) over one connection.
        ///
        /// # Errors
        ///
        /// Returns the errors of either read.
        pub async fn introspect_with_catalog(
            &self,
            options: &IntrospectionOptions,
            with_timescale: bool,
        ) -> CliResult<(DatabaseSchema, PostgresCatalog)> {
            let mut client = self.connect().await?;
            let schema = options.schema.as_deref().unwrap_or("public");
            let read = async {
                let db_schema = Self::introspect_schema(&client, options).await?;
                let catalog = Self::read_catalog_with(&mut client, schema, with_timescale).await?;
                Ok::<_, CliError>((db_schema, catalog))
            }
            .await;
            match read {
                Ok(read) => Ok(read),
                Err(e) => Err(Self::refine_lock_error(&client, schema, e).await),
            }
        }

        /// After a failed read: `error`, or for one that gave up waiting
        /// for a lock ([`CliError::Locked`], SQLSTATE 55P03 only) the
        /// error naming the tables of `schema` another session holds, when
        /// any.
        async fn refine_lock_error(client: &Client, schema: &str, error: CliError) -> CliError {
            match error {
                CliError::Locked(_) => Self::locked_tables_error(client, schema)
                    .await
                    .unwrap_or(error),
                other => other,
            }
        }

        /// After a failed read: the error naming the tables of `schema`
        /// another session holds an `ACCESS EXCLUSIVE` lock on, when any
        /// (the read gave up after `INTROSPECT_LOCK_TIMEOUT_MS`).
        async fn locked_tables_error(client: &Client, schema: &str) -> Option<CliError> {
            let rows = client
                .query(
                    "SELECT DISTINCT format('%I.%I', n.nspname, c.relname) \
                     FROM pg_locks l \
                     JOIN pg_class c ON c.oid = l.relation \
                     JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE l.mode = 'AccessExclusiveLock' AND l.granted \
                       AND l.pid <> pg_backend_pid() AND n.nspname = $1 \
                     ORDER BY 1",
                    &[&schema],
                )
                .await
                .ok()?;
            let tables: Vec<String> = rows.iter().map(|r| r.get::<_, String>(0)).collect();
            if tables.is_empty() {
                return None;
            }
            let subject = if tables.len() == 1 {
                format!("table {} is", tables[0])
            } else {
                format!("tables {} are", tables.join(", "))
            };
            Some(CliError::Locked(format!(
                "could not read the database: {subject} locked by another session (ACCESS \
                 EXCLUSIVE), and reading gave up after waiting {} ms for the lock \
                 (lock_timeout). Nothing was written; run the command again once the lock is \
                 released.",
                super::INTROSPECT_LOCK_TIMEOUT_MS
            )))
        }

        /// [`Self::read_catalog`] over an open connection.
        /// The installed extensions (but `plpgsql`) schema `schema` holds
        /// (installed in it) or whose objects its relations use: a
        /// column's type (or array of it), an index's operator class or
        /// access method, a function a column default calls. Sorted.
        async fn used_extensions(client: &Client, schema: &str) -> CliResult<Vec<String>> {
            const USED_EXTENSIONS: &str = "\
                SELECT e.extname::text FROM pg_extension e \
                WHERE e.extname <> 'plpgsql' AND ( \
                  e.extnamespace = (SELECT oid FROM pg_namespace WHERE nspname = $1) \
                  OR EXISTS ( \
                    SELECT 1 FROM pg_depend m \
                    WHERE m.refclassid = 'pg_extension'::regclass AND m.refobjid = e.oid \
                      AND m.deptype = 'e' AND ( \
                        (m.classid = 'pg_type'::regclass AND EXISTS ( \
                          SELECT 1 FROM pg_attribute a \
                          JOIN pg_class c ON c.oid = a.attrelid \
                          JOIN pg_namespace n ON n.oid = c.relnamespace \
                          JOIN pg_type t ON t.oid = a.atttypid \
                          WHERE n.nspname = $1 AND a.attnum > 0 AND NOT a.attisdropped \
                            AND (a.atttypid = m.objid OR t.typelem = m.objid))) \
                        OR (m.classid = 'pg_opclass'::regclass AND EXISTS ( \
                          SELECT 1 FROM pg_index i \
                          JOIN pg_class c ON c.oid = i.indrelid \
                          JOIN pg_namespace n ON n.oid = c.relnamespace \
                          WHERE n.nspname = $1 AND m.objid = ANY (i.indclass::oid[]))) \
                        OR (m.classid = 'pg_am'::regclass AND EXISTS ( \
                          SELECT 1 FROM pg_class ic \
                          JOIN pg_namespace n ON n.oid = ic.relnamespace \
                          WHERE n.nspname = $1 AND ic.relkind = 'i' AND ic.relam = m.objid)) \
                        OR (m.classid = 'pg_proc'::regclass AND EXISTS ( \
                          SELECT 1 FROM pg_depend d \
                          JOIN pg_attrdef ad ON ad.oid = d.objid \
                          JOIN pg_class c ON c.oid = ad.adrelid \
                          JOIN pg_namespace n ON n.oid = c.relnamespace \
                          WHERE d.classid = 'pg_attrdef'::regclass \
                            AND d.refclassid = 'pg_proc'::regclass \
                            AND d.refobjid = m.objid AND n.nspname = $1))))) \
                ORDER BY 1";
            let rows = client
                .query(USED_EXTENSIONS, &[&schema])
                .await
                .map_err(|e| {
                    CliError::Database(format!(
                        "Failed to read the extensions schema \"{schema}\" uses: {e}"
                    ))
                })?;
            Ok(rows.iter().map(|r| r.get::<_, String>(0)).collect())
        }

        async fn read_catalog_with(
            client: &mut Client,
            schema: &str,
            with_timescale: bool,
        ) -> CliResult<PostgresCatalog> {
            let rows = tokio::time::timeout(
                std::time::Duration::from_secs(CATALOG_READ_TIMEOUT_SECS),
                read_catalog_rows(client, schema, with_timescale),
            )
            .await
            .map_err(|_| {
                CliError::Database(format!(
                    "Timed out after {CATALOG_READ_TIMEOUT_SECS}s reading the Postgres \
                     extensions and TimescaleDB catalog"
                ))
            })??;

            let extensions: Vec<String> = rows.extensions.iter().map(|e| e.name.clone()).collect();
            let used_extensions = Self::used_extensions(client, schema).await?;
            if !with_timescale {
                return Ok(PostgresCatalog {
                    extensions,
                    used_extensions,
                    timescale: None,
                });
            }

            let timescale = prax_migrate::TimescaleCatalog::from_rows(rows).map_err(|e| {
                CliError::Database(format!("Failed to read TimescaleDB catalog: {e}"))
            })?;
            Ok(PostgresCatalog {
                extensions,
                used_extensions,
                timescale,
            })
        }
    }

    impl Introspector for PostgresIntrospector {
        async fn introspect(&self, options: &IntrospectionOptions) -> CliResult<DatabaseSchema> {
            let client = self.connect().await?;
            match Self::introspect_schema(&client, options).await {
                Ok(schema) => Ok(schema),
                Err(e) => {
                    let schema = options.schema.as_deref().unwrap_or("public");
                    Err(Self::refine_lock_error(&client, schema, e).await)
                }
            }
        }
    }

    impl PostgresIntrospector {
        /// Run `read` with only `pg_catalog` searched, the connection's
        /// `search_path` restored after (whether `read` failed or not):
        /// PostgreSQL's definition of a view then names every relation
        /// qualified, as the record of a view prax created holds it.
        async fn with_catalog_search_path<T>(
            client: &Client,
            read: impl std::future::Future<Output = CliResult<T>>,
        ) -> CliResult<T> {
            let path: String = client
                .query_one("SELECT current_setting('search_path')", &[])
                .await
                .map_err(|e| db_err("the search path", e))?
                .get(0);
            client
                .execute("SELECT set_config('search_path', 'pg_catalog', false)", &[])
                .await
                .map_err(|e| db_err("the search path", e))?;
            let result = read.await;
            client
                .execute("SELECT set_config('search_path', $1, false)", &[&path])
                .await
                .map_err(|e| db_err("the search path", e))?;
            result
        }

        /// The indexes of one relation from its rows of the index query
        /// (one per key or `INCLUDE` column, in key order), sorted by name.
        fn index_infos(rows: Vec<Row>, schema: &str) -> Vec<IndexInfo> {
            let mut idx_map: HashMap<String, IndexInfo> = HashMap::new();
            for idx_row in rows {
                let idx_name: String = idx_row.get(0);
                let col_name: Option<String> = idx_row.get(1);
                let is_unique: bool = idx_row.get(2);
                let is_primary: bool = idx_row.get(3);
                let idx_type: Option<String> = idx_row.try_get(4).ok();
                let filter: Option<String> = idx_row.try_get(5).ok().flatten();
                let filter = filter.map(|sql| without_schema(&sql, schema));
                let opclass: Option<String> = idx_row.try_get(7).ok().flatten();
                let opclass_is_default: bool = idx_row.try_get(8).unwrap_or(true);
                let options: String = idx_row.try_get(9).unwrap_or_default();
                let nulls_not_distinct: bool = idx_row.try_get(10).unwrap_or(false);
                let is_constraint: bool = idx_row.try_get(11).unwrap_or(false);
                let has_expressions: bool = idx_row.try_get(12).unwrap_or(false);
                let is_key: bool = idx_row.try_get(13).unwrap_or(true);
                let sort_option: i32 = idx_row.try_get(14).unwrap_or(0);
                let collation: Option<String> = idx_row.try_get(15).ok().flatten();
                let expression: Option<String> = idx_row.try_get(16).ok().flatten();
                let expression = expression.map(|sql| without_schema(&sql, schema));
                let is_exclusion: bool = idx_row.try_get(17).unwrap_or(false);
                // PostgreSQL gives an expression the one collation of its
                // columns that is not the default.
                let read = expression.as_deref().and_then(expression_columns);
                let collation = match (&expression, read) {
                    // Not read, it is left alone for that.
                    (Some(_), None) => None,
                    (Some(_), Some(columns)) => {
                        let names: Vec<String> = idx_row.try_get(19).unwrap_or_default();
                        let collations: Vec<i64> = idx_row.try_get(20).unwrap_or_default();
                        let mut own: Vec<i64> = names
                            .iter()
                            .zip(collations)
                            .filter(|(name, _)| columns.contains(name))
                            .map(|(_, collation)| collation)
                            .collect();
                        own.sort_unstable();
                        own.dedup();
                        let expected = match own.as_slice() {
                            [one] => *one,
                            _ => DEFAULT_COLLATION,
                        };
                        let used: i64 = idx_row.try_get(18).unwrap_or(0);
                        collation.filter(|_| used != expected)
                    }
                    (None, _) => collation,
                };

                let idx = idx_map
                    .entry(idx_name.clone())
                    .or_insert_with(|| IndexInfo {
                        name: idx_name,
                        columns: Vec::new(),
                        is_unique,
                        is_primary,
                        index_type: idx_type,
                        filter,
                        nulls_not_distinct,
                        is_constraint,
                        options: options
                            .split(',')
                            .filter(|o| !o.is_empty())
                            .map(str::to_string)
                            .collect(),
                        is_exclusion,
                        has_expressions,
                        include: Vec::new(),
                    });

                // A system column's key is neither.
                if col_name.is_none() && expression.is_none() {
                    continue;
                }
                let col_name = col_name.unwrap_or_default();
                if !is_key {
                    idx.include.push(col_name);
                    continue;
                }
                idx.columns.push(IndexColumn {
                    name: col_name,
                    expression,
                    order: if sort_option & 1 != 0 {
                        SortOrder::Desc
                    } else {
                        SortOrder::Asc
                    },
                    nulls: if sort_option & 2 != 0 {
                        NullsOrder::First
                    } else {
                        NullsOrder::Last
                    },
                    opclass,
                    opclass_is_default,
                    collation,
                });
            }

            let mut indexes: Vec<IndexInfo> = idx_map.into_values().collect();
            indexes.sort_by(|a, b| a.name.cmp(&b.name));
            indexes
        }

        /// Introspect the tables, enums and views of `options.schema`
        /// (default `public`) over an open connection.
        async fn introspect_schema(
            client: &Client,
            options: &IntrospectionOptions,
        ) -> CliResult<DatabaseSchema> {
            let schema_name = options.schema.as_deref().unwrap_or("public");
            // The real database name for the pulled schema's header (never
            // the URL, which may carry credentials).
            let database_name: String = client
                .query_one("SELECT current_database()::text", &[])
                .await
                .map_err(|e| CliError::Database(format!("Failed to read the database name: {e}")))?
                .get(0);

            let mut db_schema = DatabaseSchema {
                name: database_name,
                schema: Some(schema_name.to_string()),
                ..Default::default()
            };

            // Get tables
            let tables_sql = queries::tables_query(DatabaseType::PostgreSQL, Some(schema_name));
            let table_rows = client
                .query(&tables_sql, &[])
                .await
                .map_err(|e| db_err("tables", e))?;

            // A partitioned table is one table: its partitions (and their
            // indexes, attached to its own) are part of it, never tables of
            // their own, so neither pulled nor diffed (a migration never
            // alters or drops one). TimescaleDB's chunks are inheritance
            // children in their own schema, not partitions.
            // Partition -> the table it is a partition of.
            let partitions: std::collections::BTreeMap<String, String> = client
                .query(
                    "SELECT c.relname::text, p.relname::text FROM pg_class c \
                     JOIN pg_namespace n ON n.oid = c.relnamespace \
                     JOIN pg_inherits i ON i.inhrelid = c.oid \
                     JOIN pg_class p ON p.oid = i.inhparent \
                     WHERE n.nspname = $1 AND c.relispartition AND c.relkind IN ('r', 'p')",
                    &[&schema_name],
                )
                .await
                .map_err(|e| db_err("partitions", e))?
                .iter()
                .map(|r| (r.get(0), r.get(1)))
                .collect();
            // A model the schema declares for a partition cannot be
            // created, altered or dropped as a table of its own.
            if let Some((partition, parent)) = partitions
                .iter()
                .find(|(partition, _)| options.declared_tables.contains(*partition))
            {
                return Err(CliError::Schema(format!(
                    "table {partition} is a partition of {parent}; declare the parent instead"
                )));
            }

            for row in table_rows {
                let table_name: String = row.get(0);
                if partitions.contains_key(&table_name) {
                    continue;
                }

                // Apply filters
                if let Some(ref pattern) = options.table_filter
                    && !matches_pattern(&table_name, pattern)
                {
                    continue;
                }
                if let Some(ref exclude) = options.exclude_pattern
                    && matches_pattern(&table_name, exclude)
                {
                    continue;
                }

                let comment: Option<String> = row.try_get(1).ok();

                db_schema.tables.push(TableInfo {
                    name: table_name,
                    schema: Some(schema_name.to_string()),
                    comment: if options.include_comments {
                        comment
                    } else {
                        None
                    },
                    ..Default::default()
                });
            }

            // Fetch columns, primary keys, foreign keys, and indexes for the
            // whole schema in one query each, then group rows by table in
            // memory: 4 round-trips total instead of 4 per table. The table
            // name is appended as the last selected column and used as the
            // first ORDER BY key so grouped rows keep the exact per-table
            // ordering of the original per-table queries. An enum of another
            // schema is named with it: it is not the one of its name here.
            let cols_sql = "SELECT \
                    c.column_name, \
                    c.data_type, \
                    CASE WHEN COALESCE(e.typtype, ty.typtype) = 'e' \
                            AND c.udt_schema <> c.table_schema \
                        THEN CASE WHEN e.oid IS NULL THEN '' ELSE '_' END || c.udt_schema \
                            || '.' || COALESCE(e.typname, ty.typname) \
                        ELSE c.udt_name::text END, \
                    c.is_nullable = 'YES' as nullable, \
                    c.column_default, \
                    c.character_maximum_length, \
                    c.numeric_precision, \
                    c.numeric_scale, \
                    c.datetime_precision, \
                    col_description((quote_ident(c.table_schema) || '.' || quote_ident(c.table_name))::regclass, c.ordinal_position) as comment, \
                    CASE WHEN c.column_default LIKE 'nextval%' THEN true ELSE false END as auto_increment, \
                    c.table_name, \
                    (SELECT format_type(a.atttypid, a.atttypmod) FROM pg_catalog.pg_attribute a \
                      WHERE a.attrelid = (quote_ident(c.table_schema) || '.' || quote_ident(c.table_name))::regclass \
                        AND a.attname = c.column_name) as full_type, \
                    (SELECT a.attgenerated::text || pg_get_expr(d.adbin, d.adrelid) \
                      FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_attrdef d \
                        ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                      WHERE a.attrelid = (quote_ident(c.table_schema) || '.' || quote_ident(c.table_name))::regclass \
                        AND a.attname = c.column_name AND a.attgenerated <> '') as generated \
                 FROM information_schema.columns c \
                 LEFT JOIN pg_catalog.pg_type ty ON ty.typname = c.udt_name \
                    AND ty.typnamespace = (SELECT oid FROM pg_catalog.pg_namespace \
                        WHERE nspname = c.udt_schema) \
                 LEFT JOIN pg_catalog.pg_type e ON e.oid = ty.typelem AND ty.typlen = -1 \
                 WHERE c.table_schema = $1 \
                 ORDER BY c.table_name, c.ordinal_position";
            let col_rows = client
                .query(cols_sql, &[&schema_name])
                .await
                .map_err(|e| db_err("columns", e))?;

            let mut columns_by_table: HashMap<String, Vec<Row>> = HashMap::new();
            for col_row in col_rows {
                let table_name: String = col_row.get(11);
                columns_by_table
                    .entry(table_name)
                    .or_default()
                    .push(col_row);
            }

            let pk_sql = "SELECT a.attname as column_name, c.relname as table_name \
                 FROM pg_index i \
                 JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
                 JOIN pg_class c ON c.oid = i.indrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE i.indisprimary AND n.nspname = $1 \
                 ORDER BY c.relname, array_position(i.indkey, a.attnum)";
            let pk_rows = client
                .query(pk_sql, &[&schema_name])
                .await
                .map_err(|e| db_err("primary keys", e))?;

            let mut pks_by_table: HashMap<String, Vec<Row>> = HashMap::new();
            for pk_row in pk_rows {
                let table_name: String = pk_row.get(1);
                pks_by_table.entry(table_name).or_default().push(pk_row);
            }

            // One row per column pair of each foreign key, in key order,
            // read from `pg_constraint`: `information_schema`'s
            // `constraint_column_usage` has no column order, so joining it
            // to `key_column_usage` paired every column of a composite key
            // with every referenced one (and matched constraint names across
            // schemas). A key's clones (`conparentid`: one per partition of
            // a partitioned table it references or is on) are part of it.
            let fk_sql = "SELECT \
                    c.conname::text AS constraint_name, \
                    a.attname::text AS column_name, \
                    rt.relname::text AS referenced_table, \
                    rn.nspname::text AS referenced_schema, \
                    ra.attname::text AS referenced_column, \
                    CASE c.confdeltype WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE' \
                        WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' \
                        ELSE 'NO ACTION' END AS delete_rule, \
                    CASE c.confupdtype WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE' \
                        WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' \
                        ELSE 'NO ACTION' END AS update_rule, \
                    t.relname::text AS table_name, \
                    c.condeferrable AS deferrable, \
                    c.condeferred AS initially_deferred \
                 FROM pg_constraint c \
                 JOIN pg_class t ON t.oid = c.conrelid \
                 JOIN pg_namespace n ON n.oid = t.relnamespace \
                 JOIN pg_class rt ON rt.oid = c.confrelid \
                 JOIN pg_namespace rn ON rn.oid = rt.relnamespace \
                 CROSS JOIN LATERAL unnest(c.conkey, c.confkey) \
                    WITH ORDINALITY AS k(attnum, refattnum, ord) \
                 JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum \
                 JOIN pg_attribute ra ON ra.attrelid = c.confrelid AND ra.attnum = k.refattnum \
                 WHERE c.contype = 'f' AND n.nspname = $1 AND c.conparentid = 0 \
                 ORDER BY t.relname, c.conname, k.ord";
            let fk_rows = client
                .query(fk_sql, &[&schema_name])
                .await
                .map_err(|e| db_err("foreign keys", e))?;

            let mut fks_by_table: HashMap<String, Vec<Row>> = HashMap::new();
            for fk_row in fk_rows {
                let table_name: String = fk_row.get(7);
                fks_by_table.entry(table_name).or_default().push(fk_row);
            }

            // CHECK constraints of the table's own (a partition's or child
            // table's, only inherited, are the parent's; one that is both
            // cannot be dropped). What a schema's
            // `@@check` does not say is added to the condition, which makes
            // it one a schema cannot declare.
            let check_sql = "SELECT t.relname::text, c.conname::text, \
                    pg_get_expr(c.conbin, c.conrelid) \
                        || CASE WHEN c.connoinherit THEN ' NO INHERIT' ELSE '' END \
                        || CASE WHEN c.coninhcount > 0 THEN ' INHERITED' ELSE '' END \
                        || CASE WHEN c.convalidated THEN '' ELSE ' NOT VALID' END \
                        || CASE WHEN to_jsonb(c) ->> 'conenforced' = 'false' \
                            THEN ' NOT ENFORCED' ELSE '' END \
                 FROM pg_constraint c \
                 JOIN pg_class t ON t.oid = c.conrelid \
                 JOIN pg_namespace n ON n.oid = t.relnamespace \
                 WHERE c.contype = 'c' AND n.nspname = $1 AND c.conislocal \
                 ORDER BY t.relname, c.conname";
            let check_rows = client
                .query(check_sql, &[&schema_name])
                .await
                .map_err(|e| db_err("check constraints", e))?;
            let mut checks_by_table: HashMap<String, Vec<CheckConstraint>> = HashMap::new();
            for row in check_rows {
                checks_by_table
                    .entry(row.get(0))
                    .or_default()
                    .push(CheckConstraint {
                        name: row.get(1),
                        expression: without_schema(row.get(2), schema_name),
                    });
            }

            // Each key column's operator class (`indclass` is indexed like
            // `indkey`) and whether it is its type's default; the storage
            // parameters; whether a UNIQUE constraint owns the index;
            // `NULLS NOT DISTINCT` (PostgreSQL 15+: read through `to_jsonb`
            // so older servers report false); whether a key is an
            // expression, and each that is (no column then); whether each
            // column is a key or an INCLUDE one;
            // its sort options (`indoption`: 1 DESC, 2 NULLS FIRST); and
            // the collation it uses when that is not the column's own (for an
            // expression, any: `index_infos` compares it with that of the
            // columns in it, of which the collated ones are read). A
            // partition's index attached to its table's (`relispartition`)
            // is part of that one.
            let idx_sql = "SELECT \
                    i.relname as index_name, \
                    a.attname as column_name, \
                    ix.indisunique as is_unique, \
                    ix.indisprimary as is_primary, \
                    am.amname as index_type, \
                    pg_get_expr(ix.indpred, ix.indrelid) as filter, \
                    t.relname as table_name, \
                    oc.opcname::text as opclass, \
                    COALESCE(oc.opcdefault, true) as opclass_is_default, \
                    COALESCE(array_to_string(i.reloptions, ','), '') as options, \
                    COALESCE((to_jsonb(ix) ->> 'indnullsnotdistinct')::boolean, false) \
                        as nulls_not_distinct, \
                    EXISTS (SELECT 1 FROM pg_constraint co \
                        WHERE co.conindid = ix.indexrelid AND co.conrelid = ix.indrelid \
                          AND co.contype = 'u') as is_constraint, \
                    ix.indexprs IS NOT NULL as has_expressions, \
                    k.pos < ix.indnkeyatts as is_key, \
                    COALESCE(ix.indoption[k.pos], 0)::int4 as sort_option, \
                    (SELECT coll.collname::text FROM pg_collation coll \
                        WHERE coll.oid = ix.indcollation[k.pos] \
                          AND coll.oid IS DISTINCT FROM a.attcollation) as collation, \
                    CASE WHEN ix.indkey[k.pos] = 0 \
                        THEN pg_get_indexdef(ix.indexrelid, k.pos + 1, false) END as expression, \
                    EXISTS (SELECT 1 FROM pg_constraint co \
                        WHERE co.conindid = ix.indexrelid AND co.conrelid = ix.indrelid \
                          AND co.contype = 'x') as is_exclusion, \
                    ix.indcollation[k.pos]::int8 as collation_oid, \
                    CASE WHEN ix.indkey[k.pos] = 0 THEN ARRAY(SELECT c.attname::text \
                        FROM pg_attribute c WHERE c.attrelid = t.oid AND c.attnum > 0 \
                          AND c.attcollation NOT IN (0, 100) ORDER BY c.attnum) END \
                        as collated_columns, \
                    CASE WHEN ix.indkey[k.pos] = 0 THEN ARRAY(SELECT c.attcollation::int8 \
                        FROM pg_attribute c WHERE c.attrelid = t.oid AND c.attnum > 0 \
                          AND c.attcollation NOT IN (0, 100) ORDER BY c.attnum) END \
                        as column_collations \
                 FROM pg_index ix \
                 JOIN pg_class t ON t.oid = ix.indrelid \
                 JOIN pg_class i ON i.oid = ix.indexrelid \
                 JOIN pg_namespace n ON n.oid = t.relnamespace \
                 JOIN pg_am am ON i.relam = am.oid \
                 CROSS JOIN LATERAL generate_series(0, ix.indnatts - 1) AS k(pos) \
                 LEFT JOIN pg_attribute a \
                    ON a.attrelid = t.oid AND a.attnum > 0 AND a.attnum = ix.indkey[k.pos] \
                 LEFT JOIN pg_opclass oc ON oc.oid = ix.indclass[k.pos] \
                 WHERE n.nspname = $1 AND NOT i.relispartition \
                 ORDER BY t.relname, i.relname, k.pos";
            let idx_rows = client
                .query(idx_sql, &[&schema_name])
                .await
                .map_err(|e| db_err("indexes", e))?;

            let mut indexes_by_table: HashMap<String, Vec<Row>> = HashMap::new();
            for idx_row in idx_rows {
                let table_name: String = idx_row.get(6);
                indexes_by_table
                    .entry(table_name)
                    .or_default()
                    .push(idx_row);
            }

            // Populate each table from the pre-fetched rows.
            for table in &mut db_schema.tables {
                for col_row in columns_by_table.remove(&table.name).unwrap_or_default() {
                    let col_name: String = col_row.get(0);
                    let data_type: String = col_row.get(1);
                    let udt_name: String = col_row.get(2);
                    let nullable: bool = col_row.get(3);
                    let default: Option<String> = col_row.try_get(4).ok();
                    let max_length: Option<i32> = col_row.try_get(5).ok();
                    let precision: Option<i32> = col_row.try_get(6).ok();
                    let scale: Option<i32> = col_row.try_get(7).ok();
                    let datetime_precision: Option<i32> = col_row.try_get(8).ok();
                    let comment: Option<String> = col_row.try_get(9).ok();
                    let auto_increment: bool = col_row.try_get(10).unwrap_or(false);
                    let full_type: Option<String> = col_row.try_get(12).ok().flatten();
                    // information_schema reports no length, precision or
                    // vector dimensions for an array's element or a vector
                    // column: read them from the formatted type.
                    let (max_length, precision, scale, datetime_precision) =
                        postgres_type_modifiers(
                            &data_type,
                            &udt_name,
                            full_type.as_deref(),
                            (max_length, precision, scale, datetime_precision),
                        );

                    // An array's udt name is `_element`.
                    let normalized = normalize_type(
                        DatabaseType::PostgreSQL,
                        &postgres_column_type(&data_type, &udt_name),
                        max_length,
                        precision,
                        scale,
                    );

                    table.columns.push(ColumnInfo {
                        name: col_name,
                        db_type: data_type,
                        udt_name: Some(udt_name),
                        normalized_type: normalized,
                        nullable,
                        default,
                        auto_increment,
                        max_length,
                        precision,
                        scale,
                        datetime_precision,
                        generated: col_row.get::<_, Option<String>>(13).and_then(|g| {
                            // `s` or `v`, then the expression.
                            let (kind, expression) = g.split_at_checked(1)?;
                            Some(prax_query::introspection::GeneratedColumn {
                                expression: expression.to_string(),
                                stored: kind == "s",
                            })
                        }),
                        comment: if options.include_comments {
                            comment
                        } else {
                            None
                        },
                        ..Default::default()
                    });
                }

                table.check_constraints = checks_by_table.remove(&table.name).unwrap_or_default();

                for pk_row in pks_by_table.remove(&table.name).unwrap_or_default() {
                    let col_name: String = pk_row.get(0);
                    table.primary_key.push(col_name.clone());

                    // Mark column as primary key
                    if let Some(col) = table.columns.iter_mut().find(|c| c.name == col_name) {
                        col.is_primary_key = true;
                    }
                }

                let mut fk_map: HashMap<String, ForeignKeyInfo> = HashMap::new();
                let mut fk_into_partition: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                for fk_row in fks_by_table.remove(&table.name).unwrap_or_default() {
                    let constraint_name: String = fk_row.get(0);
                    let column_name: String = fk_row.get(1);
                    let ref_table: String = fk_row.get(2);
                    let ref_schema: Option<String> = fk_row.try_get(3).ok();
                    let ref_column: String = fk_row.get(4);
                    let delete_rule: String = fk_row.get(5);
                    let update_rule: String = fk_row.get(6);
                    let deferrable: bool = fk_row.get(8);
                    let initially_deferred: bool = fk_row.get(9);

                    // A key into one partition, not its partitioned table:
                    // the partition is no model, so the key is left out
                    // (as one into an unsupported table), with a warning.
                    if ref_schema.as_deref() == Some(schema_name)
                        && let Some(parent) = partitions.get(&ref_table)
                    {
                        if fk_into_partition.insert(constraint_name.clone()) {
                            crate::output::warn(&format!(
                                "foreign key \"{constraint_name}\" of table \"{}\" references \
                                 \"{ref_table}\", a partition of \"{parent}\", which is no model \
                                 of its own; it is not in the pulled schema, and migrations never \
                                 create, alter or drop it",
                                table.name
                            ));
                        }
                        continue;
                    }

                    let fk =
                        fk_map
                            .entry(constraint_name.clone())
                            .or_insert_with(|| ForeignKeyInfo {
                                name: constraint_name,
                                columns: Vec::new(),
                                referenced_table: ref_table,
                                referenced_schema: ref_schema,
                                referenced_columns: Vec::new(),
                                on_delete: ReferentialAction::from_str(&delete_rule),
                                on_update: ReferentialAction::from_str(&update_rule),
                                deferrable,
                                initially_deferred,
                            });

                    fk.columns.push(column_name);
                    fk.referenced_columns.push(ref_column);
                }

                // Grouped in a map: sort by name, so the schema (and the
                // warnings about it) come out the same way every run.
                table.foreign_keys = fk_map.into_values().collect();
                table.foreign_keys.sort_by(|a, b| a.name.cmp(&b.name));

                table.indexes = Self::index_infos(
                    indexes_by_table.remove(&table.name).unwrap_or_default(),
                    schema_name,
                );
            }

            // Get enums
            let enums_sql = queries::enums_query(Some(schema_name));
            let enum_rows = client
                .query(&enums_sql, &[])
                .await
                .map_err(|e| db_err("enums", e))?;

            let mut enum_map: HashMap<String, EnumInfo> = HashMap::new();
            for enum_row in enum_rows {
                let enum_name: String = enum_row.get(0);
                let enum_value: String = enum_row.get(1);

                let enum_info = enum_map
                    .entry(enum_name.clone())
                    .or_insert_with(|| EnumInfo {
                        name: enum_name,
                        schema: Some(schema_name.to_string()),
                        values: Vec::new(),
                    });

                enum_info.values.push(enum_value);
            }

            db_schema.enums = enum_map.into_values().collect();
            db_schema.enums.sort_by(|a, b| a.name.cmp(&b.name));

            // The sequences of the schema, but an identity column's and an
            // extension's.
            let sequence_rows = client
                .query(
                    "SELECT c.relname::text, format_type(s.seqtypid, NULL), s.seqstart, \
                        s.seqincrement, s.seqmin, s.seqmax, s.seqcache, s.seqcycle, \
                        ARRAY(SELECT t.relname::text FROM pg_depend d \
                            JOIN pg_attrdef ad ON ad.oid = d.objid \
                            JOIN pg_class t ON t.oid = ad.adrelid \
                            WHERE d.classid = 'pg_attrdef'::regclass \
                              AND d.refclassid = 'pg_class'::regclass AND d.refobjid = c.oid \
                            ORDER BY ad.adrelid, ad.adnum), \
                        ARRAY(SELECT a.attname::text FROM pg_depend d \
                            JOIN pg_attrdef ad ON ad.oid = d.objid \
                            JOIN pg_attribute a ON a.attrelid = ad.adrelid AND a.attnum = ad.adnum \
                            WHERE d.classid = 'pg_attrdef'::regclass \
                              AND d.refclassid = 'pg_class'::regclass AND d.refobjid = c.oid \
                            ORDER BY ad.adrelid, ad.adnum), \
                        t.relname::text, a.attname::text \
                     FROM pg_sequence s JOIN pg_class c ON c.oid = s.seqrelid \
                     JOIN pg_namespace n ON n.oid = c.relnamespace \
                     LEFT JOIN pg_depend o ON o.classid = 'pg_class'::regclass \
                         AND o.objid = c.oid AND o.refclassid = 'pg_class'::regclass \
                         AND o.deptype = 'a' \
                     LEFT JOIN pg_class t ON t.oid = o.refobjid \
                     LEFT JOIN pg_attribute a ON a.attrelid = o.refobjid \
                         AND a.attnum = o.refobjsubid \
                     WHERE n.nspname = $1 AND NOT EXISTS (SELECT 1 FROM pg_depend d \
                         WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid \
                           AND d.deptype IN ('i', 'e')) \
                     ORDER BY 1",
                    &[&schema_name],
                )
                .await
                .map_err(|e| db_err("sequences", e))?;
            db_schema.sequences = sequence_rows
                .iter()
                .map(|row| {
                    let tables: Vec<String> = row.get(8);
                    let columns: Vec<String> = row.get(9);
                    SequenceInfo {
                        name: row.get(0),
                        schema: Some(schema_name.to_string()),
                        data_type: row.get(1),
                        start: row.get(2),
                        increment: row.get(3),
                        min_value: Some(row.get(4)),
                        max_value: Some(row.get(5)),
                        cache: Some(row.get(6)),
                        cycle: row.get(7),
                        used_by: tables.into_iter().zip(columns).collect(),
                        owned_by: row.get::<_, Option<String>>(10).zip(row.get(11)),
                    }
                })
                .collect();

            // Get views: every view and materialized view of the schema
            // but an extension's, with PostgreSQL's definition and comment.
            if options.include_views || options.include_materialized_views {
                let views_sql = format!(
                    "SELECT c.relname::text, c.relkind = 'm', pg_get_viewdef(c.oid), \
                     obj_description(c.oid, 'pg_class') \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE n.nspname = $1 AND c.relkind IN ('v', 'm') AND {} \
                     ORDER BY 1",
                    queries::not_extension_member("'pg_class'", "c.oid")
                );
                let view_rows = Self::with_catalog_search_path(client, async {
                    client
                        .query(&views_sql, &[&schema_name])
                        .await
                        .map_err(|e| db_err("views", e))
                })
                .await?;

                for view_row in view_rows {
                    let view_name: String = view_row.get(0);
                    let is_materialized: bool = view_row.get(1);
                    let viewdef: Option<String> = view_row.get(2);
                    let comment: Option<String> = view_row.get(3);

                    if is_materialized && !options.include_materialized_views {
                        continue;
                    }
                    if !is_materialized && !options.include_views {
                        continue;
                    }

                    // A view prax created records its SQL as written in its
                    // comment: that is its definition (PostgreSQL's own is
                    // reformatted, so it would never match the schema's),
                    // unless PostgreSQL's definition is no longer the one
                    // recorded with it (it was changed by hand): then
                    // PostgreSQL's, so the schema's view replaces it.
                    let read = comment
                        .as_deref()
                        .map(prax_migrate::sql::parse_view_comment)
                        .unwrap_or_default();
                    let definition = match (read.sql, read.viewdef) {
                        (Some(sql), Some(recorded)) if Some(&recorded) == viewdef.as_ref() => {
                            Some(sql)
                        }
                        (Some(sql), None) => Some(sql),
                        _ => viewdef.clone(),
                    };

                    db_schema.views.push(ViewInfo {
                        name: view_name,
                        schema: Some(schema_name.to_string()),
                        definition,
                        is_materialized,
                        comment: read.text,
                        viewdef,
                        ..Default::default()
                    });
                }

                // Their columns, from `pg_attribute` (`information_schema`
                // has no materialized view's), in `information_schema`'s
                // terms, as a table's are read.
                let column_rows = client
                    .query(
                        "SELECT c.relname::text, a.attname::text, \
                            CASE WHEN t.typelem <> 0 AND t.typlen = -1 THEN 'ARRAY' \
                                WHEN tn.nspname = 'pg_catalog' \
                                    THEN format_type(a.atttypid, NULL) \
                                ELSE 'USER-DEFINED' END, \
                            CASE WHEN COALESCE(e.typtype, t.typtype) = 'e' \
                                    AND tn.oid <> n.oid \
                                THEN CASE WHEN e.oid IS NULL THEN '' ELSE '_' END || tn.nspname \
                                    || '.' || COALESCE(e.typname, t.typname) \
                                ELSE t.typname::text END, NOT a.attnotnull, \
                            information_schema._pg_char_max_length(a.atttypid, a.atttypmod), \
                            information_schema._pg_numeric_precision(a.atttypid, a.atttypmod), \
                            information_schema._pg_numeric_scale(a.atttypid, a.atttypmod), \
                            information_schema._pg_datetime_precision(a.atttypid, a.atttypmod), \
                            format_type(a.atttypid, a.atttypmod) \
                         FROM pg_attribute a \
                         JOIN pg_class c ON c.oid = a.attrelid \
                         JOIN pg_namespace n ON n.oid = c.relnamespace \
                         JOIN pg_type t ON t.oid = a.atttypid \
                         JOIN pg_namespace tn ON tn.oid = t.typnamespace \
                         LEFT JOIN pg_type e ON e.oid = t.typelem AND t.typlen = -1 \
                         WHERE n.nspname = $1 AND c.relkind IN ('v', 'm') \
                            AND a.attnum > 0 AND NOT a.attisdropped \
                         ORDER BY c.relname, a.attnum",
                        &[&schema_name],
                    )
                    .await
                    .map_err(|e| db_err("view columns", e))?;
                for row in column_rows {
                    let view_name: String = row.get(0);
                    let Some(view) = db_schema.views.iter_mut().find(|v| v.name == view_name)
                    else {
                        continue;
                    };
                    let data_type: String = row.get(2);
                    let udt_name: String = row.get(3);
                    let full_type: Option<String> = row.get(9);
                    let (max_length, precision, scale, datetime_precision) =
                        postgres_type_modifiers(
                            &data_type,
                            &udt_name,
                            full_type.as_deref(),
                            (row.get(5), row.get(6), row.get(7), row.get(8)),
                        );
                    view.columns.push(ColumnInfo {
                        name: row.get(1),
                        normalized_type: normalize_type(
                            DatabaseType::PostgreSQL,
                            &postgres_column_type(&data_type, &udt_name),
                            max_length,
                            precision,
                            scale,
                        ),
                        db_type: data_type,
                        udt_name: Some(udt_name),
                        nullable: row.get(4),
                        max_length,
                        precision,
                        scale,
                        datetime_precision,
                        ..Default::default()
                    });
                }

                // A materialized view's indexes, read with the tables'.
                for view in &mut db_schema.views {
                    view.indexes = Self::index_infos(
                        indexes_by_table.remove(&view.name).unwrap_or_default(),
                        schema_name,
                    );
                }

                // What each view reads of the schema, exactly, as its
                // rewrite rule's dependencies record it: the relation, and
                // the column when it reads one (a view over another view
                // reads that one; one reading a partition reads its
                // partitioned table, the model). A view reading a whole row
                // (`row_to_json(p)`, `SELECT p FROM people p`: a whole-row
                // `Var`, attribute 0, in its rule) has no dependency
                // recorded for it, so the relation whose row it reads (the
                // `Var`'s type is that relation's row type) is taken to be
                // read whole (no column): every column of it. Only that
                // relation: the others it reads keep their columns. A
                // whole-row `Var` of type `record` (the row of a join or a
                // subquery) names no relation, so with one every relation
                // the view reads counts as read whole. An enum type
                // of the schema it uses (a column's type, or a value in its
                // SQL; an array of it too) is one more, by the type's name.
                // An enum never shares its name with a relation of its
                // schema (each relation has a row type of its name).
                let dependency_rows = client
                    .query(
                        "SELECT DISTINCT v.relname::text, t.relname::text, \
                            CASE WHEN r.ev_action::text ~ \
                                (':varattno 0 :vartype (' || ref.reltype::text || '|' \
                                    || 'record'::regtype::oid::text || ') ') \
                                THEN NULL ELSE a.attname::text END \
                         FROM pg_rewrite r \
                         JOIN pg_class v ON v.oid = r.ev_class \
                         JOIN pg_namespace vn ON vn.oid = v.relnamespace \
                         JOIN pg_depend d ON d.classid = 'pg_rewrite'::regclass \
                            AND d.objid = r.oid AND d.refclassid = 'pg_class'::regclass \
                            AND d.refobjid <> v.oid \
                         JOIN pg_class ref ON ref.oid = d.refobjid \
                         JOIN pg_class t ON t.oid = \
                            coalesce(pg_partition_root(d.refobjid), d.refobjid) \
                         JOIN pg_namespace tn ON tn.oid = t.relnamespace \
                         LEFT JOIN pg_attribute a ON a.attrelid = d.refobjid \
                            AND a.attnum = d.refobjsubid AND d.refobjsubid > 0 \
                         WHERE vn.nspname = $1 AND tn.nspname = $1 \
                            AND v.relkind IN ('v', 'm') \
                         UNION \
                         SELECT DISTINCT v.relname::text, t.relname::text, a.attname::text \
                         FROM pg_rewrite r \
                         JOIN pg_class v ON v.oid = r.ev_class \
                         JOIN pg_namespace vn ON vn.oid = v.relnamespace \
                         JOIN pg_depend d ON d.classid = 'pg_rewrite'::regclass \
                            AND d.objid = r.oid AND d.refclassid = 'pg_class'::regclass \
                            AND d.refobjid <> v.oid \
                         JOIN pg_class t ON t.oid = \
                            coalesce(pg_partition_root(d.refobjid), d.refobjid) \
                         JOIN pg_namespace tn ON tn.oid = t.relnamespace \
                         JOIN pg_attribute a ON a.attrelid = d.refobjid \
                            AND a.attnum = d.refobjsubid AND d.refobjsubid > 0 \
                         WHERE vn.nspname = $1 AND tn.nspname = $1 \
                            AND v.relkind IN ('v', 'm') \
                         UNION \
                         SELECT DISTINCT v.relname::text, t.typname::text, NULL::text \
                         FROM pg_class v \
                         JOIN pg_namespace vn ON vn.oid = v.relnamespace \
                         JOIN pg_depend d ON d.refclassid = 'pg_type'::regclass \
                            AND ((d.classid = 'pg_class'::regclass AND d.objid = v.oid) \
                                OR (d.classid = 'pg_rewrite'::regclass AND d.objid IN \
                                    (SELECT r.oid FROM pg_rewrite r WHERE r.ev_class = v.oid))) \
                         JOIN pg_type x ON x.oid = d.refobjid \
                         JOIN pg_type t ON t.oid = \
                            CASE WHEN x.typtype = 'e' THEN x.oid ELSE x.typelem END \
                         JOIN pg_namespace tn ON tn.oid = t.typnamespace \
                         WHERE vn.nspname = $1 AND tn.nspname = $1 \
                            AND v.relkind IN ('v', 'm') AND t.typtype = 'e' \
                         ORDER BY 1, 2, 3",
                        &[&schema_name],
                    )
                    .await
                    .map_err(|e| db_err("view dependencies", e))?;
                for row in dependency_rows {
                    let view_name: String = row.get(0);
                    if let Some(view) = db_schema.views.iter_mut().find(|v| v.name == view_name) {
                        view.dependencies.push(ViewDependencyInfo {
                            relation: row.get(1),
                            column: row.get(2),
                        });
                    }
                }
            }

            Ok(db_schema)
        }
    }

    /// Whether a parsed DSN host is local (loopback TCP or a Unix socket).
    fn is_local_host(host: &tokio_postgres::config::Host) -> bool {
        match host {
            tokio_postgres::config::Host::Tcp(name) => {
                name == "localhost" || name == "127.0.0.1" || name == "::1"
            }
            tokio_postgres::config::Host::Unix(_) => true,
        }
    }

    #[cfg(test)]
    mod connection_tests {
        use super::*;

        #[test]
        fn connection_config_accepts_libpq_and_prax_urls() {
            let libpq = connection_config(
                "postgres://u:p@localhost:5433/db?options=-csearch_path%3Dapp&sslmode=disable",
            )
            .unwrap();
            assert_eq!(libpq.get_options(), Some("-csearch_path=app"));
            assert_eq!(libpq.get_ports(), &[5433]);
            // `search_path` is no libpq parameter; PgConfig makes it a GUC.
            let prax =
                connection_config("postgres://u:p@localhost:5433/db?search_path=app").unwrap();
            assert_eq!(prax.get_options(), Some("-c search_path=app"));
            assert_eq!(prax.get_dbname(), Some("db"));
            assert_eq!(prax.get_ports(), &[5433]);
            assert!(connection_config("not a url ===").is_err());
        }

        /// Only `lock_not_available` (55P03) is a lock error; a
        /// `statement_timeout` (57014) or anything else stays a database
        /// error.
        #[test]
        fn only_lock_not_available_is_a_lock_error() {
            use tokio_postgres::error::SqlState;
            let detail = "canceling statement";
            assert!(matches!(
                query_error("columns", Some(&SqlState::LOCK_NOT_AVAILABLE), &detail),
                CliError::Locked(m) if m == "Failed to query columns: canceling statement"
            ));
            assert!(matches!(
                query_error("columns", Some(&SqlState::QUERY_CANCELED), &detail),
                CliError::Database(_)
            ));
            assert!(matches!(
                query_error("columns", None, &detail),
                CliError::Database(_)
            ));
        }
    }
}

// ============================================================================
// Shared helpers for JSON-row backends (MySQL)
// ============================================================================

/// Bounded connect timeout for introspection pools. Introspection is a
/// short-lived, interactive step; without a bound an unreachable-but-not-
/// refused host (e.g. a firewall drop) would hang the CLI. `migrate dev`
/// relies on this so it can fall back to greenfield when a DB is unreachable.
#[cfg(any(
    feature = "postgres",
    feature = "mysql",
    feature = "sqlite",
    feature = "mssql"
))]
pub(crate) const INTROSPECT_CONNECT_TIMEOUT_SECS: u64 = 5;

/// The `lock_timeout` of every PostgreSQL introspection session (`migrate
/// dev`, `migrate diff`, `db pull`), in milliseconds. Reading a column default
/// or an index predicate locks its table, so without it the read would wait
/// for as long as another session holds an `ACCESS EXCLUSIVE` lock on one
/// (a long migration, `VACUUM FULL`); past it the command fails, naming the
/// locked tables, having written nothing. Like the canonicaliser's
/// (`prax_migrate::canonical::CANONICAL_LOCK_TIMEOUT_MS`), it is a fixed,
/// documented value.
#[cfg(feature = "postgres")]
pub(crate) const INTROSPECT_LOCK_TIMEOUT_MS: u64 = 10_000;

/// A source of introspection rows returned as JSON objects, keyed by column
/// name. Implemented for the raw engines of the JSON-capable backends so the
/// MySQL and SQLite introspectors share one row-fetch shim instead of each
/// hand-rolling `raw_sql_query(sql, &[]) -> into_json`.
#[cfg(any(feature = "mysql", feature = "sqlite"))]
trait JsonRowSource {
    /// Run `sql` (no bind params) and return each row as a JSON object.
    async fn json_rows(&self, sql: &str) -> CliResult<Vec<serde_json::Value>>;
}

#[cfg(feature = "mysql")]
impl JsonRowSource for prax_mysql::MysqlRawEngine {
    async fn json_rows(&self, sql: &str) -> CliResult<Vec<serde_json::Value>> {
        let rows = self
            .raw_sql_query(sql, &[])
            .await
            .map_err(|e| CliError::Database(format!("Introspection query failed: {}", e)))?;
        Ok(rows.into_iter().map(|r| r.into_json()).collect())
    }
}

#[cfg(feature = "sqlite")]
impl JsonRowSource for prax_sqlite::SqliteRawEngine {
    async fn json_rows(&self, sql: &str) -> CliResult<Vec<serde_json::Value>> {
        let rows = self
            .raw_sql_query(sql, &[])
            .await
            .map_err(|e| CliError::Database(format!("Introspection query failed: {}", e)))?;
        Ok(rows.into_iter().map(|r| r.into_json()).collect())
    }
}

/// Simple glob-style pattern matching shared across introspectors.
///
/// Supported subset: `*` (match all), `pre*` (prefix), `*suf` (suffix),
/// `*mid*` (substring/contains). Interior wildcards (e.g. `a*b*c` or
/// `pre*suf`) are **not** supported — such a pattern falls through to an
/// exact-string compare and will typically match nothing. Callers should
/// stick to the four supported shapes for table include/exclude filters.
#[cfg(any(
    feature = "postgres",
    feature = "mysql",
    feature = "sqlite",
    feature = "mssql"
))]
fn matches_pattern(name: &str, pattern: &str) -> bool {
    if pattern == "*" {
        return true;
    }

    if pattern.starts_with('*') && pattern.ends_with('*') {
        let middle = &pattern[1..pattern.len() - 1];
        return name.contains(middle);
    }

    if let Some(suffix) = pattern.strip_prefix('*') {
        return name.ends_with(suffix);
    }

    if let Some(prefix) = pattern.strip_suffix('*') {
        return name.starts_with(prefix);
    }

    name == pattern
}

/// Look up a column in a JSON object row case-insensitively.
///
/// MySQL's `information_schema` returns unaliased column names in uppercase
/// (e.g. `TABLE_NAME`) while aliased expressions keep the alias case, so a
/// single query row can mix cases. Match the exact key first, then fall back
/// to a case-insensitive scan.
#[cfg(any(feature = "mysql", feature = "sqlite"))]
fn json_get<'a>(row: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    if let Some(v) = row.get(key) {
        return Some(v);
    }
    row.as_object()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

/// The database a SQLite URL names, for a pulled schema's header: its
/// file name (`sqlite:./data/app.db?mode=rwc` is `app.db`), `:memory:` for
/// an in-memory database.
#[cfg_attr(not(feature = "sqlite"), allow(dead_code))]
fn sqlite_database_name(url: &str) -> String {
    let path = url
        .strip_prefix("sqlite://")
        .or_else(|| url.strip_prefix("sqlite:"))
        .or_else(|| url.strip_prefix("file:"))
        .unwrap_or(url);
    let path = path.split('?').next().unwrap_or(path);
    if path.is_empty() || path.contains(":memory:") {
        return ":memory:".to_string();
    }
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

/// Read an optional string column from a serde_json object row.
#[cfg(any(feature = "mysql", feature = "sqlite"))]
fn json_str(row: &serde_json::Value, key: &str) -> Option<String> {
    json_get(row, key)
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// Read a boolean column from a JSON object row, treating MySQL's 1/0 and
/// "YES"/"NO" forms as booleans. Only the MySQL introspector needs this;
/// SQLite reads its PRAGMA booleans via `json_i32(...) != 0`.
#[cfg(feature = "mysql")]
fn json_bool(row: &serde_json::Value, key: &str) -> bool {
    match json_get(row, key) {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::Number(n)) => n.as_i64().is_some_and(|i| i != 0),
        Some(serde_json::Value::String(s)) => {
            matches!(s.as_str(), "1" | "YES" | "yes" | "true" | "TRUE")
        }
        _ => false,
    }
}

/// Read an integer column from a JSON object row.
#[cfg(any(feature = "mysql", feature = "sqlite"))]
fn json_i32(row: &serde_json::Value, key: &str) -> Option<i32> {
    match json_get(row, key) {
        Some(serde_json::Value::Number(n)) => n.as_i64().and_then(|i| i32::try_from(i).ok()),
        Some(serde_json::Value::String(s)) => s.parse::<i32>().ok(),
        _ => None,
    }
}

/// An index column of a database whose indexes have no NULLs option (MySQL,
/// SQLite, SQL Server): `desc` is its order.
#[cfg(any(feature = "mysql", feature = "sqlite", feature = "mssql"))]
fn index_column(name: String, desc: bool) -> IndexColumn {
    let order = if desc {
        SortOrder::Desc
    } else {
        SortOrder::Asc
    };
    IndexColumn {
        name,
        order,
        nulls: NullsOrder::default_for(order),
        ..Default::default()
    }
}

// ============================================================================
// MySQL Introspector
// ============================================================================

#[cfg(feature = "mysql")]
pub mod mysql {
    use std::collections::HashSet;

    use super::*;
    use prax_mysql::{MysqlPool, MysqlRawEngine};

    /// MySQL introspector backed by the `prax-mysql` engine's raw query API.
    pub struct MysqlIntrospector {
        connection_string: String,
    }

    impl MysqlIntrospector {
        /// Create a new MySQL introspector.
        pub fn new(connection_string: String) -> Self {
            Self { connection_string }
        }

        async fn engine(&self) -> CliResult<MysqlRawEngine> {
            let pool = MysqlPool::builder()
                .url(self.connection_string.clone())
                .connection_timeout(std::time::Duration::from_secs(
                    super::INTROSPECT_CONNECT_TIMEOUT_SECS,
                ))
                .build()
                .await
                .map_err(|e| CliError::Unreachable(format!("Failed to connect: {}", e)))?;
            Ok(MysqlRawEngine::new(pool))
        }

        /// Run introspection SQL, returning each row as a JSON object.
        /// Delegates to the shared [`super::JsonRowSource`] shim.
        async fn rows(engine: &MysqlRawEngine, sql: &str) -> CliResult<Vec<serde_json::Value>> {
            super::JsonRowSource::json_rows(engine, sql).await
        }
    }

    impl Introspector for MysqlIntrospector {
        async fn introspect(&self, options: &IntrospectionOptions) -> CliResult<DatabaseSchema> {
            let engine = self.engine().await?;
            // MySQL has no schema namespace distinct from the database; the
            // connection's default database scopes information_schema queries.
            let schema = options.schema.clone();
            let schema_ref = schema.as_deref();

            let database_name = Self::rows(&engine, "SELECT DATABASE() AS name")
                .await?
                .first()
                .and_then(|row| json_str(row, "name"))
                .unwrap_or_else(|| "database".to_string());
            let mut db_schema = DatabaseSchema {
                name: database_name,
                schema: schema.clone(),
                ..Default::default()
            };

            let table_rows = Self::rows(
                &engine,
                &queries::tables_query(DatabaseType::MySQL, schema_ref),
            )
            .await?;
            for row in &table_rows {
                let Some(table_name) = json_str(row, "table_name") else {
                    continue;
                };
                if let Some(ref pattern) = options.table_filter
                    && !matches_pattern(&table_name, pattern)
                {
                    continue;
                }
                if let Some(ref exclude) = options.exclude_pattern
                    && matches_pattern(&table_name, exclude)
                {
                    continue;
                }

                db_schema.tables.push(TableInfo {
                    name: table_name,
                    schema: schema.clone(),
                    comment: if options.include_comments {
                        json_str(row, "comment").filter(|c| !c.is_empty())
                    } else {
                        None
                    },
                    ..Default::default()
                });
            }

            // Tracks every enum name reserved so far, keyed by its final
            // PascalCase form, across the *entire* run — not just earlier
            // tables. Two enum columns in the SAME table can collide too
            // (e.g. `a_b` and `a__b` both PascalCase to `AB`, since
            // `pascal_case` splits on `_` and an empty segment contributes
            // nothing), and this needs to catch that just as much as a
            // cross-table collision.
            let mut used_enum_names: HashSet<String> = HashSet::new();
            let server = Server::read(&engine, schema_ref).await?;
            db_schema.server_version = Some(server.version.clone());
            for table in &mut db_schema.tables {
                table.ignores_index_order = server.ignores_index_order;
                let table_enums = populate_table(
                    &engine,
                    table,
                    schema_ref,
                    options,
                    &server,
                    &mut used_enum_names,
                )
                .await?;
                db_schema.enums.extend(table_enums);
            }

            Ok(db_schema)
        }
    }

    /// What reading a table depends on besides the table.
    struct Server {
        is_mariadb: bool,
        ignores_index_order: bool,
        /// Whether a required `TIMESTAMP` gets a default it is not declared
        /// with.
        implicit_defaults: bool,
        /// The conditions of the `CHECK`s MariaDB keeps as part of a column,
        /// by table and column.
        column_checks: std::collections::HashMap<(String, String), String>,
        version: String,
    }

    impl Server {
        async fn read(engine: &MysqlRawEngine, schema: Option<&str>) -> CliResult<Self> {
            let rows = MysqlIntrospector::rows(engine, "SELECT VERSION() AS version").await?;
            let version = rows
                .first()
                .and_then(|row| json_str(row, "version"))
                .unwrap_or_default();
            let is_mariadb = version.contains("MariaDB");
            let column_checks = if is_mariadb {
                mariadb_column_checks(engine, schema).await?
            } else {
                Default::default()
            };
            let explicit = MysqlIntrospector::rows(
                engine,
                "SHOW VARIABLES LIKE 'explicit_defaults_for_timestamp'",
            )
            .await?;
            let implicit_defaults = !explicit
                .first()
                .and_then(|row| json_str(row, "Value"))
                .is_some_and(|v| v.eq_ignore_ascii_case("on"));
            Ok(Self {
                is_mariadb,
                ignores_index_order: prax_query::introspection::mysql_ignores_index_order(&version),
                implicit_defaults,
                column_checks,
                version,
            })
        }
    }

    /// The `CHECK`s of a MariaDB database that are part of a column's
    /// definition. Such a one has the column's name; since 10.5.10 `level`
    /// tells it from a table's of that name.
    async fn mariadb_column_checks(
        engine: &MysqlRawEngine,
        schema: Option<&str>,
    ) -> CliResult<std::collections::HashMap<(String, String), String>> {
        let schema = match schema {
            Some(schema) => format!("'{}'", schema.replace('\\', "\\\\").replace('\'', "''")),
            None => "DATABASE()".to_string(),
        };
        let rows = MysqlIntrospector::rows(
            engine,
            &format!(
                "SELECT * FROM information_schema.check_constraints \
                 WHERE constraint_schema = {schema}"
            ),
        )
        .await?;
        Ok(rows
            .iter()
            .filter(|r| {
                json_str(r, "level").is_none_or(|level| level.eq_ignore_ascii_case("column"))
            })
            .filter_map(|r| {
                Some((
                    (json_str(r, "table_name")?, json_str(r, "constraint_name")?),
                    json_str(r, "check_clause")?,
                ))
            })
            .collect())
    }

    /// Reserve a synthesized enum name, disambiguating with a numeric suffix
    /// on collision. Comparisons are keyed by the PascalCase form — the name
    /// each enum is actually declared under (`generate_enum`/`build_enum`
    /// both PascalCase it) — so two distinct raw names that only collide
    /// after that transform are still caught (e.g. table `order_item`
    /// column `status` and table `order` column `item_status` both
    /// synthesize `order_item_status`, since `_` is legal in both
    /// identifiers). `used_pascal_names` is a single set shared across the
    /// whole introspection run, so each check is an O(1) hash lookup rather
    /// than an O(n) scan that grows with every enum column seen so far.
    fn reserve_unique_enum_name(
        base_name: String,
        used_pascal_names: &mut HashSet<String>,
    ) -> String {
        use prax_query::introspection::{disambiguate, pascal_case};
        disambiguate(&base_name, pascal_case, used_pascal_names)
    }

    /// Synthesize an enum name from a table/column pair, reserving it
    /// against collisions. MySQL table/column identifiers can legally
    /// contain characters the `.prax` grammar doesn't (a backtick-quoted
    /// name with spaces, hyphens, etc.), so each component is sanitized
    /// before joining — otherwise `generate_enum`/`build_enum` would
    /// PascalCase an already-illegal string into more illegal output.
    fn synthesize_enum_name(
        table_name: &str,
        column_name: &str,
        used_enum_names: &mut HashSet<String>,
    ) -> String {
        use prax_query::introspection::sanitize_identifier;
        reserve_unique_enum_name(
            format!(
                "{}_{}",
                sanitize_identifier(table_name),
                sanitize_identifier(column_name)
            ),
            used_enum_names,
        )
    }

    /// Fill a table's columns, primary key, foreign keys, and indexes.
    /// Returns any enum types discovered on this table's columns (MySQL has
    /// no named enum catalog — each `enum(...)` column gets a synthesized
    /// `<table>_<column>` enum name, disambiguated against
    /// `used_enum_names`).
    async fn populate_table(
        engine: &MysqlRawEngine,
        table: &mut TableInfo,
        schema: Option<&str>,
        options: &IntrospectionOptions,
        server: &Server,
        used_enum_names: &mut HashSet<String>,
    ) -> CliResult<Vec<EnumInfo>> {
        use prax_query::introspection::{
            is_implicit_mysql_default, mariadb_check_is_json, mysql_column_default,
            mysql_column_options,
        };

        // Columns
        let col_rows = MysqlIntrospector::rows(
            engine,
            &queries::columns_query(DatabaseType::MySQL, &table.name, schema),
        )
        .await?;
        let mut enums = Vec::new();
        for row in &col_rows {
            let Some(name) = json_str(row, "column_name") else {
                continue;
            };
            // MariaDB's JSON is a `longtext` with a check.
            let check = server
                .column_checks
                .get(&(table.name.clone(), name.clone()));
            let is_json = check.is_some_and(|check| {
                json_str(row, "data_type").as_deref() == Some("longtext")
                    && mariadb_check_is_json(check, &name)
            });
            // What `JSON` alone makes; else it is told as the `longtext` it is.
            let is_plain_json = is_json
                && check
                    .is_some_and(|c| *c == format!("json_valid(`{}`)", name.replace('`', "``")))
                && json_str(row, "column_collation").as_deref() == Some("utf8mb4_bin");
            let data_type = if is_json {
                "json".to_string()
            } else {
                json_str(row, "data_type").unwrap_or_default()
            };
            let column_type = if is_plain_json {
                Some(prax_migrate::MARIADB_JSON.to_string())
            } else {
                json_str(row, "udt_name")
            };
            let collation = json_str(row, "column_collation");
            let extra = json_str(row, "extra_info").unwrap_or_default();
            let default = json_str(row, "column_default").and_then(|default| {
                let column_type = json_str(row, "udt_name").unwrap_or_default();
                mysql_column_default(&default, &column_type, &extra, server.is_mariadb)
            });
            let nullable = json_bool(row, "nullable");
            let implicit_default = server.implicit_defaults
                && !nullable
                && default.as_deref().is_some_and(|d| {
                    is_implicit_mysql_default(d, column_type.as_deref().unwrap_or_default(), &extra)
                });
            let column_options = mysql_column_options(
                &extra,
                collation.as_deref().filter(|c| {
                    !is_plain_json && json_str(row, "table_collation").as_deref() != Some(*c)
                }),
                json_str(row, "comment").as_deref(),
                // `JSON` brings its own.
                check.filter(|_| !is_plain_json).map(String::as_str),
            );
            let max_length = json_i32(row, "character_maximum_length");
            let precision = json_i32(row, "numeric_precision");
            let scale = json_i32(row, "numeric_scale");
            let normalized = if data_type.eq_ignore_ascii_case("enum") {
                // `udt_name` carries MySQL's raw `COLUMN_TYPE`, e.g.
                // `enum('active','inactive')` — the only place the values
                // are available.
                let column_type = json_str(row, "udt_name").unwrap_or_default();
                let values = prax_query::introspection::parse_mysql_enum_values(&column_type);
                if values.is_empty() {
                    // Malformed/unexpected COLUMN_TYPE (e.g. from a
                    // MySQL-compatible proxy). Fall back to `Unknown` rather
                    // than aborting the whole introspection run over one
                    // column — `SchemaBuilder::build_field` already treats
                    // an unresolvable type as skip-this-column-with-warning
                    // (not a hard failure), the same graceful-degradation
                    // path any other unrecognized SQL type takes.
                    NormalizedType::Unknown(column_type)
                } else {
                    let enum_name = synthesize_enum_name(&table.name, &name, used_enum_names);
                    enums.push(EnumInfo {
                        name: enum_name.clone(),
                        schema: schema.map(str::to_string),
                        values,
                    });
                    NormalizedType::Enum(enum_name)
                }
            } else {
                normalize_type(
                    DatabaseType::MySQL,
                    &data_type,
                    max_length,
                    precision,
                    scale,
                )
            };

            table.columns.push(ColumnInfo {
                name,
                db_type: data_type,
                column_type,
                column_options,
                normalized_type: normalized,
                nullable,
                implicit_default,
                default,
                auto_increment: json_bool(row, "auto_increment"),
                max_length,
                precision,
                scale,
                comment: if options.include_comments {
                    json_str(row, "comment").filter(|c| !c.is_empty())
                } else {
                    None
                },
                ..Default::default()
            });
        }

        // Primary key
        let pk_rows = MysqlIntrospector::rows(
            engine,
            &queries::primary_keys_query(DatabaseType::MySQL, &table.name, schema),
        )
        .await?;
        for row in &pk_rows {
            if let Some(col) = json_str(row, "column_name") {
                table.primary_key.push(col.clone());
                if let Some(c) = table.columns.iter_mut().find(|c| c.name == col) {
                    c.is_primary_key = true;
                }
            }
        }

        // Foreign keys (grouped by constraint name, columns in order)
        let fk_rows = MysqlIntrospector::rows(
            engine,
            &queries::foreign_keys_query(DatabaseType::MySQL, &table.name, schema),
        )
        .await?;
        let mut fk_map: std::collections::HashMap<String, ForeignKeyInfo> =
            std::collections::HashMap::new();
        let mut fk_order: Vec<String> = Vec::new();
        for row in &fk_rows {
            let Some(cname) = json_str(row, "constraint_name") else {
                continue;
            };
            let fk = fk_map.entry(cname.clone()).or_insert_with(|| {
                fk_order.push(cname.clone());
                ForeignKeyInfo {
                    name: cname.clone(),
                    columns: Vec::new(),
                    referenced_table: json_str(row, "referenced_table").unwrap_or_default(),
                    referenced_schema: json_str(row, "referenced_schema"),
                    referenced_columns: Vec::new(),
                    on_delete: ReferentialAction::from_str(
                        &json_str(row, "delete_rule").unwrap_or_default(),
                    ),
                    on_update: ReferentialAction::from_str(
                        &json_str(row, "update_rule").unwrap_or_default(),
                    ),
                    deferrable: false,
                    initially_deferred: false,
                }
            });
            if let Some(col) = json_str(row, "column_name") {
                fk.columns.push(col);
            }
            if let Some(rc) = json_str(row, "referenced_column") {
                fk.referenced_columns.push(rc);
            }
        }
        table.foreign_keys = fk_order
            .into_iter()
            .filter_map(|n| fk_map.remove(&n))
            .collect();

        // Indexes (grouped by name, columns in order)
        let is_memory = col_rows.first().is_some_and(|row| {
            json_str(row, "table_engine").is_some_and(|e| e.eq_ignore_ascii_case("memory"))
        });
        let idx_rows = MysqlIntrospector::rows(
            engine,
            &queries::indexes_query(DatabaseType::MySQL, &table.name, schema),
        )
        .await?;
        let mut idx_map: std::collections::HashMap<String, IndexInfo> =
            std::collections::HashMap::new();
        let mut idx_order: Vec<String> = Vec::new();
        for row in &idx_rows {
            let Some(iname) = json_str(row, "index_name") else {
                continue;
            };
            let idx = idx_map.entry(iname.clone()).or_insert_with(|| {
                idx_order.push(iname.clone());
                IndexInfo {
                    name: iname.clone(),
                    columns: Vec::new(),
                    is_unique: json_bool(row, "is_unique"),
                    is_primary: json_bool(row, "is_primary"),
                    index_type: json_str(row, "index_type").filter(|method| {
                        // MariaDB's own way to make a unique key of a `TEXT`
                        // or a long column, not one it was asked for.
                        !(server.is_mariadb
                            && json_bool(row, "is_unique")
                            && method.eq_ignore_ascii_case("hash")
                            && !is_memory)
                    }),
                    filter: json_str(row, "filter"),
                    ..Default::default()
                }
            });
            if let Some(col) = json_str(row, "column_name") {
                idx.columns
                    .push(index_column(col, json_bool(row, "is_descending")));
            }
        }
        // MySQL auto-creates a non-unique index for every FK column set;
        // drop it here so the diff source doesn't carry an index the schema
        // never declared (which would otherwise churn a DROP INDEX on every
        // `migrate dev`/`diff` run).
        //
        // The filter only drops an index *named after its FK constraint*
        // (see `is_fk_backing_index`): that is how MySQL names the implicit
        // index when the constraint has a symbol, which is always the case
        // for Prax-managed databases. A same-column index under a different
        // name is a real user-declared `@@index` MySQL reused, and is kept.
        //
        // Known limitation: `information_schema.statistics` doesn't record
        // whether an index was auto-created. An implicit index on an
        // *unnamed* constraint is column-named rather than
        // constraint-named, so it survives this filter: a schema that does
        // not declare it has it replaced, once, by one named as the
        // constraint.
        let (own, declared): (Vec<_>, Vec<_>) = idx_order
            .into_iter()
            .filter_map(|n| idx_map.remove(&n))
            .partition(|idx| is_fk_backing_index(idx, &table.foreign_keys));
        table.indexes = declared;
        table.foreign_key_indexes = own.into_iter().map(|idx| idx.name).collect();

        Ok(enums)
    }

    /// Whether `idx` is MySQL's implicit FK-backing index for one of
    /// `foreign_keys`: a plain ascending one, covering exactly that FK's
    /// columns *and named after the FK constraint*.
    ///
    /// MySQL auto-creates such an index when no usable one exists, naming it
    /// after the constraint (the `CONSTRAINT` symbol when defined, else the
    /// `FOREIGN KEY index_name`, else the referencing column). The name check
    /// is what keeps a real user-declared `@@index` MySQL happened to reuse
    /// for the FK (same columns, different name) out of the filter —
    /// `information_schema.statistics` carries no auto-created flag, so the
    /// name is the only signal.
    ///
    /// Residual gaps, inherent to reverse-engineering: an implicit index on
    /// an *unnamed* constraint is column-named (`tbl_ibfk_N` constraint vs
    /// `<column>` index), so it is kept, and a schema that does not declare
    /// it has it replaced, once, by one named after the constraint. That only
    /// affects databases created outside Prax — Prax DDL always names its
    /// `CONSTRAINT`s, so its implicit indexes match by name. A user index
    /// named exactly like its FK constraint is left out of a pull; the differ
    /// knows of it (`TableInfo::foreign_key_indexes`) when a schema declares
    /// it.
    fn is_fk_backing_index(idx: &IndexInfo, foreign_keys: &[ForeignKeyInfo]) -> bool {
        let is_plain = !idx.is_unique
            && !idx.is_primary
            && idx.columns.iter().all(|c| c.order == SortOrder::Asc)
            && idx
                .index_type
                .as_deref()
                .is_none_or(|method| method.eq_ignore_ascii_case("btree"));
        if !is_plain {
            return false;
        }
        foreign_keys.iter().any(|fk| {
            fk.name == idx.name
                && fk
                    .columns
                    .iter()
                    .map(String::as_str)
                    .eq(idx.columns.iter().map(|c| c.name.as_str()))
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn fk(name: &str, columns: &[&str]) -> ForeignKeyInfo {
            ForeignKeyInfo {
                name: name.to_string(),
                columns: columns.iter().map(|c| c.to_string()).collect(),
                ..Default::default()
            }
        }

        fn index(name: &str, columns: &[&str], is_unique: bool, is_primary: bool) -> IndexInfo {
            IndexInfo {
                name: name.to_string(),
                columns: columns
                    .iter()
                    .map(|c| IndexColumn {
                        name: c.to_string(),
                        ..Default::default()
                    })
                    .collect(),
                is_unique,
                is_primary,
                ..Default::default()
            }
        }

        #[test]
        fn drops_non_unique_index_matching_fk_columns() {
            // MySQL names an auto-created FK-backing index after the FK
            // constraint itself, so a name match is the implicit signal.
            let fks = vec![fk("fk_posts_author_id", &["author_id"])];
            assert!(is_fk_backing_index(
                &index("fk_posts_author_id", &["author_id"], false, false),
                &fks
            ));
        }

        #[test]
        fn keeps_unique_index_even_if_it_matches_fk_columns() {
            let fks = vec![fk("fk_posts_author_id", &["author_id"])];
            assert!(!is_fk_backing_index(
                &index("fk_posts_author_id", &["author_id"], true, false),
                &fks
            ));
        }

        #[test]
        fn keeps_descending_index_named_as_the_fk() {
            let fks = vec![fk("f", &["author_id"])];
            let mut descending = index("f", &["author_id"], false, false);
            descending.columns[0].order = SortOrder::Desc;
            assert!(!is_fk_backing_index(&descending, &fks));
        }

        #[test]
        fn keeps_full_text_index_named_as_the_fk() {
            let fks = vec![fk("f", &["author_id"])];
            let mut full_text = index("f", &["author_id"], false, false);
            full_text.index_type = Some("FULLTEXT".to_string());
            assert!(!is_fk_backing_index(&full_text, &fks));
        }

        #[test]
        fn keeps_index_whose_columns_dont_match_any_fk() {
            let fks = vec![fk("fk_posts_author_id", &["author_id"])];
            assert!(!is_fk_backing_index(
                &index("title_idx", &["title"], false, false),
                &fks
            ));
        }

        #[test]
        fn keeps_user_declared_index_covering_fk_columns() {
            // `information_schema.statistics` carries no auto-created flag,
            // but MySQL names an implicit FK index after the FK constraint —
            // so an index covering FK columns under a *different* name is a
            // real user-declared `@@index` MySQL reused, and must be kept.
            let fks = vec![fk("fk_posts_author_id", &["author_id"])];
            assert!(!is_fk_backing_index(
                &index("posts_author_id_idx", &["author_id"], false, false),
                &fks
            ));
        }

        #[test]
        fn drops_non_unique_index_matching_composite_fk_columns_in_order() {
            let fks = vec![fk("fk_membership_ids", &["tenant_id", "user_id"])];
            assert!(is_fk_backing_index(
                &index("fk_membership_ids", &["tenant_id", "user_id"], false, false),
                &fks
            ));
        }

        #[test]
        fn keeps_index_whose_composite_columns_match_a_different_order() {
            let fks = vec![fk("fk_membership_ids", &["tenant_id", "user_id"])];
            assert!(!is_fk_backing_index(
                &index("fk_membership_ids", &["user_id", "tenant_id"], false, false),
                &fks
            ));
        }

        #[test]
        fn keeps_composite_user_index_covering_fk_columns() {
            let fks = vec![fk("fk_membership_ids", &["tenant_id", "user_id"])];
            assert!(!is_fk_backing_index(
                &index(
                    "membership_tenant_user_idx",
                    &["tenant_id", "user_id"],
                    false,
                    false
                ),
                &fks
            ));
        }

        #[test]
        fn reserve_unique_enum_name_disambiguates_on_collision() {
            let mut used = HashSet::new();
            assert_eq!(
                reserve_unique_enum_name("order_item_status".to_string(), &mut used),
                "order_item_status"
            );
            assert_eq!(
                reserve_unique_enum_name("order_item_status".to_string(), &mut used),
                "order_item_status_2"
            );
            assert_eq!(
                reserve_unique_enum_name("order_status".to_string(), &mut used),
                "order_status"
            );
        }

        #[test]
        fn reserve_unique_enum_name_catches_collision_that_only_appears_after_pascal_case() {
            // "FooBar" and "foo_bar" are different raw strings but both
            // PascalCase to "FooBar" — the actual name each enum is
            // declared under (see `generate_enum`/`build_enum`).
            let mut used = HashSet::new();
            assert_eq!(
                reserve_unique_enum_name("FooBar".to_string(), &mut used),
                "FooBar"
            );
            assert_eq!(
                reserve_unique_enum_name("foo_bar".to_string(), &mut used),
                "foo_bar_2"
            );
        }

        #[test]
        fn reserve_unique_enum_name_catches_collision_within_the_same_table() {
            // "a_b" and "a__b" are different raw strings but both PascalCase
            // to "AB" (`pascal_case` splits on `_`; the empty segment from
            // the double underscore contributes nothing) — two enum columns
            // on the same table must not both reserve "AB".
            let mut used = HashSet::new();
            assert_eq!(
                reserve_unique_enum_name("a_b".to_string(), &mut used),
                "a_b"
            );
            assert_eq!(
                reserve_unique_enum_name("a__b".to_string(), &mut used),
                "a__b_2"
            );
        }

        #[test]
        fn synthesize_enum_name_sanitizes_illegal_characters() {
            let mut used = HashSet::new();
            assert_eq!(
                synthesize_enum_name("1099-forms", "my col", &mut used),
                "V1099_forms_my_col"
            );
        }
    }
}

// ============================================================================
// SQLite Introspector
// ============================================================================

#[cfg(feature = "sqlite")]
pub mod sqlite {
    use super::*;
    use prax_sqlite::{SqlitePool, SqliteRawEngine};

    /// SQLite introspector backed by the `prax-sqlite` engine's raw query API.
    ///
    /// SQLite exposes structure through PRAGMAs rather than an
    /// `information_schema`, so this introspector parses PRAGMA output shapes
    /// (`table_info`, `foreign_key_list`, `index_list`/`index_xinfo`) directly.
    pub struct SqliteIntrospector {
        connection_string: String,
    }

    impl SqliteIntrospector {
        /// Create a new SQLite introspector.
        pub fn new(connection_string: String) -> Self {
            Self { connection_string }
        }

        async fn engine(&self) -> CliResult<SqliteRawEngine> {
            let pool = SqlitePool::builder()
                .url(self.connection_string.clone())
                .connection_timeout(std::time::Duration::from_secs(
                    super::INTROSPECT_CONNECT_TIMEOUT_SECS,
                ))
                .build()
                .await
                .map_err(|e| CliError::Unreachable(format!("Failed to open database: {}", e)))?;
            Ok(SqliteRawEngine::new(pool))
        }

        async fn rows(engine: &SqliteRawEngine, sql: &str) -> CliResult<Vec<serde_json::Value>> {
            super::JsonRowSource::json_rows(engine, sql).await
        }
    }

    impl Introspector for SqliteIntrospector {
        async fn introspect(&self, options: &IntrospectionOptions) -> CliResult<DatabaseSchema> {
            let engine = self.engine().await?;

            let mut db_schema = DatabaseSchema {
                name: sqlite_database_name(&self.connection_string),
                schema: None,
                ..Default::default()
            };

            // SQLite has no schema namespace; the tables_query ignores it.
            let table_rows =
                Self::rows(&engine, &queries::tables_query(DatabaseType::SQLite, None)).await?;
            for row in &table_rows {
                let Some(table_name) = json_str(row, "table_name") else {
                    continue;
                };
                if let Some(ref pattern) = options.table_filter
                    && !matches_pattern(&table_name, pattern)
                {
                    continue;
                }
                if let Some(ref exclude) = options.exclude_pattern
                    && matches_pattern(&table_name, exclude)
                {
                    continue;
                }
                db_schema.tables.push(TableInfo {
                    name: table_name,
                    ..Default::default()
                });
            }

            for table in &mut db_schema.tables {
                populate_table(&engine, table).await?;
            }

            Ok(db_schema)
        }
    }

    async fn populate_table(engine: &SqliteRawEngine, table: &mut TableInfo) -> CliResult<()> {
        // PRAGMA table_info: cid, name, type, notnull, dflt_value, pk
        // `pk` is the 1-based ordinal within the primary key (0 = not part).
        let col_rows = SqliteIntrospector::rows(
            engine,
            &queries::columns_query(DatabaseType::SQLite, &table.name, None),
        )
        .await?;
        let mut pk_positions: Vec<(i32, String)> = Vec::new();
        for row in &col_rows {
            let Some(name) = json_str(row, "name") else {
                continue;
            };
            let decl_type = json_str(row, "type").unwrap_or_default();
            // SQLite types can carry a size, e.g. VARCHAR(255); normalize on
            // the affinity keyword (leading identifier chars).
            let base_type: String = decl_type
                .split([' ', '('])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let normalized = normalize_type(DatabaseType::SQLite, &base_type, None, None, None);
            let not_null = json_i32(row, "notnull").unwrap_or(0) != 0;
            let pk_pos = json_i32(row, "pk").unwrap_or(0);
            if pk_pos > 0 {
                pk_positions.push((pk_pos, name.clone()));
            }

            table.columns.push(ColumnInfo {
                name,
                column_type: Some(decl_type.clone()),
                db_type: decl_type,
                normalized_type: normalized,
                // Nullability comes from the column's NOT NULL flag (plus the
                // rowid-alias case below); PK membership is represented
                // separately via is_primary_key (→ @id), so a composite PK
                // with a nullable member is not silently forced non-null.
                nullable: !not_null,
                default: json_str(row, "dflt_value"),
                // rowid INTEGER PRIMARY KEY columns auto-increment; detected
                // below once the PK is known.
                auto_increment: false,
                is_primary_key: pk_pos > 0,
                ..Default::default()
            });
        }

        // Primary key columns in PK order.
        pk_positions.sort_by_key(|(pos, _)| *pos);
        table.primary_key = pk_positions.into_iter().map(|(_, name)| name).collect();

        // A single INTEGER PRIMARY KEY is an alias for rowid (auto-increment).
        // It can never hold NULL (inserting NULL assigns the next rowid), but
        // PRAGMA table_info reports notnull = 0 unless NOT NULL was spelled
        // out, so mark it non-null here to match `Int @id @auto`.
        if table.primary_key.len() == 1
            && let Some(col) = table
                .columns
                .iter_mut()
                .find(|c| c.name == table.primary_key[0])
            && col.db_type.to_ascii_lowercase().contains("int")
        {
            col.auto_increment = true;
            col.nullable = false;
        }

        // PRAGMA foreign_key_list: id, seq, table, from, to, on_update, on_delete, match
        // Rows for one FK share `id`; `seq` orders the columns.
        let fk_rows = SqliteIntrospector::rows(
            engine,
            &queries::foreign_keys_query(DatabaseType::SQLite, &table.name, None),
        )
        .await?;
        let mut fk_map: std::collections::BTreeMap<i64, ForeignKeyInfo> =
            std::collections::BTreeMap::new();
        for row in &fk_rows {
            let id = row.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
            let fk = fk_map.entry(id).or_insert_with(|| ForeignKeyInfo {
                // SQLite FKs are unnamed; synthesize a stable name so the
                // diff engine can match them. The .prax must pin this via
                // @relation(map: "fk_<table>_<col>") to round-trip cleanly.
                name: String::new(),
                columns: Vec::new(),
                referenced_table: json_str(row, "table").unwrap_or_default(),
                referenced_schema: None,
                referenced_columns: Vec::new(),
                on_delete: ReferentialAction::from_str(
                    &json_str(row, "on_delete").unwrap_or_default(),
                ),
                on_update: ReferentialAction::from_str(
                    &json_str(row, "on_update").unwrap_or_default(),
                ),
                deferrable: false,
                initially_deferred: false,
            });
            if let Some(from) = json_str(row, "from") {
                fk.columns.push(from);
            }
            if let Some(to) = json_str(row, "to") {
                fk.referenced_columns.push(to);
            }
        }
        table.foreign_keys = fk_map
            .into_values()
            .map(|mut fk| {
                if fk.name.is_empty() {
                    fk.name = format!("fk_{}_{}", table.name, fk.columns.join("_"));
                }
                fk
            })
            .collect();

        // PRAGMA index_list: seq, name, unique, origin, partial
        // origin 'pk' is the implicit PK index; skip it (already represented).
        let idx_rows = SqliteIntrospector::rows(
            engine,
            &queries::indexes_query(DatabaseType::SQLite, &table.name, None),
        )
        .await?;
        for row in &idx_rows {
            let Some(idx_name) = json_str(row, "name") else {
                continue;
            };
            let origin = json_str(row, "origin").unwrap_or_default();
            let is_primary = origin == "pk";
            let is_unique = json_i32(row, "unique").unwrap_or(0) != 0;

            // PRAGMA index_xinfo(name): seqno, cid, name, desc, coll, key —
            // the indexed columns (key = 1), then the rowid or primary key
            // SQLite appends to them.
            let info_rows = SqliteIntrospector::rows(
                engine,
                &format!("PRAGMA index_xinfo('{}')", idx_name.replace('\'', "''")),
            )
            .await?;
            let flag = |row, key| json_i32(row, key).unwrap_or(0) != 0;
            let columns: Vec<IndexColumn> = info_rows
                .iter()
                .filter(|r| flag(r, "key"))
                .filter_map(|r| Some(index_column(json_str(r, "name")?, flag(r, "desc"))))
                .collect();

            table.indexes.push(IndexInfo {
                name: idx_name,
                columns,
                is_unique,
                is_primary,
                index_type: None,
                filter: None,
                ..Default::default()
            });
        }

        Ok(())
    }
}

// ============================================================================
// MSSQL Introspector
// ============================================================================

#[cfg(feature = "mssql")]
pub mod mssql {
    use super::*;
    use prax_mssql::MssqlPool;
    use prax_mssql::Row;

    /// MSSQL introspector backed by the `prax-mssql` engine's pooled
    /// connection. Reads typed `tiberius::Row` columns from the `sys.*`
    /// catalog queries.
    pub struct MssqlIntrospector {
        connection_string: String,
    }

    impl MssqlIntrospector {
        /// Create a new MSSQL introspector.
        pub fn new(connection_string: String) -> Self {
            Self { connection_string }
        }
    }

    /// Read a nullable string column by name.
    fn row_str(row: &Row, col: &str) -> Option<String> {
        row.try_get::<&str, _>(col)
            .ok()
            .flatten()
            .map(str::to_string)
    }

    /// Read a bit/int column as a bool.
    fn row_bool(row: &Row, col: &str) -> bool {
        if let Ok(Some(b)) = row.try_get::<bool, _>(col) {
            return b;
        }
        // Some bit-like columns arrive as integers.
        row_i64(row, col).is_some_and(|i| i != 0)
    }

    /// Read an integer column, tolerating i16/i32/i64/u8 widths.
    fn row_i64(row: &Row, col: &str) -> Option<i64> {
        if let Ok(Some(v)) = row.try_get::<i32, _>(col) {
            return Some(v as i64);
        }
        if let Ok(Some(v)) = row.try_get::<i64, _>(col) {
            return Some(v);
        }
        if let Ok(Some(v)) = row.try_get::<i16, _>(col) {
            return Some(v as i64);
        }
        if let Ok(Some(v)) = row.try_get::<u8, _>(col) {
            return Some(v as i64);
        }
        None
    }

    fn row_i32(row: &Row, col: &str) -> Option<i32> {
        row_i64(row, col).and_then(|v| i32::try_from(v).ok())
    }

    /// The index method for a `sys.indexes.type_desc`.
    ///
    /// SQL Server reports a rowstore index as `CLUSTERED` or `NONCLUSTERED`.
    /// Both are B-trees, the index a schema `@unique`/`@@index` creates, so
    /// they read as `btree`. Read raw, they named a method prax does not know,
    /// and the index was left out of the diff as unmanaged: every `@unique`
    /// looked missing and was added again. Columnstore, hash, XML and spatial
    /// indexes keep their description and stay unmanaged.
    pub(crate) fn index_method(type_desc: &str) -> String {
        match type_desc.trim().to_ascii_uppercase().as_str() {
            "CLUSTERED" | "NONCLUSTERED" => "btree".to_string(),
            _ => type_desc.to_string(),
        }
    }

    impl Introspector for MssqlIntrospector {
        async fn introspect(&self, options: &IntrospectionOptions) -> CliResult<DatabaseSchema> {
            let pool = MssqlPool::builder()
                .connection_string(self.connection_string.clone())
                .connection_timeout(std::time::Duration::from_secs(
                    super::INTROSPECT_CONNECT_TIMEOUT_SECS,
                ))
                .build()
                .await
                .map_err(|e| CliError::Unreachable(format!("Failed to connect: {}", e)))?;
            let mut conn = pool.get().await.map_err(|e| {
                CliError::Unreachable(format!("Failed to acquire connection: {}", e))
            })?;

            let schema_name = options.schema.clone().unwrap_or_else(|| "dbo".to_string());
            let schema_ref = Some(schema_name.as_str());

            let database_name = conn
                .query("SELECT DB_NAME() AS name", &[])
                .await
                .ok()
                .and_then(|rows| rows.first().and_then(|row| row_str(row, "name")))
                .unwrap_or_else(|| "database".to_string());
            let mut db_schema = DatabaseSchema {
                name: database_name,
                schema: Some(schema_name.clone()),
                ..Default::default()
            };

            let table_rows = conn
                .query(&queries::tables_query(DatabaseType::MSSQL, schema_ref), &[])
                .await
                .map_err(|e| CliError::Database(format!("Failed to query tables: {}", e)))?;
            for row in &table_rows {
                let Some(table_name) = row_str(row, "table_name") else {
                    continue;
                };
                if let Some(ref pattern) = options.table_filter
                    && !matches_pattern(&table_name, pattern)
                {
                    continue;
                }
                if let Some(ref exclude) = options.exclude_pattern
                    && matches_pattern(&table_name, exclude)
                {
                    continue;
                }
                db_schema.tables.push(TableInfo {
                    name: table_name,
                    schema: Some(schema_name.clone()),
                    comment: if options.include_comments {
                        row_str(row, "comment")
                    } else {
                        None
                    },
                    ..Default::default()
                });
            }

            for i in 0..db_schema.tables.len() {
                let table_name = db_schema.tables[i].name.clone();

                // Columns
                let col_rows = conn
                    .query(
                        &queries::columns_query(DatabaseType::MSSQL, &table_name, schema_ref),
                        &[],
                    )
                    .await
                    .map_err(|e| CliError::Database(format!("Failed to query columns: {}", e)))?;
                for row in &col_rows {
                    let Some(name) = row_str(row, "column_name") else {
                        continue;
                    };
                    let data_type = row_str(row, "data_type").unwrap_or_default();
                    // A length in bytes, -1 for MAX: `mssql_column_type`
                    // reads it.
                    let max_length = row_i32(row, "character_maximum_length");
                    let precision = row_i32(row, "numeric_precision");
                    let scale = row_i32(row, "numeric_scale");
                    let normalized = normalize_type(
                        DatabaseType::MSSQL,
                        &data_type,
                        max_length,
                        precision,
                        scale,
                    );
                    let column_type = prax_query::introspection::mssql_column_type(
                        &data_type, max_length, precision, scale,
                    );
                    let collation = row_str(row, "column_collation");
                    let column_options = (!row_bool(row, "is_computed")).then(|| match collation {
                        Some(c) if row_str(row, "database_collation").as_ref() != Some(&c) => {
                            format!("COLLATE {c}")
                        }
                        _ => String::new(),
                    });
                    db_schema.tables[i].columns.push(ColumnInfo {
                        name,
                        db_type: data_type,
                        column_type: Some(column_type),
                        column_options,
                        normalized_type: normalized,
                        nullable: row_bool(row, "nullable"),
                        default: row_str(row, "column_default")
                            .and_then(|d| prax_query::introspection::mssql_column_default(&d)),
                        auto_increment: row_bool(row, "auto_increment"),
                        max_length,
                        precision,
                        scale,
                        comment: if options.include_comments {
                            row_str(row, "comment")
                        } else {
                            None
                        },
                        ..Default::default()
                    });
                }

                let dependents = conn
                    .query(&queries::dependents_query(&table_name, schema_ref), &[])
                    .await
                    .map_err(|e| {
                        CliError::Database(format!("Failed to query column dependents: {}", e))
                    })?;
                for row in &dependents {
                    let (Some(name), Some(kind)) = (row_str(row, "name"), row_str(row, "kind"))
                    else {
                        continue;
                    };
                    let column = row_str(row, "column_name");
                    let columns = &mut db_schema.tables[i].columns;
                    if let Some(c) = columns
                        .iter_mut()
                        .find(|c| Some(&c.name) == column.as_ref())
                    {
                        c.dependents.push(ColumnDependent { kind, name });
                    }
                }

                // Primary key
                let pk_rows = conn
                    .query(
                        &queries::primary_keys_query(DatabaseType::MSSQL, &table_name, schema_ref),
                        &[],
                    )
                    .await
                    .map_err(|e| {
                        CliError::Database(format!("Failed to query primary keys: {}", e))
                    })?;
                for row in &pk_rows {
                    if let Some(col) = row_str(row, "column_name") {
                        db_schema.tables[i].primary_key.push(col.clone());
                        if let Some(c) = db_schema.tables[i]
                            .columns
                            .iter_mut()
                            .find(|c| c.name == col)
                        {
                            c.is_primary_key = true;
                        }
                    }
                }

                // Foreign keys
                let fk_rows = conn
                    .query(
                        &queries::foreign_keys_query(DatabaseType::MSSQL, &table_name, schema_ref),
                        &[],
                    )
                    .await
                    .map_err(|e| {
                        CliError::Database(format!("Failed to query foreign keys: {}", e))
                    })?;
                let mut fk_map: std::collections::HashMap<String, ForeignKeyInfo> =
                    std::collections::HashMap::new();
                let mut fk_order: Vec<String> = Vec::new();
                for row in &fk_rows {
                    let Some(cname) = row_str(row, "constraint_name") else {
                        continue;
                    };
                    let fk = fk_map.entry(cname.clone()).or_insert_with(|| {
                        fk_order.push(cname.clone());
                        ForeignKeyInfo {
                            name: cname.clone(),
                            columns: Vec::new(),
                            referenced_table: row_str(row, "referenced_table").unwrap_or_default(),
                            referenced_schema: row_str(row, "referenced_schema"),
                            referenced_columns: Vec::new(),
                            on_delete: ReferentialAction::from_str(
                                &row_str(row, "delete_rule").unwrap_or_default(),
                            ),
                            on_update: ReferentialAction::from_str(
                                &row_str(row, "update_rule").unwrap_or_default(),
                            ),
                            deferrable: false,
                            initially_deferred: false,
                        }
                    });
                    if let Some(col) = row_str(row, "column_name") {
                        fk.columns.push(col);
                    }
                    if let Some(rc) = row_str(row, "referenced_column") {
                        fk.referenced_columns.push(rc);
                    }
                }
                db_schema.tables[i].foreign_keys = fk_order
                    .into_iter()
                    .filter_map(|n| fk_map.remove(&n))
                    .collect();

                // Indexes
                let idx_rows = conn
                    .query(
                        &queries::indexes_query(DatabaseType::MSSQL, &table_name, schema_ref),
                        &[],
                    )
                    .await
                    .map_err(|e| CliError::Database(format!("Failed to query indexes: {}", e)))?;
                let mut idx_map: std::collections::HashMap<String, IndexInfo> =
                    std::collections::HashMap::new();
                let mut idx_order: Vec<String> = Vec::new();
                for row in &idx_rows {
                    let Some(iname) = row_str(row, "index_name") else {
                        continue;
                    };
                    let idx = idx_map.entry(iname.clone()).or_insert_with(|| {
                        idx_order.push(iname.clone());
                        IndexInfo {
                            name: iname.clone(),
                            columns: Vec::new(),
                            is_unique: row_bool(row, "is_unique"),
                            is_primary: row_bool(row, "is_primary"),
                            is_constraint: row_bool(row, "is_constraint"),
                            index_type: row_str(row, "index_type").map(|desc| index_method(&desc)),
                            filter: row_str(row, "filter"),
                            ..Default::default()
                        }
                    });
                    if let Some(col) = row_str(row, "column_name") {
                        idx.columns
                            .push(index_column(col, row_bool(row, "is_descending")));
                    }
                }
                db_schema.tables[i].indexes = idx_order
                    .into_iter()
                    .filter_map(|n| idx_map.remove(&n))
                    .collect();
            }

            Ok(db_schema)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::index_method;

        #[test]
        fn rowstore_indexes_are_btrees() {
            for (desc, method) in [
                ("CLUSTERED", "btree"),
                ("NONCLUSTERED", "btree"),
                ("nonclustered", "btree"),
                ("CLUSTERED COLUMNSTORE", "CLUSTERED COLUMNSTORE"),
                ("NONCLUSTERED COLUMNSTORE", "NONCLUSTERED COLUMNSTORE"),
                ("NONCLUSTERED HASH", "NONCLUSTERED HASH"),
                ("XML", "XML"),
                ("SPATIAL", "SPATIAL"),
            ] {
                assert_eq!(index_method(desc), method, "{desc}");
            }
        }

        /// The tables of `introspect_roundtrip`'s MSSQL test as SQL Server
        /// reports them: generated `PK__`/`UQ__` names and `type_desc`s.
        #[test]
        fn a_matching_schema_diffs_empty_against_sql_servers_indexes() {
            use crate::commands::schema_from_db::schema_from_database;
            use prax_migrate::{IntrospectionConfig, SchemaDiffer};
            use prax_query::introspection::{
                ColumnInfo, DatabaseSchema, ForeignKeyInfo, IndexColumn, IndexInfo,
                ReferentialAction, SortOrder, TableInfo, normalize_type,
            };
            use prax_query::sql::DatabaseType;

            let column = |name: &str, ty: &str, len: i32, precision: i32, pk: bool| ColumnInfo {
                name: name.to_string(),
                db_type: ty.to_string(),
                normalized_type: normalize_type(
                    DatabaseType::MSSQL,
                    ty,
                    Some(len),
                    Some(precision),
                    Some(0),
                ),
                max_length: Some(len),
                precision: Some(precision),
                scale: Some(0),
                is_primary_key: pk,
                ..Default::default()
            };
            let index = |name: &str, col: &str, primary: bool, desc: &str| IndexInfo {
                name: name.to_string(),
                columns: vec![IndexColumn {
                    name: col.to_string(),
                    order: SortOrder::Asc,
                    ..Default::default()
                }],
                is_unique: true,
                is_primary: primary,
                index_type: Some(index_method(desc)),
                ..Default::default()
            };
            let users = TableInfo {
                name: "ms_rt_users".to_string(),
                schema: Some("dbo".to_string()),
                columns: vec![
                    column("id", "bigint", 8, 19, true),
                    column("email", "nvarchar", 510, 0, false),
                ],
                primary_key: vec!["id".to_string()],
                indexes: vec![
                    index("PK__ms_rt_us__3213E83F1A2B3C4D", "id", true, "CLUSTERED"),
                    index(
                        "UQ__ms_rt_us__AB6E6164A1B2C3D4",
                        "email",
                        false,
                        "NONCLUSTERED",
                    ),
                ],
                ..Default::default()
            };
            let posts = TableInfo {
                name: "ms_rt_posts".to_string(),
                schema: Some("dbo".to_string()),
                columns: vec![
                    column("id", "bigint", 8, 19, true),
                    column("title", "nvarchar", -1, 0, false),
                    column("author_id", "bigint", 8, 19, false),
                ],
                primary_key: vec!["id".to_string()],
                foreign_keys: vec![ForeignKeyInfo {
                    name: "ms_rt_posts_author_fk".to_string(),
                    columns: vec!["author_id".to_string()],
                    referenced_table: "ms_rt_users".to_string(),
                    referenced_schema: Some("dbo".to_string()),
                    referenced_columns: vec!["id".to_string()],
                    on_delete: ReferentialAction::from_str("NO_ACTION"),
                    on_update: ReferentialAction::from_str("NO_ACTION"),
                    deferrable: false,
                    initially_deferred: false,
                }],
                indexes: vec![index(
                    "PK__ms_rt_po__3213E83F5E6F7A8B",
                    "id",
                    true,
                    "CLUSTERED",
                )],
                ..Default::default()
            };
            let db = DatabaseSchema {
                name: "master".to_string(),
                schema: Some("dbo".to_string()),
                tables: vec![users, posts],
                ..Default::default()
            };
            let source = schema_from_database(&db, IntrospectionConfig::default())
                .expect("map")
                .schema;
            let target = prax_schema::parse_schema(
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
                "#,
            )
            .expect("parse");
            let diff = SchemaDiffer::new(target)
                .with_source(source)
                .diff()
                .expect("diff");
            assert!(
                diff.is_empty(),
                "expected empty diff, got: {}",
                diff.summary()
            );
        }
    }
}

// ============================================================================
// Output Formatters
// ============================================================================

/// Generate Prax schema output.
///
/// Equivalent to [`format_as_prax_with`] without extensions or extras.
pub fn format_as_prax(schema: &DatabaseSchema, config: &Config) -> String {
    format_as_prax_with(schema, config, &[], &RenderExtras::default())
}

/// Generate Prax schema output with database-specific additions.
///
/// A non-empty `extensions` is declared in the datasource as `extensions =
/// [a, b]`; `extras` (e.g. the TimescaleDB attributes and continuous-aggregate
/// views of `prax db pull`) is applied to the generated body.
pub fn format_as_prax_with(
    schema: &DatabaseSchema,
    config: &Config,
    extensions: &[&str],
    extras: &RenderExtras,
) -> String {
    let mut output = prax_file_header(config, extensions);
    output.push_str(&generate_prax_schema_with(schema, extras));
    output
}

/// [`format_as_prax_with`] for a PostgreSQL database: the models and enums
/// are the ones `migrate dev` diffs against, written so the file validates
/// and `migrate dev` against the same database finds no changes (see
/// [`crate::commands::schema_from_db::render_postgres_pull`]). Returns the
/// text and the warnings about what could not be read.
///
/// # Errors
///
/// Fails when the introspected tables cannot be mapped to a schema.
pub fn format_postgres_as_prax_with(
    schema: &DatabaseSchema,
    config: &Config,
    extensions: &[&str],
    extras: &RenderExtras,
) -> CliResult<(String, Vec<String>)> {
    let (body, warnings) = crate::commands::schema_from_db::render_postgres_pull(schema, extras)?;
    let mut output = prax_file_header(config, extensions);
    output.push_str(&body);
    Ok((output, warnings))
}

/// The head of a pulled `.prax` file: a comment, the datasource (with
/// `extensions`) and the generator.
fn prax_file_header(config: &Config, extensions: &[&str]) -> String {
    let mut output = String::new();

    output.push_str("// Generated by `prax db pull`\n");
    output.push_str("// Edit this file to customize your schema\n\n");

    output.push_str("datasource db {\n");
    output.push_str(&format!(
        "    provider = \"{}\"\n",
        config.database.provider
    ));
    output.push_str("    url      = env(\"DATABASE_URL\")\n");
    if !extensions.is_empty() {
        output.push_str(&format!("    extensions = [{}]\n", extensions.join(", ")));
    }
    output.push_str("}\n\n");

    output.push_str("generator client {\n");
    output.push_str("    provider = \"prax-client-rust\"\n");
    output.push_str("    output   = \"./src/generated\"\n");
    output.push_str("}\n\n");
    output
}

/// Generate JSON output.
pub fn format_as_json(schema: &DatabaseSchema) -> CliResult<String> {
    serde_json::to_string_pretty(schema)
        .map_err(|e| CliError::Config(format!("Failed to serialize schema: {}", e)))
}

/// Generate SQL DDL output.
pub fn format_as_sql(schema: &DatabaseSchema, db_type: DatabaseType) -> String {
    let mut output = String::new();

    output.push_str("-- Generated by `prax db pull`\n");
    output.push_str(&format!("-- Database: {}\n\n", db_type_name(db_type)));

    // Generate enums (PostgreSQL only)
    if db_type == DatabaseType::PostgreSQL {
        for enum_info in &schema.enums {
            output.push_str(&format!("CREATE TYPE {} AS ENUM (\n", enum_info.name));
            let values: Vec<String> = enum_info
                .values
                .iter()
                .map(|v| format!("    '{}'", v))
                .collect();
            output.push_str(&values.join(",\n"));
            output.push_str("\n);\n\n");
        }
    }

    // Generate tables
    for table in &schema.tables {
        output.push_str(&format!(
            "CREATE TABLE {} (\n",
            quote_identifier(&table.name, db_type)
        ));

        let mut col_defs: Vec<String> = Vec::new();

        for col in &table.columns {
            let mut def = format!(
                "    {} {}",
                quote_identifier(&col.name, db_type),
                col.db_type
            );

            if !col.nullable {
                def.push_str(" NOT NULL");
            }

            if let Some(ref default) = col.default {
                def.push_str(&format!(" DEFAULT {}", default));
            }

            col_defs.push(def);
        }

        // Primary key
        if !table.primary_key.is_empty() {
            let pk_cols: Vec<String> = table
                .primary_key
                .iter()
                .map(|c| quote_identifier(c, db_type))
                .collect();
            col_defs.push(format!("    PRIMARY KEY ({})", pk_cols.join(", ")));
        }

        output.push_str(&col_defs.join(",\n"));
        output.push_str("\n);\n\n");

        // Indexes
        for idx in &table.indexes {
            if idx.is_primary {
                continue;
            }

            let unique = if idx.is_unique { "UNIQUE " } else { "" };
            let cols: Vec<String> = idx
                .columns
                .iter()
                .map(|c| quote_identifier(&c.name, db_type))
                .collect();

            output.push_str(&format!(
                "CREATE {}INDEX {} ON {} ({});\n",
                unique,
                quote_identifier(&idx.name, db_type),
                quote_identifier(&table.name, db_type),
                cols.join(", ")
            ));
        }

        output.push('\n');
    }

    output
}

fn db_type_name(db_type: DatabaseType) -> &'static str {
    match db_type {
        DatabaseType::PostgreSQL => "PostgreSQL",
        DatabaseType::MySQL => "MySQL",
        DatabaseType::SQLite => "SQLite",
        DatabaseType::MSSQL => "SQL Server",
    }
}

fn quote_identifier(name: &str, db_type: DatabaseType) -> String {
    match db_type {
        DatabaseType::PostgreSQL => format!("\"{}\"", name),
        DatabaseType::MySQL => format!("`{}`", name),
        DatabaseType::SQLite => format!("\"{}\"", name),
        DatabaseType::MSSQL => format!("[{}]", name),
    }
}

#[cfg(test)]
mod format_tests {
    use super::*;

    #[test]
    fn test_format_as_prax_is_format_as_prax_with_no_timescale() {
        let schema = DatabaseSchema::default();
        let config = Config::default_for_provider("postgresql");
        let out = format_as_prax(&schema, &config);
        assert_eq!(
            out,
            format_as_prax_with(&schema, &config, &[], &RenderExtras::default())
        );
        assert!(out.starts_with("// Generated by `prax db pull`"), "{out}");
        assert!(!out.contains("extensions"), "{out}");
        assert!(!out.contains("timescaledb"), "{out}");
    }

    #[test]
    fn test_format_as_prax_with_declares_extensions() {
        let schema = DatabaseSchema::default();
        let config = Config::default_for_provider("postgresql");
        let out = format_as_prax_with(
            &schema,
            &config,
            &["timescaledb", "vector"],
            &RenderExtras::default(),
        );
        assert!(
            out.contains("\")\n    extensions = [timescaledb, vector]\n}\n\ngenerator client {"),
            "{out}"
        );
    }
}

#[cfg(test)]
mod type_modifier_tests {
    use super::postgres_type_modifiers as m;

    #[test]
    fn array_and_vector_modifiers_come_from_the_formatted_type() {
        let none = (None, None, None, None);
        assert_eq!(
            m("ARRAY", "_varchar", Some("character varying(10)[]"), none),
            (Some(10), None, None, None)
        );
        assert_eq!(
            m("ARRAY", "_numeric", Some("numeric(10,2)[]"), none),
            (None, Some(10), Some(2), None)
        );
        assert_eq!(
            m(
                "ARRAY",
                "_timestamp",
                Some("timestamp(3) without time zone[]"),
                none
            ),
            (None, None, None, Some(3))
        );
        assert_eq!(
            m("ARRAY", "_bpchar", Some("character(1)[]"), none),
            (Some(1), None, None, None)
        );
        assert_eq!(m("ARRAY", "_text", Some("text[]"), none), none);
        assert_eq!(
            m("USER-DEFINED", "vector", Some("vector(1536)"), none),
            (Some(1536), None, None, None)
        );
        // Anything else keeps what information_schema reported.
        let reported = (Some(40), None, None, None);
        assert_eq!(
            m(
                "character varying",
                "varchar",
                Some("character varying(40)"),
                reported
            ),
            reported
        );
    }
}

#[cfg(test)]
mod database_name_tests {
    use super::sqlite_database_name;

    /// A pulled SQLite schema's header names the database file.
    #[test]
    fn sqlite_database_name_is_the_file_name() {
        assert_eq!(
            sqlite_database_name("sqlite:./data/app.db?mode=rwc"),
            "app.db"
        );
        assert_eq!(sqlite_database_name("sqlite:///tmp/x.sqlite"), "x.sqlite");
        assert_eq!(sqlite_database_name("file:dev.db"), "dev.db");
        assert_eq!(sqlite_database_name("sqlite::memory:"), ":memory:");
    }
}
