//! [`PgMigrationStore`]: the `_prax_migrations` event log in PostgreSQL.

use async_trait::async_trait;
use prax_postgres::PgEngine;
use prax_query::filter::FilterValue;
use prax_query::row::{FromRow, RowError, RowRef};
use prax_query::traits::{Model, QueryEngine};
use time::OffsetDateTime;

use crate::bootstrap::TABLE_COLUMNS_SQL;
use crate::error::{MigrateResult, MigrationError};
use crate::event::{EventData, EventType, MigrationEvent};
use crate::event_store::MigrationEventStore;
use crate::history::{MigrationHistoryRepository, MigrationLock, MigrationRecord};
use crate::history::{POSTGRES_EVENT_LOG_CONSTRAINT_UPGRADE_SQL, POSTGRES_EVENT_LOG_INIT_SQL};
use crate::retry::{LockRetryPolicy, is_retryable_sql_state};
use crate::state::MigrationState;

const DEFAULT_SCHEMA: &str = "public";
pub(super) const TABLE: &str = "_prax_migrations";

/// Columns selected for event reads. `event_data` is read as text and
/// `created_at` as epoch microseconds so the row decoder needs no JSONB or
/// timestamp support.
const EVENT_COLUMNS: &str = "event_id, migration_id, event_type, event_data::text AS event_data, \
     (EXTRACT(EPOCH FROM created_at) * 1000000)::bigint AS created_us";

/// Quote a SQL identifier.
pub(crate) fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// Classify a database error by one rule, whichever path it came from (a
/// pool checkout or query for the store, or a dedicated session for the
/// advisory lock or a reset):
///
/// - no server response at all (refused, unreachable host, timed out, TLS
///   handshake) is [`MigrationError::ConnectionFailed`];
/// - a new connection the server answered and refused with a SQLSTATE
///   (`3D000` missing database, `53300` too many connections, `57P03`
///   starting up, class `28` authentication, ...) is
///   [`MigrationError::ConnectionRefused`] with the server's message;
/// - an established session the server ended (`57P01` admin shutdown,
///   `57P02` crash shutdown) is [`MigrationError::ConnectionLost`];
/// - anything else is [`MigrationError::Database`].
///
/// `connecting` says whether the error came from opening a connection.
/// Losing the connection after an operation connected is turned into
/// [`MigrationError::ConnectionLost`] by the migrator.
fn classify(
    message: String,
    sqlstate: Option<&str>,
    no_server_response: bool,
    connecting: bool,
) -> MigrationError {
    match sqlstate {
        None if no_server_response => MigrationError::ConnectionFailed(message),
        Some(code) if connecting => MigrationError::ConnectionRefused {
            message,
            sqlstate: code.to_string(),
        },
        Some(code) if crate::error::is_session_ended_sqlstate(code) => {
            MigrationError::ConnectionLost(message)
        }
        _ => MigrationError::Database(message),
    }
}

/// A store query's error, classified as described at [`classify`]: a pool
/// checkout the server refused carries its SQLSTATE and is
/// [`MigrationError::ConnectionRefused`]; only a connection that got no
/// server response is [`MigrationError::ConnectionFailed`]. An exhausted
/// pool is `Database`.
pub(crate) fn db_err(e: prax_query::QueryError) -> MigrationError {
    use prax_query::ErrorCode;
    let no_server_response = matches!(
        e.code,
        ErrorCode::ConnectionFailed | ErrorCode::ConnectionTimeout | ErrorCode::SslError
    );
    // prax-postgres reports a failed checkout as a connection or
    // authentication error.
    let connecting = no_server_response || e.code == ErrorCode::AuthenticationFailed;
    let sqlstate = e.sqlstate().map(str::to_owned);
    classify(
        e.to_string(),
        sqlstate.as_deref(),
        no_server_response,
        connecting,
    )
}

