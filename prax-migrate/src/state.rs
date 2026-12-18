//! Migration state projection from events.

use std::collections::HashMap;

use time::OffsetDateTime;

use crate::event::{EventData, EventType, MigrationEvent};

/// Status of a single migration derived from events.
#[derive(Debug, Clone)]
pub struct MigrationStatus {
    /// Migration ID.
    pub migration_id: String,
    /// Current checksum.
    pub checksum: String,
    /// Whether the migration is currently applied.
    pub is_applied: bool,
    /// Last time it was applied.
    pub last_applied_at: Option<OffsetDateTime>,
    /// Last time it was rolled back.
    pub last_rolled_back_at: Option<OffsetDateTime>,
    /// Number of times applied.
    pub apply_count: u32,
    /// Number of times rolled back.
    pub rollback_count: u32,
}

impl MigrationStatus {
    /// Create a new migration status.
    pub fn new(migration_id: String) -> Self {
        Self {
            migration_id,
            checksum: String::new(),
            is_applied: false,
            last_applied_at: None,
            last_rolled_back_at: None,
            apply_count: 0,
            rollback_count: 0,
        }
    }
}

/// Complete migration state derived from event log.
#[derive(Debug, Clone)]
pub struct MigrationState {
    applied_migrations: HashMap<String, MigrationStatus>,
    /// Per migration: `(step_index, step_checksum)` for steps applied since the
    /// last rollback, while the migration is not yet applied.
    completed_steps: HashMap<String, Vec<(usize, String)>>,
}

impl MigrationState {
    /// Build state by replaying all events.
    pub fn from_events(events: Vec<MigrationEvent>) -> Self {
        let mut state = HashMap::new();
        let mut completed_steps: HashMap<String, Vec<(usize, String)>> = HashMap::new();

        for event in events {
            let status = state
                .entry(event.migration_id.clone())
                .or_insert_with(|| MigrationStatus::new(event.migration_id.clone()));

            match event.event_type {
                EventType::Applied => {
                    status.is_applied = true;
                    status.last_applied_at = Some(event.created_at);
                    status.apply_count += 1;
                    completed_steps.remove(&event.migration_id);

                    if let EventData::Applied { checksum, .. } = event.event_data {
                        status.checksum = checksum;
                    }
                }
                EventType::RolledBack => {
                    status.is_applied = false;
                    status.last_rolled_back_at = Some(event.created_at);
                    status.rollback_count += 1;
                    completed_steps.remove(&event.migration_id);
                }
                EventType::Failed => {
                    // Failed attempts don't change applied state
                }
                EventType::Resolved => {
                    // Resolution events update metadata but not state
                    if let EventData::Resolved {
                        resolution_type,
                        new_checksum,
                        ..
                    } = event.event_data
                    {
                        if let Some(checksum) = new_checksum {
                            status.checksum = checksum;
                        }
                        // Baselining, adopting or resolving a migration as
                        // applied marks it applied without running it.
                        // Resolving it as rolled back marks it unapplied and
                        // forgets its applied steps, so the next deploy
                        // starts again from step 0.
                        match resolution_type.as_str() {
                            "baseline" | "adopted" | "applied" => {
                                status.is_applied = true;
                                completed_steps.remove(&event.migration_id);
                            }
                            "rolled_back" => {
                                status.is_applied = false;
                                completed_steps.remove(&event.migration_id);
                            }
                            _ => {}
                        }
                    }
                }
                EventType::StepApplied => {
                    if let EventData::StepApplied {
                        step_index,
                        checksum,
                        ..
                    } = event.event_data
                    {
                        let steps = completed_steps
                            .entry(event.migration_id.clone())
                            .or_default();
                        steps.retain(|(index, _)| *index != step_index);
                        steps.push((step_index, checksum));
                    }
                }
            }
        }

        Self {
            applied_migrations: state,
            completed_steps,
        }
    }

    /// Check if a migration is currently applied.
    pub fn is_applied(&self, migration_id: &str) -> bool {
        self.applied_migrations
            .get(migration_id)
            .map(|s| s.is_applied)
            .unwrap_or(false)
    }

