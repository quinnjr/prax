//! Migration resolution system.
//!
//! This module provides mechanisms to handle migration conflicts and issues:
//! - Checksum mismatches (when migrations are modified after being applied)
//! - Conflict resolution (when multiple migrations conflict)
//! - Baseline migrations (mark existing schema as a baseline)
//! - Renamed migrations (a migration directory whose id differs from the id
//!   the history recorded it under)
//! - Skipped migrations (intentionally skip certain migrations)
//! - Removed migrations (applied migrations whose directories were deleted
//!   on purpose, e.g. squashed into a baseline)
//!
//! # Example
//!
//! ```rust,ignore
//! use prax_migrate::resolution::{ResolutionConfig, Resolution, ResolutionAction};
//!
//! let mut resolutions = ResolutionConfig::new();
//!
//! // Accept a modified migration's new checksum
//! resolutions.add(Resolution::accept_checksum(
//!     "20240101_create_users",
//!     "old_checksum",
//!     "new_checksum",
//!     "Fixed typo in column name"
//! ))?;
//!
//! // Skip a migration entirely
//! resolutions.add(Resolution::skip(
//!     "20240102_add_legacy_table",
//!     "Table already exists from legacy system"
//! ))?;
//!
//! // Mark a migration as baseline (applied without running)
//! resolutions.add(Resolution::baseline(
//!     "20240103_initial_schema",
//!     "Schema was imported from existing database"
//! ))?;
//!
//! // Save resolutions to file
//! resolutions.save("migrations/resolutions.toml").await?;
//! ```

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::error::{MigrateResult, MigrationError};

/// The conflict when the `Rename` resolution keyed `rename_key` maps
/// directory `file_id` and another resolution is keyed by `file_id`.
fn rename_overlap(rename_key: &str, file_id: &str) -> String {
    format!(
        "the Rename resolution for '{rename_key}' maps migration directory '{file_id}' to it, \
         and another resolution is keyed by '{file_id}': both name the same migration. A \
         migration has one resolution: keep one of them"
    )
}

/// Configuration for managing migration resolutions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResolutionConfig {
    /// Map of migration ID to resolution.
    #[serde(default)]
    pub resolutions: HashMap<String, Resolution>,
    /// When the config was last modified.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_modified: Option<OffsetDateTime>,
    /// Path to the resolution file.
    #[serde(skip)]
    pub file_path: Option<PathBuf>,
}

impl ResolutionConfig {
    /// Create a new empty resolution config.
    pub fn new() -> Self {
        Self::default()
    }

    /// Load resolutions from a file.
    pub async fn load(path: impl AsRef<Path>) -> MigrateResult<Self> {
        let path = path.as_ref();

        if !path.exists() {
            return Ok(Self {
                file_path: Some(path.to_path_buf()),
                ..Default::default()
            });
        }

        let content = tokio::fs::read_to_string(path).await.map_err(|e| {
            MigrationError::ResolutionFile(format!("Failed to read resolution file: {}", e))
        })?;

        let mut config: Self = toml::from_str(&content).map_err(|e| {
            MigrationError::ResolutionFile(format!("Failed to parse resolution file: {}", e))
        })?;

        // Entries are keyed by migration id: an entry whose `migration_id`
        // differs from its key would give one migration two resolutions.
        for (key, resolution) in &config.resolutions {
            if *key != resolution.migration_id {
                return Err(MigrationError::ResolutionFile(format!(
                    "entry '{key}' in {} resolves migration '{}'; each entry must be keyed \
                     by its migration_id, and a migration has one resolution",
                    path.display(),
                    resolution.migration_id
                )));
            }
        }
        // The cross-entry conflicts `add` refuses (a resolution keyed by a
        // Rename's source, two Renames from one directory) are refused
        // here too, so a loaded config never holds them.
        config.check_consistency().map_err(|e| match e {
            MigrationError::ResolutionConflict(message) => {
                MigrationError::ResolutionConflict(format!("{}: {message}", path.display()))
            }
            other => other,
        })?;
        config.file_path = Some(path.to_path_buf());
        Ok(config)
    }