/// An error opening a dedicated session (for the advisory lock or a
/// reset), classified as described at [`classify`] and worded exactly as
/// the same failure is on a pool checkout ([`db_err`]), so a refused or
/// unreachable database reads the same on every command.
pub(crate) fn connect_err(e: prax_postgres::PgError) -> MigrationError {
    let no_server_response = match &e {
        prax_postgres::PgError::Postgres(pg) => pg.as_db_error().is_none(),
        prax_postgres::PgError::Pool(_) => true,
        _ => false,
    };
    // A pool error's SQLSTATE (the server refused the connection) is read
    // through its `QueryError` form.
    let sqlstate = match &e {
        prax_postgres::PgError::Postgres(pg) => pg.code().map(|c| c.code().to_owned()),
        _ => None,
    };
    let message = match &e {
        // Rendered as prax-postgres renders a failed pool checkout.
        prax_postgres::PgError::Postgres(pg) => {
            let detail = format!(
                "pool error: creating a connection: {}",
                prax_postgres::describe_pg_error(pg)
            );
            match sqlstate.as_deref() {
                Some(code) if code.starts_with("28") => {
                    prax_query::QueryError::authentication_failed(detail).to_string()
                }
                _ => prax_query::QueryError::connection(detail).to_string(),
            }
        }
        other => other.to_string(),
    };
    let sqlstate = sqlstate.or_else(|| {
        prax_query::QueryError::from(e)
            .sqlstate()
            .map(str::to_owned)
    });
    classify(message, sqlstate.as_deref(), no_server_response, true)
}

/// A store statement's error: a lock timeout or deadlock keeps its
/// SQLSTATE ([`MigrationError::Sql`]) so the store's lock retry can see it;
/// anything else is classified by [`db_err`].
fn store_err(e: prax_query::QueryError) -> MigrationError {
    if is_retryable_sql_state(e.sqlstate()) {
        MigrationError::from(e)
    } else {
        db_err(e)
    }
}

/// `options` with `lock_timeout` set to `policy`'s timeout (replacing any
/// already there): the connection options of a pool whose sessions run the
/// store's statements, so a lock held on the event log (an `ACCESS
/// EXCLUSIVE` lock taken by hand, a long `ALTER`) makes them fail with
/// `55P03` instead of waiting forever. [`PgMigrator`](super::PgMigrator)
/// builds its pool so.
pub fn with_lock_timeout_option(
    mut config: prax_postgres::PgConfig,
    policy: &LockRetryPolicy,
) -> prax_postgres::PgConfig {
    config.options.retain(|(key, _)| key != "lock_timeout");
    config.options.push((
        "lock_timeout".to_string(),
        format!("{}ms", policy.timeout_ms()),
    ));
    config
}

/// Row shape for event reads.
struct EventRow(MigrationEvent);

impl Model for EventRow {
    const MODEL_NAME: &'static str = "MigrationEvent";
    const TABLE_NAME: &'static str = TABLE;
    const PRIMARY_KEY: &'static [&'static str] = &["event_id"];
    const COLUMNS: &'static [&'static str] = &[
        "event_id",
        "migration_id",
        "event_type",
        "event_data",
        "created_at",
    ];
}

fn conversion(column: &str, message: impl ToString) -> RowError {
    RowError::TypeConversion {
        column: column.to_string(),
        message: message.to_string(),
    }
}

impl FromRow for EventRow {
    fn from_row(row: &impl RowRef) -> Result<Self, RowError> {
        let event_type = EventType::from_str(row.get_str("event_type")?)
            .map_err(|e| conversion("event_type", e))?;
        let event_data: EventData = serde_json::from_str(row.get_str("event_data")?)
            .map_err(|e| conversion("event_data", e))?;
        let micros = row.get_i64("created_us")?;
        let created_at = OffsetDateTime::from_unix_timestamp_nanos(i128::from(micros) * 1_000)
            .map_err(|e| conversion("created_at", e))?;
        Ok(EventRow(MigrationEvent {
            event_id: row.get_i64("event_id")?,
            migration_id: row.get_string("migration_id")?,
            event_type,
            event_data,
            created_at,
        }))
    }
}

/// Row shape for `RETURNING event_id`.
struct IdRow(i64);

