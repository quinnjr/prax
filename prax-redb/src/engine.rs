//! The redb query engine.

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use prax_query::error::{QueryError, QueryResult};
use prax_query::filter::FilterValue;
use prax_query::row::FromRow;
use prax_query::traits::{BoxFuture, Model, QueryEngine};
use redb::{Database, Durability, ReadableDatabase, WriteTransaction};
use sqlparser::ast;
use tokio::sync::{Mutex, OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};
use tokio::task::spawn_blocking;
use tracing::{trace, warn};

use crate::compile::{Script, is_query};
use crate::config::RedbConfig;
use crate::error::{RedbError, RedbResult};
use crate::row_ref::RedbRowRef;
use crate::statement::{self, Output};
use crate::store::{Store, memory_backend};
use crate::value::Value;

/// Query engine storing its data in an embedded [redb] database.
///
/// Cloning is cheap and clones share the database. Reads run concurrently on
/// consistent snapshots; redb allows one write transaction at a time, so
/// writes queue up and fail once they have waited for
/// [`RedbConfig::write_timeout`].
///
/// Every statement is atomic: it either takes effect completely or not at
/// all. Statements run on Tokio's blocking thread pool, so the engine must be
/// used inside a Tokio runtime.
///
/// # Cancellation
///
/// Dropping the future of a running statement does not interrupt it; a write
/// may still be committed. Dropping the future of
/// [`transaction`](QueryEngine::transaction) before its closure finishes
/// rolls the transaction back.
#[derive(Clone)]
pub struct RedbEngine {
    shared: Arc<Shared>,
    /// Set while inside a transaction.
    transaction: Option<Arc<Transaction>>,
}

struct Shared {
    database: Database,
    write_timeout: Duration,
    durable: bool,
    /// Held by the current writer. Waiting here instead of in redb keeps
    /// blocked writers off the blocking thread pool and allows a timeout.
    writer: Arc<Semaphore>,
}

/// An open transaction, shared by the engines passed to its closure.
struct Transaction {
    /// `None` once committed or rolled back.
    writer: Arc<Mutex<Option<Writer>>>,
    /// A write or a nested transaction did not complete, so nothing may be
    /// committed. Never cleared.
    aborted: AtomicBool,
    /// Nested transactions that have started but not completed.
    nested: AtomicUsize,
    /// The closure is gone. Whoever holds the lock last rolls back.
    closed: AtomicBool,
}

impl Transaction {
    async fn lock(self: &Arc<Self>) -> Locked {
        // If this is cancelled just after it was given the lock, nobody else
        // is left to roll back.
        let _reap = ReapOnDrop(self);
        let guard = self.writer.clone().lock_owned().await;
        Locked {
            transaction: self.clone(),
            writing: false,
            guard: Some(guard),
        }
    }

    /// Roll back if the transaction was closed and nobody is using it.
    fn reap(&self) {
        if self.closed.load(SeqCst)
            && let Ok(mut writer) = self.writer.try_lock()
        {
            *writer = None;
        }
    }
}

struct ReapOnDrop<'a>(&'a Transaction);

impl Drop for ReapOnDrop<'_> {
    fn drop(&mut self) {
        self.0.reap();
    }
}

/// Exclusive use of a transaction.
struct Locked {
    transaction: Arc<Transaction>,
    /// A write was started but has not succeeded: abort when dropped.
    writing: bool,
    /// Always set until dropped.
    guard: Option<OwnedMutexGuard<Option<Writer>>>,
}

impl Locked {
    fn writer(&self) -> RedbResult<&WriteTransaction> {
        if self.transaction.closed.load(SeqCst) {
            return Err(RedbError::TransactionClosed);
        }
        if self.transaction.aborted.load(SeqCst) {
            return Err(RedbError::TransactionAborted);
        }
        match self.guard.as_deref() {
            Some(Some(writer)) => Ok(&writer.inner),
            _ => Err(RedbError::TransactionClosed),
        }
    }

    fn take(&mut self) -> Option<Writer> {
        self.guard.as_deref_mut().and_then(Option::take)
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        // Whoever gets the lock next must see this.
        if self.writing {
            self.transaction.aborted.store(true, SeqCst);
        }
        // Release the lock before looking at the flag: `CloseOnDrop` sets
        // the flag before trying the lock, so one of the two rolls back.
        self.guard = None;
        self.transaction.reap();
    }
}

/// Permission to write, see [`RedbEngine::write_access`].
enum WriteAccess {
    New(Box<Writer>),
    /// Aborts the transaction if dropped without writing successfully, for
    /// example because the statement could not be parsed.
    Current(Locked),
}