    /// Indices of steps applied since the migration's last rollback, in
    /// ascending order. Empty once the migration is applied (resume never
    /// applies to an applied migration).
    pub fn completed_steps(&self, migration_id: &str) -> Vec<usize> {
        self.completed_step_checksums(migration_id)
            .into_iter()
            .map(|(index, _)| index)
            .collect()
    }

    /// Like [`completed_steps`](Self::completed_steps), but with the checksum
    /// recorded for each step, so a resume can detect changed step content.
    pub fn completed_step_checksums(&self, migration_id: &str) -> Vec<(usize, String)> {
        if self.is_applied(migration_id) {
            return Vec::new();
        }
        let mut steps = self
            .completed_steps
            .get(migration_id)
            .cloned()
            .unwrap_or_default();
        steps.sort_by_key(|(index, _)| *index);
        steps
    }

    /// Steps recorded since the migration last became applied or was
    /// rolled back (its last `Applied` / `RolledBack` event or applying /
    /// rolling-back resolution), with their checksums, in ascending order,
    /// **whether or not the migration is applied**.
    ///
    /// For an unapplied migration this is
    /// [`completed_step_checksums`](Self::completed_step_checksums). For an
    /// applied one it is what a `ForceApply` re-run completed before it
    /// failed, so the next re-run resumes after those steps.
    pub fn steps_since_last_applied(&self, migration_id: &str) -> Vec<(usize, String)> {
        let mut steps = self
            .completed_steps
            .get(migration_id)
            .cloned()
            .unwrap_or_default();
        steps.sort_by_key(|(index, _)| *index);
        steps
    }

    /// Migrations a run applied part of: not applied, with steps applied
    /// since their last rollback (each transactional step commits with
    /// its `StepApplied` event, so a later step's failure leaves the
    /// earlier ones in place). Sorted by id, each with its completed step
    /// indices in ascending order.
    pub fn partly_applied(&self) -> Vec<(String, Vec<usize>)> {
        let mut partly: Vec<(String, Vec<usize>)> = self
            .completed_steps
            .keys()
            .filter(|id| !self.is_applied(id))
            .map(|id| (id.clone(), self.completed_steps(id)))
            .filter(|(_, steps)| !steps.is_empty())
            .collect();
        partly.sort_by(|a, b| a.0.cmp(&b.0));
        partly
    }

    /// Get status for a migration.
    pub fn get_status(&self, migration_id: &str) -> Option<&MigrationStatus> {
        self.applied_migrations.get(migration_id)
    }

    /// Get all currently applied migrations, sorted by id.
    pub fn get_applied(&self) -> Vec<&MigrationStatus> {
        let mut applied: Vec<&MigrationStatus> = self
            .applied_migrations
            .values()
            .filter(|s| s.is_applied)
            .collect();
        applied.sort_by(|a, b| a.migration_id.cmp(&b.migration_id));
        applied
    }
}