impl Model for IdRow {
    const MODEL_NAME: &'static str = "MigrationEventId";
    const TABLE_NAME: &'static str = TABLE;
    const PRIMARY_KEY: &'static [&'static str] = &["event_id"];
    const COLUMNS: &'static [&'static str] = &["event_id"];
}

impl FromRow for IdRow {
    fn from_row(row: &impl RowRef) -> Result<Self, RowError> {
        Ok(IdRow(row.get_i64("event_id")?))
    }
}

/// Row shape for a single `def` text column.
struct DefRow(String);

impl Model for DefRow {
    const MODEL_NAME: &'static str = "ConstraintDef";
    const TABLE_NAME: &'static str = "pg_constraint";
    const PRIMARY_KEY: &'static [&'static str] = &["def"];
    const COLUMNS: &'static [&'static str] = &["def"];
}

impl FromRow for DefRow {
    fn from_row(row: &impl RowRef) -> Result<Self, RowError> {
        Ok(DefRow(row.get_string("def")?))
    }
}

/// An applied migration and the event id that made it applied, which
/// orders [`MigrationHistoryRepository::get_applied`].
struct AppliedEntry {
    applied_by_event: i64,
    record: MigrationRecord,
}

/// Row shape for [`TABLE_COLUMNS_SQL`].
struct ColumnRow {
    name: String,
    data_type: String,
}

impl Model for ColumnRow {
    const MODEL_NAME: &'static str = "InformationSchemaColumn";
    const TABLE_NAME: &'static str = "columns";
    const PRIMARY_KEY: &'static [&'static str] = &["column_name"];
    const COLUMNS: &'static [&'static str] = &["column_name", "data_type"];
}

impl FromRow for ColumnRow {
    fn from_row(row: &impl RowRef) -> Result<Self, RowError> {
        Ok(ColumnRow {
            name: row.get_string("column_name")?,
            data_type: row.get_string("data_type")?,
        })
    }
}

/// PostgreSQL migration event store and history repository.
///
/// `initialize` must run under the migration advisory lock (see its docs).
///
/// Events live in `"<schema>"."_prax_migrations"` (schema defaults to
/// `public`); history is derived by replaying them through
/// [`MigrationState`].
#[derive(Clone)]
pub struct PgMigrationStore {
    engine: PgEngine,
    schema: String,
    table: String,
    lock_retry: Option<LockRetryPolicy>,
}

impl PgMigrationStore {
    /// Create a store on the `public` schema.
    pub fn new(engine: PgEngine) -> Self {
        Self {
            engine,
            schema: DEFAULT_SCHEMA.to_string(),
            table: TABLE.to_string(),
            lock_retry: None,
        }
    }

    /// Retry the store's own statements (reading and appending events,
    /// creating the event log) that fail on a lock (`55P03`, `40P01`) as
    /// `policy` says: up to `policy.retries` more times, `policy.backoff`
    /// apart. After the last attempt the error names the event log and the
    /// lock. Statements run through [`append_in`](Self::append_in) are part
    /// of their caller's transaction and are never retried here.
    ///
    /// The statements wait for a lock only as long as their session's
    /// `lock_timeout`: build the engine's pool with
    /// [`with_lock_timeout_option`] (as `PgMigrator` does), or a lock held
    /// on the event log makes them wait forever.
    pub fn with_lock_retry(mut self, policy: LockRetryPolicy) -> Self {
        self.lock_retry = Some(policy);
        self
    }