    /// Save resolutions to file.
    ///
    /// Refuses, writing nothing, a config that fails
    /// [`check_consistency`](Self::check_consistency).
    pub async fn save(&self, path: impl AsRef<Path>) -> MigrateResult<()> {
        self.check_consistency()?;
        let path = path.as_ref();

        // Ensure parent directory exists
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                MigrationError::ResolutionFile(format!("Failed to create directory: {}", e))
            })?;
        }

        let mut config = self.clone();
        config.last_modified = Some(OffsetDateTime::now_utc());

        let content = toml::to_string_pretty(&config).map_err(|e| {
            MigrationError::ResolutionFile(format!("Failed to serialize resolutions: {}", e))
        })?;

        // Add header comment
        let content = format!(
            "# Prax Migration Resolutions\n\
             # This file tracks intentional changes to migrations\n\
             # Do not edit manually unless you know what you're doing\n\n\
             {}",
            content
        );

        tokio::fs::write(path, content).await.map_err(|e| {
            MigrationError::ResolutionFile(format!("Failed to write resolution file: {}", e))
        })?;

        Ok(())
    }

    /// Add a resolution, keyed by its `migration_id`.
    ///
    /// A migration has at most one resolution, and nothing is replaced
    /// silently:
    ///
    /// - adding an identical resolution (the same action and the same
    ///   `expires_at` for the same migration; `reason`, `created_by`,
    ///   `created_at` and metadata are not compared) is a no-op that leaves
    ///   the existing entry unchanged;
    /// - any other resolution for a migration that already has one, of the
    ///   same kind or not (a `Rename` with another `from_id`, an
    ///   `AcceptChecksum` with another checksum pair, another expiry), is
    ///   refused with
    ///   [`MigrationError::ResolutionConflict`];
    /// - so is a resolution that names, by its directory id, a migration a
    ///   `Rename` already covers: a `Rename` whose `from_id` is another
    ///   entry's key, or an entry keyed by an existing `Rename`'s `from_id`
    ///   (unless both are `Rename`s: a rename chain, `b` recorded as `a`
    ///   and `a` recorded as `z`, renames two directories);
    /// - and so is a second `Rename` from a directory id another `Rename`
    ///   already maps.
    ///
    /// [`load`](Self::load) refuses the same conflicts in a file.
    ///
    /// [`remove`](Self::remove) the existing entry first to change it.
    pub fn add(&mut self, resolution: Resolution) -> MigrateResult<()> {
        if let Some(existing) = self.resolutions.get(&resolution.migration_id) {
            if existing.action == resolution.action && existing.expires_at == resolution.expires_at
            {
                return Ok(());
            }
            return Err(MigrationError::ResolutionConflict(format!(
                "migration '{}' already has a resolution ({:?}, expires {:?}); refusing to \
                 replace it with {:?} (expires {:?}). A migration has one resolution: remove \
                 the existing one first",
                resolution.migration_id,
                existing.action,
                existing.expires_at,
                resolution.action,
                resolution.expires_at
            )));
        }
        if let Some(message) = self.overlap_with(&resolution) {
            return Err(MigrationError::ResolutionConflict(message));
        }
        self.resolutions
            .insert(resolution.migration_id.clone(), resolution);
        Ok(())
    }

    /// Why `resolution` and an entry under another key conflict, if they
    /// do. A `Rename` is keyed by the recorded id, so another entry keyed by
    /// its `from_id` (the directory's id) resolves the same migration; and
    /// two `Rename`s from one directory id would leave
    /// [`get_renamed`](Self::get_renamed) to pick one arbitrarily.
    fn overlap_with(&self, resolution: &Resolution) -> Option<String> {
        if let ResolutionAction::Rename { from_id } = &resolution.action
            && let Some(other) = self.resolutions.values().find(|r| {
                r.migration_id != resolution.migration_id
                    && matches!(&r.action, ResolutionAction::Rename { from_id: f } if f == from_id)
            })
        {
            return Some(format!(
                "the Rename resolutions for '{}' and '{}' both map migration directory \
                 '{from_id}': a directory is recorded under one id, so keep one of them",
                other.migration_id, resolution.migration_id
            ));
        }
        // A `Rename` keyed by X names the directory it renames (recorded as
        // X), not directory X; so a `Rename` keyed by another `Rename`'s
        // `from_id` is a rename chain (`b` recorded as `a`, `a` recorded as
        // `z`) over two directories, not an overlap.
        let is_rename = |r: &Resolution| matches!(r.action, ResolutionAction::Rename { .. });
        if let ResolutionAction::Rename { from_id } = &resolution.action
            && *from_id != resolution.migration_id
            && self
                .resolutions
                .get(from_id)
                .is_some_and(|keyed| !is_rename(keyed))
        {
            return Some(rename_overlap(&resolution.migration_id, from_id));
        }
        if is_rename(resolution) {
            return None;
        }
        self.resolutions
            .values()
            .find_map(|existing| match &existing.action {
                ResolutionAction::Rename { from_id }
                    if *from_id == resolution.migration_id
                        && existing.migration_id != resolution.migration_id =>
                {
                    Some(rename_overlap(&existing.migration_id, from_id))
                }
                _ => None,
            })
    }

    /// Remove a resolution.
    pub fn remove(&mut self, migration_id: &str) -> Option<Resolution> {
        self.resolutions.remove(migration_id)
    }

    /// Get a resolution for a migration.
    pub fn get(&self, migration_id: &str) -> Option<&Resolution> {
        self.resolutions.get(migration_id)
    }

    /// Check if a migration has a resolution.
    pub fn has_resolution(&self, migration_id: &str) -> bool {
        self.resolutions.contains_key(migration_id)
    }

    /// Get all resolutions of a specific type.
    pub fn by_action(&self, action: ResolutionAction) -> Vec<&Resolution> {
        self.resolutions
            .values()
            .filter(|r| std::mem::discriminant(&r.action) == std::mem::discriminant(&action))
            .collect()
    }

    /// Get all skipped migrations.
    pub fn skipped(&self) -> Vec<&str> {
        self.resolutions
            .values()
            .filter_map(|r| {
                if matches!(r.action, ResolutionAction::Skip) {
                    Some(r.migration_id.as_str())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Get all baseline migrations.
    pub fn baselines(&self) -> Vec<&str> {
        self.resolutions
            .values()
            .filter_map(|r| {
                if matches!(r.action, ResolutionAction::Baseline) {
                    Some(r.migration_id.as_str())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Check if a migration should be skipped.
    ///
    /// Expired resolutions are not honored and do not skip.
    pub fn should_skip(&self, migration_id: &str) -> bool {
        self.get(migration_id)
            .map(|r| !r.is_expired() && matches!(r.action, ResolutionAction::Skip))
            .unwrap_or(false)
    }

    /// Check if a migration is a baseline.
    ///
    /// Expired resolutions are not honored and do not baseline.
    pub fn is_baseline(&self, migration_id: &str) -> bool {
        self.get(migration_id)
            .map(|r| !r.is_expired() && matches!(r.action, ResolutionAction::Baseline))
            .unwrap_or(false)
    }

    /// Check if an applied migration's directory was removed on purpose
    /// (a [`ResolutionAction::Removed`] entry), so its absence on disk is
    /// not reported.
    ///
    /// Expired resolutions are not honored.
    pub fn is_removed(&self, migration_id: &str) -> bool {
        self.get(migration_id)
            .map(|r| !r.is_expired() && matches!(r.action, ResolutionAction::Removed))
            .unwrap_or(false)
    }

    /// Check if a migration is force-applied.
    ///
    /// Expired resolutions are not honored and do not force apply.
    pub fn is_force_applied(&self, migration_id: &str) -> bool {
        self.get(migration_id)
            .map(|r| !r.is_expired() && matches!(r.action, ResolutionAction::ForceApply))
            .unwrap_or(false)
    }

    /// Check if a checksum mismatch is accepted.
    ///
    /// Expired resolutions are not honored and do not accept.
    pub fn accepts_checksum(
        &self,
        migration_id: &str,
        old_checksum: &str,
        new_checksum: &str,
    ) -> bool {
        self.get(migration_id)
            .map(|r| {
                if r.is_expired() {
                    return false;
                }
                if let ResolutionAction::AcceptChecksum {
                    from_checksum,
                    to_checksum,
                } = &r.action
                {
                    from_checksum == old_checksum && to_checksum == new_checksum
                } else {
                    false
                }
            })
            .unwrap_or(false)
    }

    /// The id the history records the migration whose directory has id
    /// `file_id` under, if a `Rename` resolution maps it (the resolution's
    /// `migration_id`; see [`Resolution::rename`]).
    pub fn get_renamed(&self, file_id: &str) -> Option<&str> {
        self.resolutions.values().find_map(|r| {
            if let ResolutionAction::Rename { from_id } = &r.action
                && from_id == file_id
            {
                return Some(r.migration_id.as_str());
            }
            None
        })
    }

    /// Validate all resolutions.
    ///
    /// [`add`](Self::add) and [`load`](Self::load) already refuse two
    /// `Rename`s from one directory id, so `DuplicateRename` only shows up
    /// when the public `resolutions` map was edited directly. `Expired`
    /// depends on the time it is checked, so it stays a warning: expired
    /// resolutions are loaded and then ignored.
    pub fn validate(&self) -> MigrateResult<Vec<ResolutionWarning>> {
        let mut warnings = Vec::new();

        for (id, resolution) in &self.resolutions {
            // Check for duplicate rename targets
            if let ResolutionAction::Rename { from_id } = &resolution.action {
                let count = self
                    .resolutions
                    .values()
                    .filter(|r| {
                        if let ResolutionAction::Rename { from_id: other } = &r.action {
                            other == from_id
                        } else {
                            false
                        }
                    })
                    .count();

                if count > 1 {
                    warnings.push(ResolutionWarning::DuplicateRename {
                        migration_id: id.clone(),
                        from_id: from_id.clone(),
                    });
                }
            }

            // Check for expired resolutions
            if let Some(expires_at) = resolution.expires_at
                && expires_at < OffsetDateTime::now_utc()
            {
                warnings.push(ResolutionWarning::Expired {
                    migration_id: id.clone(),
                    expired_at: expires_at,
                });
            }
        }

        Ok(warnings)
    }

    /// Merge another config into this one: each of its resolutions is
    /// [`add`](Self::add)ed, with the same checks. All or nothing: on a
    /// conflict this config is left unchanged.
    ///
    /// Entries are re-keyed by their `migration_id` (the keys of `other`'s
    /// map are ignored), so an entry `other` holds under a mis-matched key
    /// is normalised rather than copied under that key.
    pub fn merge(&mut self, other: ResolutionConfig) -> MigrateResult<()> {
        let mut merged = self.clone();
        let mut incoming: Vec<Resolution> = other.resolutions.into_values().collect();
        incoming.sort_by(|a, b| a.migration_id.cmp(&b.migration_id));
        for resolution in incoming {
            merged.add(resolution)?;
        }
        self.resolutions = merged.resolutions;
        Ok(())
    }

    /// Check the rules [`add`](Self::add) enforces across the whole config:
    /// every entry is keyed by its `migration_id`, no resolution is keyed
    /// by a directory id a `Rename` maps, and no two `Rename`s map the same
    /// directory. For a config built without `add` (the public
    /// `resolutions` map edited directly); [`load`](Self::load) and the
    /// migration engine run it. Fails with
    /// [`MigrationError::ResolutionConflict`].
    pub fn check_consistency(&self) -> MigrateResult<()> {
        let mut keys: Vec<&String> = self.resolutions.keys().collect();
        keys.sort();
        for key in keys {
            let resolution = &self.resolutions[key];
            if *key != resolution.migration_id {
                return Err(MigrationError::ResolutionConflict(format!(
                    "the resolution keyed '{key}' resolves migration '{}'; each entry must be \
                     keyed by its migration_id, and a migration has one resolution",
                    resolution.migration_id
                )));
            }
            if let Some(message) = self.overlap_with(resolution) {
                return Err(MigrationError::ResolutionConflict(message));
            }
        }
        Ok(())
    }

    /// Count resolutions by type.
    pub fn count_by_type(&self) -> ResolutionCounts {
        let mut counts = ResolutionCounts::default();

        for resolution in self.resolutions.values() {
            match &resolution.action {
                ResolutionAction::AcceptChecksum { .. } => counts.checksum_accepted += 1,
                ResolutionAction::Skip => counts.skipped += 1,
                ResolutionAction::Baseline => counts.baseline += 1,
                ResolutionAction::Rename { .. } => counts.renamed += 1,
                ResolutionAction::ResolveConflict { .. } => counts.conflicts_resolved += 1,
                ResolutionAction::ForceApply => counts.force_applied += 1,
                ResolutionAction::Removed => counts.removed += 1,
            }
        }

        counts
    }
}

/// A single migration resolution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Resolution {
    /// The migration ID this resolution applies to.
    pub migration_id: String,
    /// The action to take.
    pub action: ResolutionAction,
    /// Human-readable reason for this resolution.
    pub reason: String,
    /// When this resolution was created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Who created this resolution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    /// When this resolution expires (optional).
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at: Option<OffsetDateTime>,
    /// Additional metadata.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, String>,
}

impl Resolution {
    /// Create a resolution to accept a checksum change.
    pub fn accept_checksum(
        migration_id: impl Into<String>,
        from_checksum: impl Into<String>,
        to_checksum: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            migration_id: migration_id.into(),
            action: ResolutionAction::AcceptChecksum {
                from_checksum: from_checksum.into(),
                to_checksum: to_checksum.into(),
            },
            reason: reason.into(),
            created_at: OffsetDateTime::now_utc(),
            created_by: None,
            expires_at: None,
            metadata: HashMap::new(),
        }
    }

    /// Create a resolution to skip a migration.
    pub fn skip(migration_id: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            migration_id: migration_id.into(),
            action: ResolutionAction::Skip,
            reason: reason.into(),
            created_at: OffsetDateTime::now_utc(),
            created_by: None,
            expires_at: None,
            metadata: HashMap::new(),
        }
    }

    /// Create a resolution to mark a migration as baseline.
    pub fn baseline(migration_id: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            migration_id: migration_id.into(),
            action: ResolutionAction::Baseline,
            reason: reason.into(),
            created_at: OffsetDateTime::now_utc(),
            created_by: None,
            expires_at: None,
            metadata: HashMap::new(),
        }
    }

    /// Create a `Rename` resolution: the migration whose directory has id
    /// `file_id` is recorded in the history as `recorded_id`.
    ///
    /// The resolution's `migration_id` is `recorded_id` (the id the event
    /// log uses: deploy records it under that id and looks it up there) and
    /// its `from_id` is `file_id` (the id in the directory name on disk).
    /// Use it when a migration directory was renumbered after it was
    /// applied: `recorded_id` is the id it was applied under, `file_id` the
    /// directory's new id.
    pub fn rename(
        recorded_id: impl Into<String>,
        file_id: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            migration_id: recorded_id.into(),
            action: ResolutionAction::Rename {
                from_id: file_id.into(),
            },
            reason: reason.into(),
            created_at: OffsetDateTime::now_utc(),
            created_by: None,
            expires_at: None,
            metadata: HashMap::new(),
        }
    }

    /// Create a resolution to resolve a conflict.
    pub fn resolve_conflict(
        migration_id: impl Into<String>,
        conflicting_ids: Vec<String>,
        strategy: ConflictStrategy,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            migration_id: migration_id.into(),
            action: ResolutionAction::ResolveConflict {
                conflicting_ids,
                strategy,
            },
            reason: reason.into(),
            created_at: OffsetDateTime::now_utc(),
            created_by: None,
            expires_at: None,
            metadata: HashMap::new(),
        }
    }

    /// Create a resolution to force apply a migration.
    ///
    /// While unexpired, an applied migration whose file changed is run
    /// again (every step, from step 0) instead of failing with a checksum
    /// mismatch. If that re-run fails part-way, the next deploy resumes it
    /// after the steps the re-run completed (its `StepApplied` events since
    /// the migration's last `Applied` event); like any resume, it is
    /// refused if one of those steps changed since. Once the re-run
    /// succeeds, the new checksum is recorded and the migration is not
    /// re-run again.
    pub fn force_apply(migration_id: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            migration_id: migration_id.into(),
            action: ResolutionAction::ForceApply,
            reason: reason.into(),
            created_at: OffsetDateTime::now_utc(),
            created_by: None,
            expires_at: None,
            metadata: HashMap::new(),
        }
    }

    /// Create a resolution acknowledging that applied migration
    /// `migration_id` has no directory any more on purpose: it was squashed
    /// into another migration (a baseline), or deleted once every database
    /// had applied it. Status no longer reports it as missing, and deploy no
    /// longer warns about it; it cannot be rolled back.
    pub fn removed(migration_id: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            migration_id: migration_id.into(),
            action: ResolutionAction::Removed,
            reason: reason.into(),
            created_at: OffsetDateTime::now_utc(),
            created_by: None,
            expires_at: None,
            metadata: HashMap::new(),
        }
    }

    /// Set who created this resolution.
    pub fn with_author(mut self, author: impl Into<String>) -> Self {
        self.created_by = Some(author.into());
        self
    }

    /// Set when this resolution expires.
    pub fn with_expiration(mut self, expires_at: OffsetDateTime) -> Self {
        self.expires_at = Some(expires_at);
        self
    }

    /// Add metadata to the resolution.
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Check if this resolution has expired.
    pub fn is_expired(&self) -> bool {
        self.expires_at
            .map(|e| e < OffsetDateTime::now_utc())
            .unwrap_or(false)
    }
}

