//! # prax-migrate
//!
//! Migration engine for the Prax ORM.
//!
//! This crate provides functionality for:
//! - Schema diffing between Prax schema definitions and database state
//! - SQL migration generation for PostgreSQL, MySQL, SQLite, MSSQL, and DuckDB
//! - CQL migration generation for ScyllaDB (via MigrationDialect trait)
//! - Migration file management on the filesystem
//! - **Event sourcing** for complete migration audit trails
//! - Migration history tracking with immutable event log
//! - Safe, transactional migration application and rollback
//! - **Resolution system** for handling migration conflicts and checksums
//!
//! ## Architecture
//!
//! The migration engine compares your Prax schema definition with the current
//! database state and generates SQL scripts to bring the database up to date.
//! It tracks applied migrations using event sourcing in a `_prax_migrations` table.
//!
//! ```text
//! ┌──────────────┐     ┌────────────────┐     ┌─────────────┐
//! │ Prax Schema  │────▶│ Schema Differ  │────▶│ SQL Gen     │
//! └──────────────┘     └────────────────┘     └─────────────┘
//!                              │                     │
//!                              ▼                     ▼
//!                      ┌────────────────┐     ┌─────────────┐
//!                      │ Migration Plan │────▶│ Apply SQL   │
//!                      └────────────────┘     └─────────────┘
//!                                                    │
//!                                                    ▼
//!                                            ┌─────────────┐
//!                                            │ Event Store │
//!                                            │  (append)   │
//!                                            └─────────────┘
//!                                                    │
//!                                                    ▼
//!                                            ┌─────────────┐
//!                                            │   Rebuild   │
//!                                            │    State    │
//!                                            └─────────────┘
//! ```
//!
//! ## Event Sourcing
//!
//! All migration operations are recorded as immutable events in an append-only log:
//!
//! - **Applied**: Migration successfully applied
//! - **RolledBack**: Migration rolled back with reason
//! - **Failed**: Migration attempt failed with error details
//! - **Resolved**: Conflict or checksum issue resolved
//!
//! Current state is derived by replaying all events. This provides:
//! - Complete audit trail of all operations
//! - Ability to reconstruct state at any point in time
//! - Support for conflict resolution and migration editing
//! - Failed attempts recorded without affecting migration state
//!
//! ## Example
//!
//! ```rust,ignore
//! use prax_migrate::{InMemoryEventStore, MigrationConfig, MigrationEngine};
//!
//! async fn run_migrations() -> Result<(), Box<dyn std::error::Error>> {
//!     // Parse your schema
//!     let schema = prax_schema::parse_schema(r#"
//!         model User {
//!             id      Int @id @auto
//!             email   String @unique
//!             name    String?
//!         }
//!     "#)?;
//!
//!     // Configure migrations
//!     let config = MigrationConfig::new()
//!         .migrations_dir("./migrations");
//!
//!     // Create engine with your history repository and an event store
//!     let history = /* your history implementation */;
//!     let event_store = InMemoryEventStore::new();
//!     let engine = MigrationEngine::new(config, history, event_store);
//!
//!     // Initialize (creates migrations table)
//!     engine.initialize().await?;
//!
//!     // Plan migrations
//!     let plan = engine.plan(&schema).await?;
//!     println!("Plan: {}", plan.summary());
//!
//!     // Apply migrations
//!     let result = engine.migrate().await?;
//!     println!("Applied {} migrations in {}ms",
//!         result.applied_count, result.duration_ms);
//!
//!     Ok(())
//! }
//! ```
//!
//! ## Migration Files
//!
//! Migrations are stored as directories with `up.sql` and `down.sql` files:
//!
//! ```text
//! migrations/
//! ├── 20231215120000_create_users/
//! │   ├── up.sql
//! │   └── down.sql
//! ├── 20231216090000_add_posts/
//! │   ├── up.sql
//! │   └── down.sql
//! └── resolutions.toml        # Migration resolutions
//! ```
//!
//! ## Resolution System
//!
//! The resolution system handles common migration issues:
//!
//! - **Checksum Mismatches**: When a migration is modified after being applied
//! - **Skipped Migrations**: Intentionally skip migrations (e.g., legacy tables)
//! - **Baseline Migrations**: Mark migrations as applied without running them
//! - **Renamed Migrations**: Map a migration directory's id to the id the
//!   history recorded it under
//! - **Conflict Resolution**: Handle conflicts between migrations
//!
//! ```rust,ignore
//! use prax_migrate::{Resolution, ResolutionConfig};
//!
//! let mut resolutions = ResolutionConfig::new();
//!
//! // Accept a checksum change
//! resolutions.add(Resolution::accept_checksum(
//!     "20240101_create_users",
//!     "old_checksum",
//!     "new_checksum",
//!     "Fixed column type",
//! ))?;
//!
//! // Skip a migration
//! resolutions.add(Resolution::skip(
//!     "20240102_legacy_table",
//!     "Already exists in production",
//! ))?;
//!
//! // Mark as baseline (applied without running)
//! resolutions.add(Resolution::baseline(
//!     "20240103_initial",
//!     "Database was imported from backup",
//! ))?;
//!
//! // Save to file
//! resolutions.save("migrations/resolutions.toml").await?;
//! ```

pub mod adopt;
pub mod bootstrap;
pub mod canonical;
pub mod checks;
mod column_types;
pub mod comments;
pub mod cql;
pub mod dialect;
pub mod diff;
pub mod engine;
pub mod error;
pub mod event;
pub mod event_store;
pub mod executor;
pub mod expr;
pub mod file;
pub mod history;
pub mod introspect;
#[cfg(feature = "postgres")]
pub mod postgres;
pub mod procedure;
pub mod resolution;
pub mod retry;
pub mod shadow;
pub mod sql;
pub mod state;
pub mod step;
pub mod timescale;
mod txscan;