impl WriteAccess {
    /// Run `work`. A new transaction is committed only if it succeeds; the
    /// current one is aborted if it does not.
    fn write<R>(self, work: impl FnOnce(&WriteTransaction) -> RedbResult<R>) -> RedbResult<R> {
        match self {
            Self::New(writer) => {
                let result = work(&writer.inner)?;
                writer.inner.commit()?;
                Ok(result)
            }
            Self::Current(mut locked) => {
                let result = work(locked.writer()?)?;
                locked.writing = false;
                Ok(result)
            }
        }
    }
}

/// Aborts the transaction unless told that the work completed: on errors,
/// panics and cancellation.
struct AbortOnDrop(Option<Arc<Transaction>>);

impl AbortOnDrop {
    fn completed(mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(transaction) = &self.0 {
            transaction.aborted.store(true, SeqCst);
        }
    }
}

/// Rolls a transaction back when its future is dropped or panics, even if
/// the closure leaked an engine or left a statement running.
struct CloseOnDrop(Arc<Transaction>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.closed.store(true, SeqCst);
        self.0.reap();
    }
}

struct Writer {
    inner: WriteTransaction,
    _permit: OwnedSemaphorePermit,
}

impl std::fmt::Debug for RedbEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedbEngine")
            .field("in_transaction", &self.transaction.is_some())
            .finish_non_exhaustive()
    }
}

impl RedbEngine {
    /// Open the database described by `config`.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be opened, is not a redb database, or is
    /// already open in another process.
    pub async fn open(config: RedbConfig) -> RedbResult<Self> {
        spawn_blocking(move || {
            let mut builder = Database::builder();
            if let Some(bytes) = config.cache_size {
                builder.set_cache_size(bytes);
            }
            let database = match &config.path {
                Some(path) => builder.create(path)?,
                None => builder.create_with_backend(memory_backend())?,
            };
            Ok(Self::with_database(
                database,
                config.write_timeout,
                config.durable,
            ))
        })
        .await?
    }

    /// Open a database file with default settings, creating it if needed.
    ///
    /// # Errors
    ///
    /// See [`RedbEngine::open`].
    pub async fn file(path: impl AsRef<Path>) -> RedbResult<Self> {
        Self::open(RedbConfig::file(path)).await
    }

    /// Create an empty in-memory database.
    ///
    /// # Errors
    ///
    /// See [`RedbEngine::open`].
    pub async fn in_memory() -> RedbResult<Self> {
        Self::open(RedbConfig::in_memory()).await
    }

    /// Use a database that is already open. Every table this engine creates
    /// has a name starting with `prax:`, so it can share the database with
    /// other tables.
    pub fn from_database(database: Database) -> Self {
        let defaults = RedbConfig::in_memory();
        Self::with_database(database, defaults.write_timeout, defaults.durable)
    }

    fn with_database(database: Database, write_timeout: Duration, durable: bool) -> Self {
        Self {
            shared: Arc::new(Shared {
                database,
                write_timeout,
                durable,
                writer: Arc::new(Semaphore::new(1)),
            }),
            transaction: None,
        }
    }

    /// The underlying redb database.
    ///
    /// A write transaction opened directly on it blocks this engine's writes
    /// without regard to the configured timeout.
    pub fn database(&self) -> &Database {
        &self.shared.database
    }

    /// Create the table for a model, or add the columns it lacks.
    ///
    /// Returns whether the schema changed. Columns are untyped: values are
    /// stored as bound. A model does not expose its unique fields, column
    /// types or defaults, so use `CREATE TABLE` through
    /// [`execute_raw`](QueryEngine::execute_raw) for a table that needs
    /// them; `ensure_table` then leaves those columns as they are.
    ///
    /// # Errors
    ///
    /// Fails if the table exists with a different primary key.
    pub async fn ensure_table<M: Model>(&self) -> QueryResult<bool> {
        let access = self.write_access().await?;
        let done = spawn_blocking(move || {
            access.write(|txn| {
                statement::ensure_table(txn, M::TABLE_NAME, M::COLUMNS, M::PRIMARY_KEY)
            })
        })
        .await;
        Ok(done.map_err(RedbError::from)??)
    }

    /// Open a write transaction once no other one is active.
    async fn begin(&self) -> RedbResult<Writer> {
        let timeout = self.shared.write_timeout;
        let permit = tokio::time::timeout(timeout, self.shared.writer.clone().acquire_owned())
            .await
            .map_err(|_| RedbError::Busy(timeout))?
            .map_err(|_| RedbError::TransactionClosed)?;
        let shared = self.shared.clone();
        spawn_blocking(move || {
            let mut inner = shared.database.begin_write()?;
            if !shared.durable {
                inner.set_durability(Durability::None)?;
            }
            Ok(Writer {
                inner,
                _permit: permit,
            })
        })
        .await?
    }