    /// Run `attempt` (one of the store's own statements, described by
    /// `what`) under the lock retry policy, if any.
    async fn retrying<T, F, Fut>(&self, what: &str, mut attempt: F) -> MigrateResult<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = MigrateResult<T>>,
    {
        let Some(policy) = &self.lock_retry else {
            return attempt().await;
        };
        let mut attempts = 0u32;
        loop {
            attempts += 1;
            let err = match attempt().await {
                Ok(value) => {
                    return Ok(value);
                }
                Err(err) => err,
            };
            if !is_retryable_sql_state(err.sqlstate()) {
                return Err(err);
            }
            if attempts > policy.retries {
                // The failure's own text, without its `SQL error: ` (this
                // error says that once).
                let failure = match &err {
                    MigrationError::Sql { message, .. } => message.clone(),
                    other => other.to_string(),
                };
                return Err(MigrationError::Sql {
                    sqlstate: err.sqlstate().map(str::to_string),
                    message: format!(
                        "{what} the migration event log {} could not get its lock: \
                         {attempts} attempts, each waiting up to lock_timeout ({} ms), \
                         failed ({failure}). Another session holds a conflicting lock on it \
                         (see pg_locks and pg_stat_activity): end that session or wait for \
                         it, then run the command again; [migrate] lock_timeout_ms and \
                         lock_retries set how long to wait",
                        self.qualified_table(),
                        policy.timeout_ms(),
                    ),
                });
            }
            tokio::time::sleep(policy.backoff).await;
        }
    }

    /// Use a different schema for the event log.
    pub fn with_schema(mut self, schema: impl Into<String>) -> Self {
        self.schema = schema.into();
        self
    }

    /// The engine this store runs on.
    pub fn engine(&self) -> &PgEngine {
        &self.engine
    }

    fn qualified_table(&self) -> String {
        format!("{}.{}", quote_ident(&self.schema), quote_ident(&self.table))
    }

    /// Append an event through `tx`, so it commits or rolls back with the
    /// rest of that transaction. Returns the new event id.
    pub async fn append_in(
        &self,
        tx: &PgEngine,
        migration_id: &str,
        event_type: EventType,
        data: EventData,
    ) -> MigrateResult<i64> {
        let json = serde_json::to_string(&data)
            .map_err(|e| MigrationError::Database(format!("serialize event data: {e}")))?;
        let sql = format!(
            "INSERT INTO {} (migration_id, event_type, event_data) \
             VALUES ($1, $2, $3::text::jsonb) RETURNING event_id",
            self.qualified_table()
        );
        let row: IdRow = tx
            .query_one(
                &sql,
                vec![
                    FilterValue::String(migration_id.to_string()),
                    FilterValue::String(event_type.as_str().to_string()),
                    FilterValue::String(json),
                ],
            )
            .await
            // `From` keeps the SQLSTATE, so a lock timeout here (inside a step's
            // transaction) is retried like one in the step itself.
            .map_err(MigrationError::from)?;
        Ok(row.0)
    }

    async fn select_events(
        &self,
        where_clause: &str,
        params: Vec<FilterValue>,
    ) -> MigrateResult<Vec<MigrationEvent>> {
        let sql = format!(
            "SELECT {EVENT_COLUMNS} FROM {} {where_clause} ORDER BY event_id",
            self.qualified_table()
        );
        let rows: Vec<EventRow> = self
            .retrying("reading events from", || {
                let params = params.clone();
                let sql = &sql;
                async move { self.engine.query_many(sql, params).await.map_err(store_err) }
            })
            .await?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }

    async fn init_sql(&self) -> MigrateResult<()> {
        self.retrying("creating or upgrading", || self.init_sql_on(&self.engine))
            .await
    }