/// The action to take for a resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResolutionAction {
    /// Accept a checksum change (migration was intentionally modified).
    AcceptChecksum {
        /// The old checksum.
        from_checksum: String,
        /// The new checksum.
        to_checksum: String,
    },
    /// Skip this migration entirely.
    Skip,
    /// Mark this migration as a baseline (applied without running).
    Baseline,
    /// The migration whose directory has id `from_id` is recorded in the
    /// history under the resolution's `migration_id` (see
    /// [`Resolution::rename`]).
    Rename {
        /// The id of the migration's directory on disk.
        from_id: String,
    },
    /// Resolve a conflict between migrations.
    ResolveConflict {
        /// The conflicting migration IDs.
        conflicting_ids: Vec<String>,
        /// The strategy to resolve the conflict.
        strategy: ConflictStrategy,
    },
    /// Force apply this migration even if it would normally be blocked.
    ///
    /// While unexpired, an applied migration whose file changed is run
    /// again (every step, from step 0) instead of failing with a checksum
    /// mismatch. If that re-run fails part-way, the next deploy resumes it
    /// after the steps the re-run completed (its `StepApplied` events since
    /// the migration's last `Applied` event); like any resume, it is
    /// refused if one of those steps changed since. Once the re-run
    /// succeeds, the new checksum is recorded and the migration is not
    /// re-run again.
    ForceApply,
    /// The applied migration's directory was removed on purpose (squashed
    /// into a baseline, or deleted once every database applied it): its
    /// absence is not reported by status or deploy. Written as
    /// `action = { type = "removed" }` in `resolutions.toml`.
    Removed,
}