/// If `migration_id` is applied only because a `Resolved` "baseline" or
/// "adopted" event says so, that resolution type; `None` otherwise.
///
/// Such a migration was never run by prax (its changes came from elsewhere),
/// so rolling it back would run a `down.sql` against a schema prax never
/// built. `events` may contain other migrations' events.
pub fn applied_without_running<'a>(
    events: &'a [MigrationEvent],
    migration_id: &str,
) -> Option<&'a str> {
    let mut source = None;
    for event in events.iter().filter(|e| e.migration_id == migration_id) {
        match (&event.event_type, &event.event_data) {
            (EventType::Applied, _) | (EventType::RolledBack, _) => {
                source = None;
            }
            (
                EventType::Resolved,
                EventData::Resolved {
                    resolution_type, ..
                },
            ) => match resolution_type.as_str() {
                "baseline" | "adopted" => {
                    source = Some(resolution_type.as_str());
                }
                "applied" | "rolled_back" => {
                    source = None;
                }
                _ => {}
            },
            _ => {}
        }
    }
    source
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{EventData, EventType, MigrationEvent};
    use time::OffsetDateTime;

    #[test]
    fn test_migration_status_new() {
        let status = MigrationStatus::new("20260425120000".to_string());

        assert_eq!(status.migration_id, "20260425120000");
        assert!(status.checksum.is_empty());
        assert!(!status.is_applied);
        assert_eq!(status.apply_count, 0);
        assert_eq!(status.rollback_count, 0);
        assert!(status.last_applied_at.is_none());
        assert!(status.last_rolled_back_at.is_none());
    }

    #[test]
    fn test_state_from_apply_event() {
        let events = vec![MigrationEvent {
            event_id: 1,
            migration_id: "20260425120000".to_string(),
            event_type: EventType::Applied,
            event_data: EventData::Applied {
                checksum: "abc123".to_string(),
                duration_ms: 150,
                applied_by: None,
                up_sql_preview: None,
                auto_generated: true,
            },
            created_at: OffsetDateTime::now_utc(),
        }];

        let state = MigrationState::from_events(events);

        assert!(state.is_applied("20260425120000"));
        let status = state.get_status("20260425120000").unwrap();
        assert_eq!(status.apply_count, 1);
        assert_eq!(status.rollback_count, 0);
        assert_eq!(status.checksum, "abc123");
    }

    #[test]
    fn test_state_apply_rollback_cycle() {
        let now = OffsetDateTime::now_utc();
        let events = vec![
            MigrationEvent {
                event_id: 1,
                migration_id: "20260425120000".to_string(),
                event_type: EventType::Applied,
                event_data: EventData::Applied {
                    checksum: "abc123".to_string(),
                    duration_ms: 150,
                    applied_by: None,
                    up_sql_preview: None,
                    auto_generated: true,
                },
                created_at: now,
            },
            MigrationEvent {
                event_id: 2,
                migration_id: "20260425120000".to_string(),
                event_type: EventType::RolledBack,
                event_data: EventData::RolledBack {
                    checksum: "abc123".to_string(),
                    duration_ms: 89,
                    rolled_back_by: None,
                    reason: None,
                    parent_event_id: 1,
                    down_sql_preview: None,
                },
                created_at: now,
            },
        ];

        let state = MigrationState::from_events(events);

        assert!(!state.is_applied("20260425120000"));
        let status = state.get_status("20260425120000").unwrap();
        assert_eq!(status.apply_count, 1);
        assert_eq!(status.rollback_count, 1);
    }

    #[test]
    fn test_state_multiple_cycles() {
        let events = vec![
            // Apply
            create_apply_event(1, "20260425120000"),
            // Rollback
            create_rollback_event(2, "20260425120000", 1),
            // Apply again
            create_apply_event(3, "20260425120000"),
        ];

        let state = MigrationState::from_events(events);

        // Should be applied (last event wins)
        assert!(state.is_applied("20260425120000"));
        let status = state.get_status("20260425120000").unwrap();
        assert_eq!(status.apply_count, 2);
        assert_eq!(status.rollback_count, 1);
    }

    fn step_event(event_id: i64, migration_id: &str, index: usize) -> MigrationEvent {
        MigrationEvent {
            event_id,
            migration_id: migration_id.to_string(),
            event_type: EventType::StepApplied,
            event_data: EventData::StepApplied {
                step_index: index,
                step_name: format!("step-{index}"),
                checksum: format!("sum-{index}"),
                duration_ms: 1,
            },
            created_at: OffsetDateTime::now_utc(),
        }
    }

    fn resolved_event(event_id: i64, migration_id: &str, resolution_type: &str) -> MigrationEvent {
        MigrationEvent {
            event_id,
            migration_id: migration_id.to_string(),
            event_type: EventType::Resolved,
            event_data: EventData::Resolved {
                resolution_type: resolution_type.to_string(),
                old_checksum: None,
                new_checksum: None,
                reason: "test".to_string(),
                resolved_by: None,
            },
            created_at: OffsetDateTime::now_utc(),
        }
    }

    #[test]
    fn completed_steps_tracks_partial_progress() {
        let state =
            MigrationState::from_events(vec![step_event(1, "m1", 0), step_event(2, "m1", 1)]);

        assert_eq!(state.completed_steps("m1"), vec![0, 1]);
        assert_eq!(
            state.completed_step_checksums("m1"),
            vec![(0, "sum-0".to_string()), (1, "sum-1".to_string())]
        );
        assert!(!state.is_applied("m1"));
        assert!(state.completed_steps("unknown").is_empty());
    }

    #[test]
    fn partly_applied_lists_unapplied_migrations_with_steps() {
        let mut events = vec![
            step_event(1, "m2", 0),
            step_event(2, "m1", 0),
            step_event(3, "m1", 1),
        ];
        assert_eq!(
            MigrationState::from_events(events.clone()).partly_applied(),
            vec![("m1".to_string(), vec![0, 1]), ("m2".to_string(), vec![0])]
        );
        events.push(create_apply_event(4, "m1"));
        assert_eq!(
            MigrationState::from_events(events).partly_applied(),
            vec![("m2".to_string(), vec![0])]
        );
    }

    #[test]
    fn applied_clears_completed_steps() {
        let state =
            MigrationState::from_events(vec![step_event(1, "m1", 0), create_apply_event(2, "m1")]);

        assert!(state.is_applied("m1"));
        assert!(state.completed_steps("m1").is_empty());
    }

    #[test]
    fn rollback_resets_completed_steps() {
        let state = MigrationState::from_events(vec![
            step_event(1, "m1", 0),
            step_event(2, "m1", 1),
            create_rollback_event(3, "m1", 0),
            step_event(4, "m1", 0),
        ]);

        assert_eq!(state.completed_steps("m1"), vec![0]);
        assert_eq!(
            state.completed_step_checksums("m1"),
            vec![(0, "sum-0".to_string())]
        );
    }

    #[test]
    fn baseline_resolution_counts_as_applied() {
        let state = MigrationState::from_events(vec![resolved_event(1, "m1", "baseline")]);
        assert!(state.is_applied("m1"));

        let state = MigrationState::from_events(vec![resolved_event(1, "m2", "adopted")]);
        assert!(state.is_applied("m2"));

        let state = MigrationState::from_events(vec![resolved_event(1, "m3", "checksum_accepted")]);
        assert!(!state.is_applied("m3"));
    }

    #[test]
    fn applied_resolution_counts_as_applied() {
        let state = MigrationState::from_events(vec![
            step_event(1, "m1", 0),
            resolved_event(2, "m1", "applied"),
        ]);
        assert!(state.is_applied("m1"));
        assert!(state.completed_steps("m1").is_empty());
    }

    #[test]
    fn rolled_back_resolution_clears_steps_and_applied() {
        let state = MigrationState::from_events(vec![
            step_event(1, "m1", 0),
            resolved_event(2, "m1", "rolled_back"),
        ]);
        assert!(!state.is_applied("m1"));
        assert!(state.completed_steps("m1").is_empty());

        let state = MigrationState::from_events(vec![
            create_apply_event(1, "m2"),
            resolved_event(2, "m2", "rolled_back"),
        ]);
        assert!(!state.is_applied("m2"));
    }

    fn create_apply_event(event_id: i64, migration_id: &str) -> MigrationEvent {
        MigrationEvent {
            event_id,
            migration_id: migration_id.to_string(),
            event_type: EventType::Applied,
            event_data: EventData::Applied {
                checksum: "abc123".to_string(),
                duration_ms: 150,
                applied_by: None,
                up_sql_preview: None,
                auto_generated: true,
            },
            created_at: OffsetDateTime::now_utc(),
        }
    }

    fn create_rollback_event(
        event_id: i64,
        migration_id: &str,
        parent_event_id: i64,
    ) -> MigrationEvent {
        MigrationEvent {
            event_id,
            migration_id: migration_id.to_string(),
            event_type: EventType::RolledBack,
            event_data: EventData::RolledBack {
                checksum: "abc123".to_string(),
                duration_ms: 89,
                rolled_back_by: None,
                reason: None,
                parent_event_id,
                down_sql_preview: None,
            },
            created_at: OffsetDateTime::now_utc(),
        }
    }

    // Property-based tests using proptest
    mod property_tests {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            /// Property: Applying then rolling back a migration returns to not-applied state
            #[test]
            fn prop_apply_then_rollback_returns_to_not_applied(
                migration_id in "[a-z0-9]{20}",
            ) {
                let events = vec![
                    MigrationEvent {
                        event_id: 1,
                        migration_id: migration_id.clone(),
                        event_type: EventType::Applied,
                        event_data: EventData::Applied {
                            checksum: "checksum1".to_string(),
                            duration_ms: 150,
                            applied_by: None,
                            up_sql_preview: None,
                            auto_generated: true,
                        },
                        created_at: OffsetDateTime::now_utc(),
                    },
                    MigrationEvent {
                        event_id: 2,
                        migration_id: migration_id.clone(),
                        event_type: EventType::RolledBack,
                        event_data: EventData::RolledBack {
                            checksum: "checksum1".to_string(),
                            duration_ms: 89,
                            rolled_back_by: None,
                            reason: None,
                            parent_event_id: 1,
                            down_sql_preview: None,
                        },
                        created_at: OffsetDateTime::now_utc(),
                    },
                ];

                let state = MigrationState::from_events(events);

                // Should not be applied after rollback
                prop_assert!(!state.is_applied(&migration_id));

                // Should have one apply and one rollback
                let status = state.get_status(&migration_id).unwrap();
                prop_assert_eq!(status.apply_count, 1);
                prop_assert_eq!(status.rollback_count, 1);
            }

            /// Property: Multiple apply events increment counter correctly
            #[test]
            fn prop_multiple_applies_increment_counter(
                migration_id in "[a-z0-9]{20}",
                apply_count in 1usize..10,
            ) {
                let mut events = Vec::new();

                for i in 0..apply_count {
                    events.push(MigrationEvent {
                        event_id: (i + 1) as i64,
                        migration_id: migration_id.clone(),
                        event_type: EventType::Applied,
                        event_data: EventData::Applied {
                            checksum: format!("checksum{}", i),
                            duration_ms: 150,
                            applied_by: None,
                            up_sql_preview: None,
                            auto_generated: true,
                        },
                        created_at: OffsetDateTime::now_utc(),
                    });
                }

                let state = MigrationState::from_events(events);

                // Should be applied
                prop_assert!(state.is_applied(&migration_id));

                // Apply count should match number of events
                let status = state.get_status(&migration_id).unwrap();
                prop_assert_eq!(status.apply_count as usize, apply_count);
                prop_assert_eq!(status.rollback_count, 0);
            }

            /// Property: Event order matters - last event wins for is_applied
            #[test]
            fn prop_last_event_wins(
                migration_id in "[a-z0-9]{20}",
                cycle_count in 1usize..5,
                end_with_apply in prop::bool::ANY,
            ) {
                let mut events = Vec::new();
                let mut event_id = 1i64;

                // Create multiple apply/rollback cycles
                for _ in 0..cycle_count {
                    events.push(MigrationEvent {
                        event_id,
                        migration_id: migration_id.clone(),
                        event_type: EventType::Applied,
                        event_data: EventData::Applied {
                            checksum: format!("checksum{}", event_id),
                            duration_ms: 150,
                            applied_by: None,
                            up_sql_preview: None,
                            auto_generated: true,
                        },
                        created_at: OffsetDateTime::now_utc(),
                    });
                    event_id += 1;

                    events.push(MigrationEvent {
                        event_id,
                        migration_id: migration_id.clone(),
                        event_type: EventType::RolledBack,
                        event_data: EventData::RolledBack {
                            checksum: format!("checksum{}", event_id - 1),
                            duration_ms: 89,
                            rolled_back_by: None,
                            reason: None,
                            parent_event_id: event_id - 1,
                            down_sql_preview: None,
                        },
                        created_at: OffsetDateTime::now_utc(),
                    });
                    event_id += 1;
                }

                // Optionally add one more apply at the end
                if end_with_apply {
                    events.push(MigrationEvent {
                        event_id,
                        migration_id: migration_id.clone(),
                        event_type: EventType::Applied,
                        event_data: EventData::Applied {
                            checksum: format!("checksum{}", event_id),
                            duration_ms: 150,
                            applied_by: None,
                            up_sql_preview: None,
                            auto_generated: true,
                        },
                        created_at: OffsetDateTime::now_utc(),
                    });
                }

                let state = MigrationState::from_events(events);

                // Final state should match whether we ended with apply or rollback
                prop_assert_eq!(state.is_applied(&migration_id), end_with_apply);

                let status = state.get_status(&migration_id).unwrap();
                let expected_applies = if end_with_apply {
                    cycle_count as u32 + 1
                } else {
                    cycle_count as u32
                };
                prop_assert_eq!(status.apply_count, expected_applies);
                prop_assert_eq!(status.rollback_count, cycle_count as u32);
            }

            /// Property: Failed events don't change applied state
            #[test]
            fn prop_failed_events_dont_change_state(
                migration_id in "[a-z0-9]{20}",
                start_applied in prop::bool::ANY,
                failure_count in 1usize..5,
            ) {
                let mut events = Vec::new();
                let mut event_id = 1i64;

                // Optionally start with an applied state
                if start_applied {
                    events.push(MigrationEvent {
                        event_id,
                        migration_id: migration_id.clone(),
                        event_type: EventType::Applied,
                        event_data: EventData::Applied {
                            checksum: "initial".to_string(),
                            duration_ms: 150,
                            applied_by: None,
                            up_sql_preview: None,
                            auto_generated: true,
                        },
                        created_at: OffsetDateTime::now_utc(),
                    });
                    event_id += 1;
                }

                // Add multiple failed events
                for i in 0..failure_count {
                    events.push(MigrationEvent {
                        event_id: event_id + i as i64,
                        migration_id: migration_id.clone(),
                        event_type: EventType::Failed,
                        event_data: EventData::Failed {
                            error: format!("error {}", i),
                            attempted_by: None,
                            sql_preview: None,
                        },
                        created_at: OffsetDateTime::now_utc(),
                    });
                }

                let state = MigrationState::from_events(events);

                // Applied state should match initial state, unaffected by failures
                prop_assert_eq!(state.is_applied(&migration_id), start_applied);
            }

            /// Property: Checksum is always from the last applied or resolved event
            #[test]
            fn prop_checksum_from_last_apply_or_resolve(
                migration_id in "[a-z0-9]{20}",
            ) {
                let events = vec![
                    MigrationEvent {
                        event_id: 1,
                        migration_id: migration_id.clone(),
                        event_type: EventType::Applied,
                        event_data: EventData::Applied {
                            checksum: "first_checksum".to_string(),
                            duration_ms: 150,
                            applied_by: None,
                            up_sql_preview: None,
                            auto_generated: true,
                        },
                        created_at: OffsetDateTime::now_utc(),
                    },
                    MigrationEvent {
                        event_id: 2,
                        migration_id: migration_id.clone(),
                        event_type: EventType::Resolved,
                        event_data: EventData::Resolved {
                            resolution_type: "checksum_accepted".to_string(),
                            old_checksum: Some("first_checksum".to_string()),
                            new_checksum: Some("resolved_checksum".to_string()),
                            reason: "Fixed".to_string(),
                            resolved_by: None,
                        },
                        created_at: OffsetDateTime::now_utc(),
                    },
                ];

                let state = MigrationState::from_events(events);
                let status = state.get_status(&migration_id).unwrap();

                // Checksum should be from the resolved event
                prop_assert_eq!(&status.checksum, "resolved_checksum");
            }
        }
    }

    #[test]
    fn applied_without_running_tracks_the_latest_applying_event() {
        let adopted = vec![resolved_event(1, "m1", "adopted")];
        assert_eq!(applied_without_running(&adopted, "m1"), Some("adopted"));
        assert_eq!(applied_without_running(&adopted, "m2"), None);

        let baseline = vec![resolved_event(1, "m1", "baseline")];
        assert_eq!(applied_without_running(&baseline, "m1"), Some("baseline"));

        // Resolved as rolled back, then re-marked applied by an operator:
        // no longer an adoption.
        let reresolved = vec![
            resolved_event(1, "m1", "adopted"),
            resolved_event(2, "m1", "rolled_back"),
            resolved_event(3, "m1", "applied"),
        ];
        assert_eq!(applied_without_running(&reresolved, "m1"), None);

        // A checksum resolution does not change where the applied state came from.
        let checksum = vec![
            resolved_event(1, "m1", "adopted"),
            resolved_event(2, "m1", "checksum"),
        ];
        assert_eq!(applied_without_running(&checksum, "m1"), Some("adopted"));
    }
}