    /// Create the schema if missing, then create or upgrade the event log,
    /// on `engine` (which may be bound to a transaction).
    ///
    /// The `valid_event_type` constraint is replaced (`ALTER TABLE`, which
    /// needs the table's owner) only when it is missing or lacks
    /// `step_applied`; on an up-to-date table this issues no `ALTER`.
    pub(crate) async fn init_sql_on(&self, engine: &PgEngine) -> MigrateResult<()> {
        // Postgres checks database-level CREATE before `IF NOT EXISTS`, so
        // only issue CREATE SCHEMA when the schema is actually missing
        // (`public` always exists).
        let existing: Option<IdRow> = engine
            .query_optional(
                "SELECT 1::bigint AS event_id FROM pg_namespace WHERE nspname = $1",
                vec![FilterValue::String(self.schema.clone())],
            )
            .await
            .map_err(db_err)?;
        let create_schema = if existing.is_none() {
            format!("CREATE SCHEMA {};\n", quote_ident(&self.schema))
        } else {
            String::new()
        };
        let sql =
            POSTGRES_EVENT_LOG_INIT_SQL.replace("\"_prax_migrations\"", &self.qualified_table());
        // Index names are created in the table's schema, so the shared
        // names cannot collide across schemas.
        engine
            .batch_execute(&format!("{create_schema}{sql}"))
            .await
            // `From` keeps the server's message and SQLSTATE.
            .map_err(MigrationError::from)?;

        let constraint: Option<DefRow> = engine
            .query_optional(
                "SELECT pg_get_constraintdef(c.oid) AS def FROM pg_constraint c \
                 WHERE c.conrelid = to_regclass($1) AND c.conname = 'valid_event_type'",
                vec![FilterValue::String(self.qualified_table())],
            )
            .await
            .map_err(db_err)?;
        if constraint.is_some_and(|c| c.0.contains("step_applied")) {
            return Ok(());
        }
        let upgrade = POSTGRES_EVENT_LOG_CONSTRAINT_UPGRADE_SQL
            .replace("\"_prax_migrations\"", &self.qualified_table());
        engine
            .batch_execute(&upgrade)
            .await
            .map_err(MigrationError::from)
    }

    /// The schema holding the event log.
    pub(crate) fn schema(&self) -> &str {
        &self.schema
    }

    /// The event log's table name (unqualified).
    pub(crate) fn table(&self) -> &str {
        &self.table
    }

    /// `"<schema>"."<name>"` for a relation in the store's schema.
    pub(crate) fn qualify(&self, name: &str) -> String {
        format!("{}.{}", quote_ident(&self.schema), quote_ident(name))
    }

    /// `(column_name, data_type)` of table `table` in the configured schema,
    /// in column order; empty when there is no such table.
    pub(crate) async fn table_columns(&self, table: &str) -> MigrateResult<Vec<(String, String)>> {
        let rows: Vec<ColumnRow> = self
            .retrying("reading a table's columns next to", || async {
                self.engine
                    .query_many(
                        TABLE_COLUMNS_SQL,
                        vec![
                            FilterValue::String(self.schema.clone()),
                            FilterValue::String(table.to_string()),
                        ],
                    )
                    .await
                    .map_err(store_err)
            })
            .await?;
        Ok(rows.into_iter().map(|r| (r.name, r.data_type)).collect())
    }

    /// Whether any relation (table, view, index, sequence, ...) named `name`
    /// exists in the configured schema.
    pub(crate) async fn relation_exists(&self, name: &str) -> MigrateResult<bool> {
        let row: Option<IdRow> = self
            .retrying("looking up a relation next to", || async {
                self.engine
                    .query_optional(
                        "SELECT 1::bigint AS event_id FROM pg_class c \
                         JOIN pg_namespace n ON n.oid = c.relnamespace \
                         WHERE n.nspname = $1 AND c.relname = $2",
                        vec![
                            FilterValue::String(self.schema.clone()),
                            FilterValue::String(name.to_string()),
                        ],
                    )
                    .await
                    .map_err(store_err)
            })
            .await?;
        Ok(row.is_some())
    }

    /// Whether the event log table exists in the configured schema.
    pub async fn event_log_exists(&self) -> MigrateResult<bool> {
        self.relation_exists(&self.table).await
    }

    async fn state(&self) -> MigrateResult<(Vec<MigrationEvent>, MigrationState)> {
        let events = self.get_all_events().await?;
        let state = MigrationState::from_events(events.clone());
        Ok((events, state))
    }
}

/// Whether `e` marks its migration applied: an `Applied` event, or a
/// `Resolved` baseline, adoption or "applied" resolution.
pub(crate) fn marks_applied(e: &MigrationEvent) -> bool {
    match (&e.event_type, &e.event_data) {
        (EventType::Applied, _) => true,
        (
            EventType::Resolved,
            EventData::Resolved {
                resolution_type, ..
            },
        ) => matches!(resolution_type.as_str(), "baseline" | "adopted" | "applied"),
        _ => false,
    }
}