/// Strategy for resolving migration conflicts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictStrategy {
    /// Keep this migration, skip the conflicting ones.
    KeepThis,
    /// Merge the conflicting migrations into this one.
    Merge,
    /// Apply this migration first, then the conflicting ones.
    ApplyFirst,
    /// Apply this migration last, after the conflicting ones.
    ApplyLast,
}

/// Warning from resolution validation.
#[derive(Debug, Clone)]
pub enum ResolutionWarning {
    /// Several `Rename` resolutions map the same directory id (`from_id`).
    DuplicateRename {
        migration_id: String,
        from_id: String,
    },
    /// A resolution has expired.
    Expired {
        migration_id: String,
        expired_at: OffsetDateTime,
    },
}

impl std::fmt::Display for ResolutionWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateRename {
                migration_id,
                from_id,
            } => {
                write!(
                    f,
                    "Multiple Rename resolutions map directory id '{}' (found in '{}')",
                    from_id, migration_id
                )
            }
            Self::Expired {
                migration_id,
                expired_at,
            } => {
                write!(
                    f,
                    "Resolution for '{}' expired at {}",
                    migration_id, expired_at
                )
            }
        }
    }
}

/// Counts of resolutions by type.
#[derive(Debug, Clone, Default)]
pub struct ResolutionCounts {
    /// Number of accepted checksum changes.
    pub checksum_accepted: usize,
    /// Number of skipped migrations.
    pub skipped: usize,
    /// Number of baseline migrations.
    pub baseline: usize,
    /// Number of renamed migrations.
    pub renamed: usize,
    /// Number of resolved conflicts.
    pub conflicts_resolved: usize,
    /// Number of force-applied migrations.
    pub force_applied: usize,
    /// Number of migrations acknowledged as removed.
    pub removed: usize,
}