// Re-exports
pub use adopt::AdoptionConfig;
pub use bootstrap::{Bootstrap, TrackingTableShape, backup_table as v1_backup_table};
pub use canonical::{
    CanonicalForms, CanonicalKind, CanonicalRequest, TableChange, canonical_comparison_needed,
    canonical_requests, table_changes,
};
pub use column_types::{
    MARIADB_JSON, record_column_dependent, record_column_type, record_foreign_key_index,
    record_implicit_default, record_server_version, record_unordered_indexes,
};
pub use cql::{
    ClusteringKey, ClusteringOrder, CompactionStrategy, CqlDialect, CqlFieldAlterDiff,
    CqlFieldDiff, CqlIndexDiff, CqlIndexType, CqlMigrationGenerator, CqlSchemaDiff,
    CqlTableAlterDiff, CqlTableDiff, KeyspaceConfig, MaterializedViewDiff, MigrationCql,
    ReplicationStrategy, UdtAlterDiff, UdtDiff, UdtField,
};
pub use dialect::{MigrationDialect, SqlBackend, SqlDialect};
pub use diff::{
    Deferrability, EnumAlterDiff, EnumDiff, ExtensionDiff, FieldAlterDiff, FieldDiff,
    ForeignKeyDiff, ForeignKeyRename, IndexChange, IndexDiff, ModelAlterDiff, ModelDiff,
    PrimaryKeyChange, PrimaryKeyDiff, SchemaDiff, SchemaDiffer, UniqueConstraint, ViewDefinition,
    ViewDependency, ViewDiff, ViewReach, check_sqlite_column_drops, extensions_created_by,
    foreign_keys_of, identifier_length_problems, index_name_conflicts, lost_index_order_warnings,
    name_conflicts, namespace_conflicts, relation_reference_problems, sequence_name_warnings,
    view_index_declaration,
};
pub use engine::{
    DevResult, MigrationConfig, MigrationEngine, MigrationPlan, MigrationResult, MigrationStatus,
    ModifiedMigration, PartlyApplied, RollbackResult,
};
pub use error::{MigrateResult, MigrationError, is_session_ended_sqlstate, is_transient_sqlstate};
pub use event::{EventData, EventType, MigrationEvent};
pub use event_store::{InMemoryEventStore, MigrationEventStore};
pub use executor::MigrationExecutor;
pub use expr::mentions;
pub use file::{MigrationFile, MigrationFileManager, normalize_migration_id};
pub use history::{MigrationHistoryRepository, MigrationLock, MigrationRecord};
pub use introspect::{
    ColumnInfo, ConstraintInfo, EnumInfo, IndexInfo, IntrospectionConfig, IntrospectionResult,
    Introspector, SchemaBuilder, SkippedTable, TableInfo,
};
pub use procedure::{
    // MongoDB Atlas Triggers
    AtlasOperation,
    AtlasTrigger,
    AtlasTriggerType,
    AuthOperation,
    // Procedure types
    ChangeType,
    // Event Scheduler types (MySQL)
    EventAlterDiff,
    EventDiff,
    EventInterval,
    EventSchedule,
    IntervalUnit,
    // SQL Agent types (MSSQL)
    JobSchedule,
    JobStep,
    NotifyLevel,
    OnCompletion,
    ParallelSafety,
    ParameterMode,
    ProcedureAlterDiff,
    ProcedureChange,
    ProcedureDefinition,
    ProcedureDiff,
    ProcedureDiffer,
    ProcedureHistoryEntry,
    ProcedureLanguage,
    ProcedureParameter,
    ProcedureSqlGenerator,
    ProcedureStore,
    ReturnColumn,
    ScheduleFrequency,
    ScheduledEvent,
    SqlAgentJob,
    StepAction,
    StepType,
    // Trigger types
    TriggerAlterDiff,
    TriggerDefinition,
    TriggerEvent,
    TriggerLevel,
    TriggerTiming,
    Volatility,
    Weekday,
};
pub use resolution::{
    ConflictStrategy, Resolution, ResolutionAction, ResolutionBuilder, ResolutionConfig,
    ResolutionCounts, ResolutionWarning,
};
pub use retry::{
    LOCK_RETRIES_ENV, LOCK_TIMEOUT_ENV, LockRetryPolicy, MAX_LOCK_TIMEOUT_MS,
    is_retryable_sql_state, is_valid_lock_timeout_ms,
};
pub use shadow::{
    CheckDrift, FieldDrift, IndexDrift, SchemaDrift, ShadowConfig, ShadowDatabase,
    ShadowDatabaseManager, ShadowDiffResult, ShadowState, detect_drift,
};
pub use sql::{
    DuckDbSqlGenerator, MigrationSql, MssqlGenerator, MySqlGenerator, PostgresSqlGenerator,
    SqliteGenerator, mssql_key_column_warnings,
};
pub use state::MigrationState;
pub use step::{LegacyObject, MigrationStep};
pub use timescale::{
    AggregateSetChange, CatalogRows, TimescaleCatalog, TimescaleChange, TimescaleChangeKind,
    TimescaleDiff,
};
// Note: state::MigrationStatus not re-exported to avoid conflict with engine::MigrationStatus
// Access via prax_migrate::state::MigrationStatus if needed for event sourcing state projection