#[async_trait]
impl MigrationEventStore for PgMigrationStore {
    async fn append_event(
        &self,
        migration_id: &str,
        event_type: EventType,
        event_data: EventData,
    ) -> MigrateResult<i64> {
        self.retrying("appending an event to", || {
            self.append_in(&self.engine, migration_id, event_type, event_data.clone())
        })
        .await
    }

    async fn get_events(&self, migration_id: &str) -> MigrateResult<Vec<MigrationEvent>> {
        self.select_events(
            "WHERE migration_id = $1",
            vec![FilterValue::String(migration_id.to_string())],
        )
        .await
    }

    async fn get_all_events(&self) -> MigrateResult<Vec<MigrationEvent>> {
        self.select_events("", Vec::new()).await
    }

    async fn get_events_by_type(
        &self,
        event_type: EventType,
    ) -> MigrateResult<Vec<MigrationEvent>> {
        self.select_events(
            "WHERE event_type = $1",
            vec![FilterValue::String(event_type.as_str().to_string())],
        )
        .await
    }

    async fn get_events_since(&self, since: OffsetDateTime) -> MigrateResult<Vec<MigrationEvent>> {
        let micros = (since.unix_timestamp_nanos() / 1_000) as i64;
        self.select_events(
            "WHERE created_at >= timestamptz 'epoch' + $1::bigint * interval '1 microsecond'",
            vec![FilterValue::Int(micros)],
        )
        .await
    }

    /// Create the event log's schema if missing, then create or upgrade the
    /// event log.
    ///
    /// **Concurrency:** this checks whether the schema exists and then
    /// creates it, and may `ALTER` the table: two callers racing can both
    /// try to create the schema, and one fails. Callers must hold the
    /// migration advisory lock ([`pg_advisory_lock`](super::pg_advisory_lock),
    /// same key as every other migrator), as `PgMigrator` does.
    async fn initialize(&self) -> MigrateResult<()> {
        self.init_sql().await
    }

    async fn acquire_lock(&self) -> MigrateResult<MigrationLock> {
        Err(MigrationError::InvalidMigration(
            "use pg_advisory_lock".to_string(),
        ))
    }
}

#[async_trait]
impl MigrationHistoryRepository for PgMigrationStore {
    /// Create the event log's schema if missing, then create or upgrade the
    /// event log.
    ///
    /// **Concurrency:** this checks whether the schema exists and then
    /// creates it, and may `ALTER` the table: two callers racing can both
    /// try to create the schema, and one fails. Callers must hold the
    /// migration advisory lock ([`pg_advisory_lock`](super::pg_advisory_lock),
    /// same key as every other migrator), as `PgMigrator` does.
    async fn initialize(&self) -> MigrateResult<()> {
        self.init_sql().await
    }

    async fn get_applied(&self) -> MigrateResult<Vec<MigrationRecord>> {
        let (events, state) = self.state().await?;
        let mut records = Vec::new();
        for status in state.get_applied() {
            // The event that most recently made it applied (an `Applied`
            // run, or a baseline/adopted/applied resolution), not a later
            // one such as an accepted checksum: it sets the apply order.
            let Some(marker) = events
                .iter()
                .rev()
                .find(|e| e.migration_id == status.migration_id && marks_applied(e))
            else {
                continue;
            };
            let (event_checksum, duration_ms) = match &marker.event_data {
                EventData::Applied {
                    checksum,
                    duration_ms,
                    ..
                } => (checksum.clone(), *duration_ms),
                _ => (status.checksum.clone(), 0),
            };
            let (applied_at, event_id) = (marker.created_at, marker.event_id);
            // The replayed status carries the latest checksum (a resolution
            // can change it after the last Applied event).
            let checksum = if status.checksum.is_empty() {
                event_checksum
            } else {
                status.checksum.clone()
            };
            records.push(AppliedEntry {
                applied_by_event: event_id,
                record: MigrationRecord {
                    id: status.migration_id.clone(),
                    checksum,
                    applied_at,
                    duration_ms,
                    rolled_back: false,
                },
            });
        }
        records.sort_by_key(|entry| entry.applied_by_event);
        Ok(records.into_iter().map(|entry| entry.record).collect())
    }