impl ResolutionCounts {
    /// Get total number of resolutions.
    pub fn total(&self) -> usize {
        self.checksum_accepted
            + self.skipped
            + self.baseline
            + self.renamed
            + self.conflicts_resolved
            + self.force_applied
            + self.removed
    }
}

/// Builder for creating resolutions interactively.
pub struct ResolutionBuilder {
    migration_id: String,
    action: Option<ResolutionAction>,
    reason: Option<String>,
    created_by: Option<String>,
    expires_at: Option<OffsetDateTime>,
    metadata: HashMap<String, String>,
}

impl ResolutionBuilder {
    /// Create a new resolution builder.
    pub fn new(migration_id: impl Into<String>) -> Self {
        Self {
            migration_id: migration_id.into(),
            action: None,
            reason: None,
            created_by: None,
            expires_at: None,
            metadata: HashMap::new(),
        }
    }

    /// Set the action to accept a checksum change.
    pub fn accept_checksum(mut self, from: impl Into<String>, to: impl Into<String>) -> Self {
        self.action = Some(ResolutionAction::AcceptChecksum {
            from_checksum: from.into(),
            to_checksum: to.into(),
        });
        self
    }

    /// Set the action to skip.
    pub fn skip(mut self) -> Self {
        self.action = Some(ResolutionAction::Skip);
        self
    }

    /// Set the action to baseline.
    pub fn baseline(mut self) -> Self {
        self.action = Some(ResolutionAction::Baseline);
        self
    }

    /// Set the action to `Rename`: the migration whose directory has id
    /// `file_id` is recorded under this builder's migration id (see
    /// [`Resolution::rename`]).
    pub fn rename_from(mut self, file_id: impl Into<String>) -> Self {
        self.action = Some(ResolutionAction::Rename {
            from_id: file_id.into(),
        });
        self
    }

    /// Set the action to resolve conflict.
    pub fn resolve_conflict(
        mut self,
        conflicting: Vec<String>,
        strategy: ConflictStrategy,
    ) -> Self {
        self.action = Some(ResolutionAction::ResolveConflict {
            conflicting_ids: conflicting,
            strategy,
        });
        self
    }

    /// Set the action to force apply.
    pub fn force_apply(mut self) -> Self {
        self.action = Some(ResolutionAction::ForceApply);
        self
    }

    /// Set the action to `Removed` (see [`Resolution::removed`]).
    pub fn removed(mut self) -> Self {
        self.action = Some(ResolutionAction::Removed);
        self
    }

    /// Set the reason.
    pub fn reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    /// Set the author.
    pub fn author(mut self, author: impl Into<String>) -> Self {
        self.created_by = Some(author.into());
        self
    }

    /// Set the expiration.
    pub fn expires(mut self, at: OffsetDateTime) -> Self {
        self.expires_at = Some(at);
        self
    }