    /// Wait for write access: to the current transaction, or to a new one.
    async fn write_access(&self) -> RedbResult<WriteAccess> {
        Ok(match &self.transaction {
            None => WriteAccess::New(Box::new(self.begin().await?)),
            Some(transaction) => {
                let mut locked = transaction.lock().await;
                locked.writing = true;
                WriteAccess::Current(locked)
            }
        })
    }

    /// Run a statement and decode its output before anything is committed.
    async fn run<R, F>(
        &self,
        sql: &str,
        params: Vec<FilterValue>,
        max: Option<usize>,
        decode: F,
    ) -> QueryResult<R>
    where
        R: Send + 'static,
        F: FnOnce(Output) -> RedbResult<R> + Send + 'static,
    {
        trace!(sql, "redb statement");
        self.run_inner(sql.to_string(), params, max, decode)
            .await
            .map_err(|e| QueryError::from(e).with_sql(sql))
    }

    async fn run_inner<R, F>(
        &self,
        sql: String,
        params: Vec<FilterValue>,
        max: Option<usize>,
        decode: F,
    ) -> RedbResult<R>
    where
        R: Send + 'static,
        F: FnOnce(Output) -> RedbResult<R> + Send + 'static,
    {
        let convert = |params: Vec<FilterValue>| {
            let params = params.into_iter().map(Value::from_parameter);
            params.collect::<RedbResult<Vec<_>>>()
        };
        if !is_query(&sql) {
            // First, so that every failure from here on aborts.
            let access = self.write_access().await?;
            let params = convert(params)?;
            return blocking(sql, move |statement| {
                access.write(|txn| decode(statement::run_write(txn, &statement, &params)?))
            })
            .await;
        }
        let params = convert(params)?;
        let read = move |store: &dyn Store, statement: &ast::Statement| {
            decode(statement::run_query(store, statement, &params, max)?)
        };
        match &self.transaction {
            None => {
                let shared = self.shared.clone();
                blocking(sql, move |s| read(&shared.database.begin_read()?, &s)).await
            }
            Some(transaction) => {
                let locked = transaction.lock().await;
                blocking(sql, move |s| read(locked.writer()?, &s)).await
            }
        }
    }

    async fn rows<T: FromRow + Send + 'static>(
        &self,
        sql: String,
        params: Vec<FilterValue>,
    ) -> QueryResult<Vec<T>> {
        self.run(&sql, params, None, |output| models(output, None))
            .await
    }

    async fn first<T: FromRow + Send + 'static>(
        &self,
        sql: String,
        params: Vec<FilterValue>,
    ) -> QueryResult<Option<T>> {
        self.run(&sql, params, Some(1), |output| {
            Ok(models(output, Some(1))?.pop())
        })
        .await
    }
}

/// Decode output rows, at most `max` of them.
fn models<T: FromRow>(output: Output, max: Option<usize>) -> RedbResult<Vec<T>> {
    if output.columns.is_empty() && output.affected > 0 {
        return Err(RedbError::Unsupported(
            "returning rows from a write without a RETURNING clause".into(),
        ));
    }
    let columns = output.columns;
    output
        .rows
        .into_iter()
        .take(max.unwrap_or(usize::MAX))
        .map(|row| Ok(T::from_row(&RedbRowRef::new(columns.clone(), row))?))
        .collect()
}

/// Parse a statement and run `job` with it, off the async threads.
async fn blocking<R, F>(sql: String, job: F) -> RedbResult<R>
where
    R: Send + 'static,
    F: FnOnce(ast::Statement) -> RedbResult<R> + Send + 'static,
{
    spawn_blocking(move || Script::new(&sql)?.run(job)).await?
}

impl QueryEngine for RedbEngine {
    fn dialect(&self) -> &dyn prax_query::dialect::SqlDialect {
        &prax_query::dialect::Sqlite
    }