    async fn is_applied(&self, id: &str) -> MigrateResult<bool> {
        let events = self.get_events(id).await?;
        Ok(MigrationState::from_events(events).is_applied(id))
    }

    async fn record_applied(
        &self,
        id: &str,
        checksum: &str,
        duration_ms: i64,
    ) -> MigrateResult<()> {
        self.append_event(
            id,
            EventType::Applied,
            EventData::Applied {
                checksum: checksum.to_string(),
                duration_ms,
                applied_by: None,
                up_sql_preview: None,
                auto_generated: false,
            },
        )
        .await
        .map(|_| ())
    }

    /// Appends `Resolved { "baseline" }`: applied without running, so
    /// rolling it back is refused.
    async fn record_baseline(&self, id: &str, checksum: &str, reason: &str) -> MigrateResult<()> {
        self.append_event(
            id,
            EventType::Resolved,
            EventData::Resolved {
                resolution_type: "baseline".to_string(),
                old_checksum: None,
                new_checksum: Some(checksum.to_string()),
                reason: reason.to_string(),
                resolved_by: None,
            },
        )
        .await
        .map(|_| ())
    }

    async fn record_rollback(&self, id: &str) -> MigrateResult<()> {
        let events = self.get_events(id).await?;
        let last_applied = events
            .iter()
            .rev()
            .find(|e| e.event_type == EventType::Applied);
        let Some(MigrationEvent {
            event_id,
            event_data: EventData::Applied { checksum, .. },
            ..
        }) = last_applied
        else {
            return Err(MigrationError::NotFound(id.to_string()));
        };
        self.append_event(
            id,
            EventType::RolledBack,
            EventData::RolledBack {
                checksum: checksum.clone(),
                duration_ms: 0,
                rolled_back_by: None,
                reason: None,
                parent_event_id: *event_id,
                down_sql_preview: None,
            },
        )
        .await
        .map(|_| ())
    }

    async fn get_last_applied(&self) -> MigrateResult<Option<MigrationRecord>> {
        Ok(self.get_applied().await?.pop())
    }