    /// Add metadata.
    pub fn meta(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Build the resolution.
    pub fn build(self) -> MigrateResult<Resolution> {
        let action = self.action.ok_or_else(|| {
            MigrationError::ResolutionFile("Resolution action is required".to_string())
        })?;

        let reason = self.reason.ok_or_else(|| {
            MigrationError::ResolutionFile("Resolution reason is required".to_string())
        })?;

        Ok(Resolution {
            migration_id: self.migration_id,
            action,
            reason,
            created_at: OffsetDateTime::now_utc(),
            created_by: self.created_by,
            expires_at: self.expires_at,
            metadata: self.metadata,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolution_accept_checksum() {
        let resolution = Resolution::accept_checksum(
            "20240101_create_users",
            "abc123",
            "def456",
            "Fixed typo in column name",
        );

        assert_eq!(resolution.migration_id, "20240101_create_users");
        assert!(matches!(
            resolution.action,
            ResolutionAction::AcceptChecksum { .. }
        ));
    }

    #[test]
    fn test_resolution_skip() {
        let resolution = Resolution::skip(
            "20240102_add_legacy_table",
            "Already exists from legacy system",
        );

        assert_eq!(resolution.migration_id, "20240102_add_legacy_table");
        assert!(matches!(resolution.action, ResolutionAction::Skip));
    }

    #[test]
    fn test_resolution_baseline() {
        let resolution =
            Resolution::baseline("20240103_initial_schema", "Imported from existing database");

        assert!(matches!(resolution.action, ResolutionAction::Baseline));
    }

    #[test]
    fn test_resolution_rename() {
        let resolution = Resolution::rename(
            "20240104_recorded",
            "20240105_on_disk",
            "Renumbered the directory",
        );

        assert_eq!(resolution.migration_id, "20240104_recorded");
        if let ResolutionAction::Rename { from_id } = &resolution.action {
            assert_eq!(from_id, "20240105_on_disk");
        } else {
            panic!("Expected Rename action");
        }
    }

    #[test]
    fn test_resolution_config() {
        let mut config = ResolutionConfig::new();

        config
            .add(Resolution::skip("migration_1", "Skip reason"))
            .unwrap();
        config
            .add(Resolution::baseline("migration_2", "Baseline reason"))
            .unwrap();

        assert!(config.has_resolution("migration_1"));
        assert!(config.should_skip("migration_1"));
        assert!(config.is_baseline("migration_2"));
        assert!(!config.should_skip("migration_2"));
    }

    #[test]
    fn test_resolution_accepts_checksum() {
        let mut config = ResolutionConfig::new();

        config
            .add(Resolution::accept_checksum(
                "migration_1",
                "old_hash",
                "new_hash",
                "Fixed typo",
            ))
            .unwrap();

        assert!(config.accepts_checksum("migration_1", "old_hash", "new_hash"));
        assert!(!config.accepts_checksum("migration_1", "wrong", "new_hash"));
        assert!(!config.accepts_checksum("migration_2", "old_hash", "new_hash"));
    }

    #[test]
    fn test_resolution_skipped_list() {
        let mut config = ResolutionConfig::new();

        config.add(Resolution::skip("skip_1", "Reason 1")).unwrap();
        config.add(Resolution::skip("skip_2", "Reason 2")).unwrap();
        config
            .add(Resolution::baseline("baseline_1", "Reason 3"))
            .unwrap();

        let skipped = config.skipped();
        assert_eq!(skipped.len(), 2);
        assert!(skipped.contains(&"skip_1"));
        assert!(skipped.contains(&"skip_2"));
    }

    #[test]
    fn test_resolution_builder() {
        let resolution = ResolutionBuilder::new("migration_1")
            .skip()
            .reason("Testing")
            .author("Test User")
            .meta("ticket", "JIRA-123")
            .build()
            .unwrap();

        assert_eq!(resolution.migration_id, "migration_1");
        assert!(matches!(resolution.action, ResolutionAction::Skip));
        assert_eq!(resolution.reason, "Testing");
        assert_eq!(resolution.created_by, Some("Test User".to_string()));
        assert_eq!(
            resolution.metadata.get("ticket"),
            Some(&"JIRA-123".to_string())
        );
    }

    #[test]
    fn test_resolution_counts() {
        let mut config = ResolutionConfig::new();

        config.add(Resolution::skip("m1", "r")).unwrap();
        config.add(Resolution::skip("m2", "r")).unwrap();
        config.add(Resolution::baseline("m3", "r")).unwrap();
        config
            .add(Resolution::accept_checksum("m4", "a", "b", "r"))
            .unwrap();

        let counts = config.count_by_type();
        assert_eq!(counts.skipped, 2);
        assert_eq!(counts.baseline, 1);
        assert_eq!(counts.checksum_accepted, 1);
        assert_eq!(counts.total(), 4);
    }

    #[test]
    fn test_resolution_expiration() {
        let expired = Resolution::skip("migration", "reason")
            .with_expiration(OffsetDateTime::now_utc() - time::Duration::hours(1));

        assert!(expired.is_expired());

        let valid = Resolution::skip("migration", "reason")
            .with_expiration(OffsetDateTime::now_utc() + time::Duration::hours(1));

        assert!(!valid.is_expired());
    }

    #[test]
    fn test_expired_skip_resolution_does_not_skip() {
        let mut config = ResolutionConfig::new();

        config
            .add(
                Resolution::skip("migration_1", "Skip reason")
                    .with_expiration(OffsetDateTime::now_utc() - time::Duration::hours(1)),
            )
            .unwrap();

        assert!(!config.should_skip("migration_1"));
    }

    #[test]
    fn test_expired_baseline_resolution_does_not_baseline() {
        let mut config = ResolutionConfig::new();

        config
            .add(
                Resolution::baseline("migration_1", "Baseline reason")
                    .with_expiration(OffsetDateTime::now_utc() - time::Duration::hours(1)),
            )
            .unwrap();

        assert!(!config.is_baseline("migration_1"));
    }

    #[test]
    fn test_non_expired_resolutions_unchanged() {
        let mut config = ResolutionConfig::new();

        config
            .add(
                Resolution::skip("migration_1", "Skip reason")
                    .with_expiration(OffsetDateTime::now_utc() + time::Duration::hours(1)),
            )
            .unwrap();
        config
            .add(
                Resolution::baseline("migration_2", "Baseline reason")
                    .with_expiration(OffsetDateTime::now_utc() + time::Duration::hours(1)),
            )
            .unwrap();
        config
            .add(
                Resolution::accept_checksum("migration_3", "old_hash", "new_hash", "Fixed typo")
                    .with_expiration(OffsetDateTime::now_utc() + time::Duration::hours(1)),
            )
            .unwrap();
        config
            .add(
                Resolution::force_apply("migration_4", "Force apply reason")
                    .with_expiration(OffsetDateTime::now_utc() + time::Duration::hours(1)),
            )
            .unwrap();

        assert!(config.should_skip("migration_1"));
        assert!(config.is_baseline("migration_2"));
        assert!(config.accepts_checksum("migration_3", "old_hash", "new_hash"));
        assert!(config.is_force_applied("migration_4"));
    }

    #[test]
    fn test_get_renamed() {
        let mut config = ResolutionConfig::new();
        config
            .add(Resolution::rename("recorded_id", "file_id", "Renamed"))
            .unwrap();

        assert_eq!(config.get_renamed("file_id"), Some("recorded_id"));
        assert_eq!(config.get_renamed("unknown"), None);
    }

    /// Adding an identical resolution is a no-op; any other resolution for
    /// a migration that already has one is refused, whatever its kind:
    /// nothing is replaced silently.
    #[test]
    fn add_is_idempotent_and_refuses_any_differing_resolution() {
        let mut config = ResolutionConfig::new();
        config
            .add(Resolution::rename(
                "20240101000000",
                "20230101000000",
                "renumbered",
            ))
            .unwrap();
        // Identical (same action; reason and timestamps are not compared).
        config
            .add(Resolution::rename(
                "20240101000000",
                "20230101000000",
                "again",
            ))
            .unwrap();
        assert_eq!(config.get("20240101000000").unwrap().reason, "renumbered");

        for differing in [
            Resolution::accept_checksum("20240101000000", "a", "b", "edited"),
            Resolution::rename("20240101000000", "20220101000000", "renumbered again"),
        ] {
            let err = config.add(differing).unwrap_err();
            assert!(
                matches!(err, MigrationError::ResolutionConflict(_)),
                "{err:?}"
            );
            assert!(err.to_string().contains("20240101000000"), "{err}");
        }
        assert_eq!(config.get_renamed("20230101000000"), Some("20240101000000"));
        assert_eq!(config.get_renamed("20220101000000"), None);

        let mut checksums = ResolutionConfig::new();
        checksums
            .add(Resolution::accept_checksum("m", "a", "b", "r"))
            .unwrap();
        checksums
            .add(Resolution::accept_checksum("m", "a", "b", "r"))
            .unwrap();
        let err = checksums
            .add(Resolution::accept_checksum("m", "a", "c", "r"))
            .unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );
    }

    /// A different `expires_at` makes a resolution differ: refused.
    #[test]
    fn add_treats_a_different_expiry_as_a_conflict() {
        let later = OffsetDateTime::now_utc() + time::Duration::days(1);
        let mut config = ResolutionConfig::new();
        config
            .add(Resolution::force_apply("m", "r").with_expiration(later))
            .unwrap();
        config
            .add(Resolution::force_apply("m", "other reason").with_expiration(later))
            .unwrap();
        for differing in [
            Resolution::force_apply("m", "r"),
            Resolution::force_apply("m", "r").with_expiration(later + time::Duration::days(1)),
        ] {
            let err = config.add(differing).unwrap_err();
            assert!(
                matches!(err, MigrationError::ResolutionConflict(_)),
                "{err:?}"
            );
        }
        assert_eq!(config.get("m").unwrap().expires_at, Some(later));
    }

    /// merge goes through the same checks as add, all or nothing.
    #[test]
    fn merge_refuses_conflicts_and_changes_nothing() {
        let mut config = ResolutionConfig::new();
        config
            .add(Resolution::rename(
                "20240101000000",
                "20230101000000",
                "renumbered",
            ))
            .unwrap();

        let mut fine = ResolutionConfig::new();
        fine.add(Resolution::skip("a", "r")).unwrap();
        fine.add(Resolution::rename(
            "20240101000000",
            "20230101000000",
            "same",
        ))
        .unwrap();
        config.merge(fine).unwrap();
        assert!(config.should_skip("a"));

        let mut overlapping = ResolutionConfig::new();
        overlapping.add(Resolution::skip("b", "r")).unwrap();
        overlapping
            .add(Resolution::skip(
                "20230101000000",
                "keyed by the Rename's directory",
            ))
            .unwrap();
        let err = config.merge(overlapping).unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );
        assert!(!config.has_resolution("b"), "merge must be all or nothing");

        let mut duplicate = ResolutionConfig::new();
        duplicate
            .add(Resolution::rename(
                "20240303000000",
                "20230101000000",
                "again",
            ))
            .unwrap();
        let err = config.merge(duplicate).unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );
    }

    /// save refuses to write an inconsistent config (and writes nothing).
    #[tokio::test]
    async fn save_refuses_an_inconsistent_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resolutions.toml");
        let mut config = ResolutionConfig::new();
        config
            .add(Resolution::rename(
                "20240101000000",
                "20230101000000",
                "renumbered",
            ))
            .unwrap();
        config.resolutions.insert(
            "20230101000000".to_string(),
            Resolution::skip("20230101000000", "bypassing add"),
        );
        let err = config.save(&path).await.unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );
        assert!(!path.exists());
    }

    /// check_consistency finds the conflicts add refuses in a config built
    /// by editing the public map directly.
    #[test]
    fn check_consistency_finds_conflicts_in_an_edited_map() {
        let mut config = ResolutionConfig::new();
        config
            .add(Resolution::rename(
                "20240101000000",
                "20230101000000",
                "renumbered",
            ))
            .unwrap();
        config.check_consistency().unwrap();
        config.resolutions.insert(
            "20230101000000".to_string(),
            Resolution::skip("20230101000000", "bypassing add"),
        );
        let err = config.check_consistency().unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );

        let mut config = ResolutionConfig::new();
        config
            .resolutions
            .insert("x".to_string(), Resolution::skip("y", "wrong key"));
        let err = config.check_consistency().unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );
    }

    /// A Rename (keyed by the recorded id) and another resolution keyed by
    /// its directory id name the same migration: refused in either order.
    #[test]
    fn add_refuses_a_resolution_overlapping_a_rename() {
        let mut config = ResolutionConfig::new();
        config
            .add(Resolution::rename(
                "20240101000000",
                "20230101000000",
                "renumbered",
            ))
            .unwrap();
        let err = config
            .add(Resolution::skip("20230101000000", "not here"))
            .unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("20230101000000"), "{err}");
        assert!(err.to_string().contains("20240101000000"), "{err}");

        let mut config = ResolutionConfig::new();
        config
            .add(Resolution::accept_checksum(
                "20230101000000",
                "a",
                "b",
                "edited",
            ))
            .unwrap();
        let err = config
            .add(Resolution::rename(
                "20240101000000",
                "20230101000000",
                "renumbered",
            ))
            .unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("20230101000000"), "{err}");
    }

    /// The loader refuses the same overlap in a hand-edited file.
    #[tokio::test]
    async fn load_refuses_a_resolution_overlapping_a_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resolutions.toml");
        let mut config = ResolutionConfig::new();
        config
            .add(Resolution::rename(
                "20240101000000",
                "20230101000000",
                "renumbered",
            ))
            .unwrap();
        config.add(Resolution::skip("PLACEHOLDER", "r")).unwrap();
        config.save(&path).await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("PLACEHOLDER", "20230101000000")).unwrap();

        let err = ResolutionConfig::load(&path).await.unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("20230101000000"), "{err}");
    }

    /// A rename chain (`b` recorded as `a`, `a` recorded as `z`) renames
    /// two directories: accepted in either order, and by the loader.
    #[tokio::test]
    async fn rename_chain_is_accepted() {
        for reversed in [false, true] {
            let mut renames = vec![
                Resolution::rename("20230101000000", "20240101000000", "b as a"),
                Resolution::rename("20220101000000", "20230101000000", "a as z"),
            ];
            if reversed {
                renames.reverse();
            }
            let mut config = ResolutionConfig::new();
            for r in renames {
                config.add(r).unwrap();
            }
            assert_eq!(config.get_renamed("20240101000000"), Some("20230101000000"));
            assert_eq!(config.get_renamed("20230101000000"), Some("20220101000000"));
            config.check_consistency().unwrap();

            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("resolutions.toml");
            config.save(&path).await.unwrap();
            ResolutionConfig::load(&path).await.unwrap();
        }
        // A non-Rename keyed by a renamed directory's id still overlaps.
        let mut config = ResolutionConfig::new();
        config
            .add(Resolution::rename(
                "20220101000000",
                "20230101000000",
                "a as z",
            ))
            .unwrap();
        assert!(matches!(
            config.add(Resolution::skip("20230101000000", "r")),
            Err(MigrationError::ResolutionConflict(_))
        ));
    }

    /// Two Renames from the same directory id (under different recorded
    /// ids) would make `get_renamed` pick one arbitrarily: refused.
    #[test]
    fn add_refuses_a_second_rename_from_the_same_directory() {
        let mut config = ResolutionConfig::new();
        config
            .add(Resolution::rename(
                "20240101000000",
                "20230101000000",
                "renumbered",
            ))
            .unwrap();
        let err = config
            .add(Resolution::rename(
                "20240202000000",
                "20230101000000",
                "again",
            ))
            .unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("20230101000000"), "{msg}");
        assert!(msg.contains("20240101000000"), "{msg}");
        assert!(msg.contains("20240202000000"), "{msg}");
        assert_eq!(config.get_renamed("20230101000000"), Some("20240101000000"));
        assert!(config.validate().unwrap().is_empty());
    }

    /// The loader refuses two Renames from the same directory id in a
    /// hand-edited file.
    #[tokio::test]
    async fn load_refuses_a_second_rename_from_the_same_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resolutions.toml");
        let mut config = ResolutionConfig::new();
        config
            .add(Resolution::rename(
                "20240101000000",
                "20230101000000",
                "renumbered",
            ))
            .unwrap();
        config
            .add(Resolution::rename("20240202000000", "PLACEHOLDER", "again"))
            .unwrap();
        config.save(&path).await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.replace("PLACEHOLDER", "20230101000000")).unwrap();

        let err = ResolutionConfig::load(&path).await.unwrap_err();
        assert!(
            matches!(err, MigrationError::ResolutionConflict(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("20230101000000"), "{err}");
    }

    /// The loader refuses an entry whose `migration_id` differs from its
    /// key: two entries could then resolve one migration.
    #[tokio::test]
    async fn load_refuses_an_entry_keyed_by_another_migration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resolutions.toml");
        let mut config = ResolutionConfig::new();
        config.add(Resolution::skip("m1", "r")).unwrap();
        config.add(Resolution::baseline("m2", "r")).unwrap();
        config.save(&path).await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        // Point the m2 entry at m1 as well.
        let edited = text.replace("migration_id = \"m2\"", "migration_id = \"m1\"");
        assert_ne!(text, edited, "{text}");
        std::fs::write(&path, edited).unwrap();

        let err = ResolutionConfig::load(&path).await.unwrap_err();
        assert!(matches!(err, MigrationError::ResolutionFile(_)), "{err:?}");
        assert!(err.to_string().contains("m1"), "{err}");
    }

    /// A `removed` entry reads from TOML as written by hand, and marks the
    /// migration as removed.
    #[test]
    fn a_removed_entry_reads_from_toml() {
        let config: ResolutionConfig = toml::from_str(
            "[resolutions.20240101000000]\n\
             migration_id = \"20240101000000\"\n\
             action = { type = \"removed\" }\n\
             reason = \"squashed into 20240301000000_baseline\"\n\
             created_at = \"2026-12-17T00:00:00Z\"\n",
        )
        .unwrap();
        assert!(config.is_removed("20240101000000"));
        assert!(!config.is_removed("20240102000000"));
        assert_eq!(config.count_by_type().removed, 1);
        let mut written = ResolutionConfig::new();
        written
            .add(Resolution::removed("20240101000000", "squashed"))
            .unwrap();
        let text = toml::to_string(&written).unwrap();
        assert!(text.contains("type = \"removed\""), "{text}");
    }
}