    fn query_many<T: Model + FromRow + Send + 'static>(
        &self,
        sql: &str,
        params: Vec<FilterValue>,
    ) -> BoxFuture<'_, QueryResult<Vec<T>>> {
        Box::pin(self.rows(sql.to_string(), params))
    }

    fn query_one<T: Model + FromRow + Send + 'static>(
        &self,
        sql: &str,
        params: Vec<FilterValue>,
    ) -> BoxFuture<'_, QueryResult<T>> {
        let sql = sql.to_string();
        Box::pin(async move {
            self.first(sql, params)
                .await?
                .ok_or_else(|| QueryError::not_found(T::MODEL_NAME))
        })
    }

    fn query_optional<T: Model + FromRow + Send + 'static>(
        &self,
        sql: &str,
        params: Vec<FilterValue>,
    ) -> BoxFuture<'_, QueryResult<Option<T>>> {
        Box::pin(self.first(sql.to_string(), params))
    }

    fn execute_insert<T: Model + FromRow + Send + 'static>(
        &self,
        sql: &str,
        params: Vec<FilterValue>,
    ) -> BoxFuture<'_, QueryResult<T>> {
        self.query_one(sql, params)
    }

    fn execute_update<T: Model + FromRow + Send + 'static>(
        &self,
        sql: &str,
        params: Vec<FilterValue>,
    ) -> BoxFuture<'_, QueryResult<Vec<T>>> {
        self.query_many(sql, params)
    }

    fn execute_delete(
        &self,
        sql: &str,
        params: Vec<FilterValue>,
    ) -> BoxFuture<'_, QueryResult<u64>> {
        self.execute_raw(sql, params)
    }

    fn execute_raw(&self, sql: &str, params: Vec<FilterValue>) -> BoxFuture<'_, QueryResult<u64>> {
        let sql = sql.to_string();
        Box::pin(async move {
            self.run(&sql, params, None, |output| Ok(output.affected))
                .await
        })
    }

    fn count(&self, sql: &str, params: Vec<FilterValue>) -> BoxFuture<'_, QueryResult<u64>> {
        let sql = sql.to_string();
        Box::pin(async move {
            self.run(&sql, params, Some(1), |output| {
                match output.rows.first().and_then(|row| row.first()) {
                    Some(Value::Int(n)) => u64::try_from(*n)
                        .map_err(|_| RedbError::Type(format!("negative count {n}"))),
                    other => Err(RedbError::Type(format!(
                        "expected an integer count, got {other:?}"
                    ))),
                }
            })
            .await
        })
    }

    fn aggregate_query(
        &self,
        sql: &str,
        params: Vec<FilterValue>,
    ) -> BoxFuture<'_, QueryResult<Vec<HashMap<String, FilterValue>>>> {
        let sql = sql.to_string();
        Box::pin(async move {
            self.run(&sql, params, None, |output| {
                let columns = output.columns;
                Ok(output
                    .rows
                    .into_iter()
                    .map(|row| {
                        let cells = row.into_iter().map(FilterValue::from);
                        columns.iter().cloned().zip(cells).collect()
                    })
                    .collect())
            })
            .await
        })
    }

    fn in_transaction(&self) -> bool {
        self.transaction.is_some()
    }

    /// Run a closure in a transaction, committed if it returns `Ok`.
    ///
    /// Use the engine passed to the closure: writing through an engine
    /// outside the transaction waits for the transaction itself and times
    /// out.
    ///
    /// After a write fails, the transaction only rolls back, even if the
    /// closure handles the error. A nested call joins the open transaction.
    fn transaction<'a, R, Fut, F>(&'a self, f: F) -> BoxFuture<'a, QueryResult<R>>
    where
        F: FnOnce(Self) -> Fut + Send + 'a,
        Fut: Future<Output = QueryResult<R>> + Send + 'a,
        R: Send + 'a,
        Self: Clone,
    {
        Box::pin(async move {
            if let Some(transaction) = &self.transaction {
                // Without savepoints, a failed inner transaction can only be
                // undone by undoing the outer one.
                let abort = AbortOnDrop(Some(transaction.clone()));
                transaction.nested.fetch_add(1, SeqCst);
                let result = f(self.clone()).await?;
                transaction.nested.fetch_sub(1, SeqCst);
                abort.completed();
                return Ok(result);
            }

            let transaction = Arc::new(Transaction {
                writer: Arc::new(Mutex::new(Some(self.begin().await?))),
                aborted: AtomicBool::new(false),
                nested: AtomicUsize::new(0),
                closed: AtomicBool::new(false),
            });
            let _close = CloseOnDrop(transaction.clone());
            let result = f(Self {
                shared: self.shared.clone(),
                transaction: Some(transaction.clone()),
            })
            .await;

            let mut locked = transaction.lock().await;
            let aborted = transaction.aborted.load(SeqCst) || transaction.nested.load(SeqCst) > 0;
            let commit = result.is_ok() && !aborted;
            let finished = match locked.take() {
                None => Err(RedbError::TransactionClosed),
                Some(writer) => spawn_blocking(move || {
                    if commit {
                        writer.inner.commit()?;
                    } else {
                        writer.inner.abort()?;
                    }
                    Ok(())
                })
                .await
                .unwrap_or_else(|e| Err(e.into())),
            };
            match (result, finished) {
                (Err(e), finished) => {
                    if let Err(rollback) = finished {
                        warn!(error = %rollback, "transaction rollback failed");
                    }
                    Err(e)
                }
                (Ok(_), Err(e)) => Err(e.into()),
                (Ok(_), Ok(())) if aborted => Err(RedbError::TransactionAborted.into()),
                (Ok(value), Ok(())) => Ok(value),
            }
        })
    }
}