    async fn acquire_lock(&self) -> MigrateResult<MigrationLock> {
        Err(MigrationError::InvalidMigration(
            "use pg_advisory_lock".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prax_query::{ErrorCode, QueryError};

    /// Only a connection that got no server response is
    /// `ConnectionFailed`; a refusal with a SQLSTATE (whatever its class) is
    /// `ConnectionRefused` with its message, and an exhausted pool is
    /// `Database`.
    #[test]
    fn db_err_maps_only_connect_failures_to_connection_failed() {
        for err in [
            QueryError::connection("refused"),
            QueryError::new(ErrorCode::ConnectionTimeout, "timed out"),
            QueryError::new(ErrorCode::SslError, "tls"),
        ] {
            assert!(
                matches!(db_err(err), MigrationError::ConnectionFailed(_)),
                "connect failure"
            );
        }
        let auth = db_err(
            QueryError::authentication_failed(
                "FATAL 28P01: password authentication failed for user \"app\"",
            )
            .with_sqlstate("28P01"),
        );
        assert!(
            matches!(auth, MigrationError::ConnectionRefused { ref sqlstate, .. } if sqlstate == "28P01"),
            "{auth:?}"
        );
        assert!(auth.to_string().contains("28P01"), "{auth}");
        assert!(!auth.is_recoverable(), "{auth:?}");
        let exhausted = db_err(QueryError::pool_exhausted(4));
        assert!(
            matches!(exhausted, MigrationError::Database(_)),
            "{exhausted:?}"
        );
    }

    /// A pool checkout the server refused (prax-postgres reports it as a
    /// connection error carrying the SQLSTATE) is `ConnectionRefused`, as
    /// the same refusal is on the advisory-lock session: missing database,
    /// too many connections, starting up, and every class-28 code. The
    /// transient ones are recoverable.
    #[test]
    fn db_err_classifies_server_refusals_by_sqlstate() {
        for (code, text, transient) in [
            (
                "3D000",
                "FATAL 3D000: database \"nope\" does not exist",
                false,
            ),
            (
                "53300",
                "FATAL 53300: sorry, too many clients already",
                true,
            ),
            (
                "57P03",
                "FATAL 57P03: the database system is starting up",
                true,
            ),
            ("08004", "FATAL 08004: server rejected the connection", true),
            ("28000", "FATAL 28000: no pg_hba.conf entry for host", false),
        ] {
            let err = db_err(QueryError::connection(text).with_sqlstate(code));
            assert!(
                matches!(err, MigrationError::ConnectionRefused { .. }),
                "{code}: {err:?}"
            );
            assert_eq!(err.sqlstate(), Some(code));
            assert_eq!(err.is_recoverable(), transient, "{code}");
            assert!(err.to_string().contains(code), "{err}");
            assert!(!err.to_string().contains("Could not connect"), "{err}");
        }
    }

    /// A query whose session the server ended (57P01 admin shutdown, 57P02
    /// crash shutdown) lost the connection; any other failed query is
    /// `Database`.
    #[test]
    fn db_err_classifies_an_ended_session_as_connection_lost() {
        for code in ["57P01", "57P02"] {
            let err = db_err(
                QueryError::database(format!("FATAL {code}: terminating connection"))
                    .with_sqlstate(code),
            );
            assert!(matches!(err, MigrationError::ConnectionLost(_)), "{err:?}");
            assert!(err.to_string().contains("transactional = false"), "{err}");
        }
        let other = db_err(QueryError::database("relation missing").with_sqlstate("42P01"));
        assert!(matches!(other, MigrationError::Database(_)), "{other:?}");
    }

    /// A lock timeout or deadlock keeps its SQLSTATE for the lock retry;
    /// anything else is classified as before.
    #[test]
    fn store_err_keeps_lock_failures_retryable() {
        for code in ["55P03", "40P01"] {
            let err = store_err(QueryError::database("locked").with_sqlstate(code));
            assert_eq!(err.sqlstate(), Some(code), "{err:?}");
        }
        let other = store_err(QueryError::database("relation missing").with_sqlstate("42P01"));
        assert!(matches!(other, MigrationError::Database(_)), "{other:?}");
    }

    /// The pool option replaces any `lock_timeout` the URL set.
    #[test]
    fn the_lock_timeout_option_follows_the_policy() {
        let mut config = prax_postgres::PgConfig::from_url(
            "postgres://u@localhost/db?options=-c%20lock_timeout%3D0",
        )
        .unwrap();
        config
            .options
            .push(("lock_timeout".to_string(), "0".to_string()));
        let policy = LockRetryPolicy {
            timeout: std::time::Duration::from_millis(750),
            ..LockRetryPolicy::default()
        };
        let config = with_lock_timeout_option(config, &policy);
        let timeouts: Vec<&str> = config
            .options
            .iter()
            .filter(|(k, _)| k == "lock_timeout")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(timeouts, ["750ms"]);
    }

    /// `classify` is the one rule both paths use.
    #[test]
    fn classify_needs_both_no_sqlstate_and_no_server_response_for_connection_failed() {
        assert!(matches!(
            classify("x".into(), None, true, true),
            MigrationError::ConnectionFailed(_)
        ));
        assert!(matches!(
            classify("x".into(), Some("3D000"), true, true),
            MigrationError::ConnectionRefused { .. }
        ));
        assert!(matches!(
            classify("x".into(), None, false, true),
            MigrationError::Database(_)
        ));
        assert!(matches!(
            classify("x".into(), Some("57P01"), false, false),
            MigrationError::ConnectionLost(_)
        ));
    }

    /// A connect error with no server behind it (a config error, an
    /// unreachable pool) follows the same rule on the dedicated-session
    /// path, and its message has no internal prefix.
    #[test]
    fn connect_err_without_a_server_response() {
        let config = connect_err(prax_postgres::PgError::config("bad"));
        assert!(matches!(config, MigrationError::Database(_)), "{config:?}");
        assert!(!config.to_string().contains("advisory lock"), "{config}");
    }
}
