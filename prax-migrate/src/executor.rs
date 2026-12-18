//! The [`MigrationExecutor`] trait: how a [`MigrationEngine`] runs steps.
//!
//! [`MigrationEngine`]: crate::engine::MigrationEngine

use async_trait::async_trait;

use crate::error::MigrateResult;
use crate::file::MigrationFile;
use crate::step::MigrationStep;

/// Runs migration steps against a database.
///
/// The engine calls [`apply_step`](Self::apply_step) once per step that has
/// not completed yet, in order, and records the migration as applied after
/// the last one succeeds.
#[async_trait]
pub trait MigrationExecutor: Send + Sync {
    /// Apply step `index` of `migration` and record its
    /// [`StepApplied`](crate::event::EventType::StepApplied) event.
    ///
    /// For a transactional step the step and its event commit or roll back
    /// together. A non-transactional step runs first and its event is
    /// appended afterwards, so a crash between the two re-runs the step on
    /// the next deploy: such steps must be idempotent.
    ///
    /// Returns the step's duration in milliseconds.
    async fn apply_step(
        &self,
        migration: &MigrationFile,
        index: usize,
        step: &MigrationStep,
    ) -> MigrateResult<i64>;
}
