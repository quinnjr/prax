//! Lock-timeout retry policy for migration steps.
//!
//! The policy and the SQLSTATE classifier are dialect-neutral; the executor
//! applies them per step.

use std::time::Duration;

/// How long a migration step waits for a lock and how often it is retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockRetryPolicy {
    /// Per-statement `lock_timeout`.
    pub timeout: Duration,
    /// Number of retries after the first attempt.
    pub retries: u32,
    /// Pause between attempts.
    pub backoff: Duration,
}

impl Default for LockRetryPolicy {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(5),
            retries: 9,
            backoff: Duration::from_secs(4),
        }
    }
}

fn warn_invalid(var: &str, value: &str) {
    #[cfg(feature = "tracing")]
    tracing::warn!(
        variable = var,
        value = value,
        "invalid migration lock retry setting; using default"
    );
    #[cfg(not(feature = "tracing"))]
    {
        let _ = (var, value);
    }
}

impl LockRetryPolicy {
    /// Read the policy from two environment variables.
    ///
    /// The timeout is in milliseconds and must be within `1..=i32::MAX`
    /// (Postgres's `lock_timeout` range). Unset, unparsable or out-of-range
    /// values fall back to the default, with a warning when set but invalid.
    /// Backoff is not read from the environment.
    pub fn from_env_vars(timeout_ms_var: &str, retries_var: &str) -> Self {
        let mut policy = Self::default();
        if let Ok(raw) = std::env::var(timeout_ms_var) {
            match raw.trim().parse::<u64>() {
                Ok(ms) if (1..=i32::MAX as u64).contains(&ms) => {
                    policy.timeout = Duration::from_millis(ms);
                }
                _ => {
                    warn_invalid(timeout_ms_var, &raw);
                }
            }
        }
        if let Ok(raw) = std::env::var(retries_var) {
            match raw.trim().parse::<u32>() {
                Ok(n) => {
                    policy.retries = n;
                }
                Err(_) => {
                    warn_invalid(retries_var, &raw);
                }
            }
        }
        policy
    }

    /// SQL that applies the timeout to the current transaction.
    pub fn lock_timeout_sql(&self) -> String {
        format!("SET LOCAL lock_timeout = '{}ms'", self.timeout.as_millis())
    }
}

/// Whether a SQLSTATE is a transient lock failure worth retrying:
/// `55P03` (lock_not_available) or `40P01` (deadlock_detected).
pub fn is_retryable_sql_state(state: Option<&str>) -> bool {
    matches!(state, Some("55P03" | "40P01"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_condukt() {
        let p = LockRetryPolicy::default();
        assert_eq!(p.timeout, Duration::from_secs(5));
        assert_eq!(p.retries, 9);
        assert_eq!(p.backoff, Duration::from_secs(4));
    }

    #[test]
    fn env_parsing_rejects_out_of_range() {
        // Unique variable names: no other test touches them.
        unsafe {
            std::env::set_var("PRAX_RETRY_T0_MS", "0");
            std::env::set_var("PRAX_RETRY_T0_N", "3");
            std::env::set_var("PRAX_RETRY_T1_MS", "2147483648");
            std::env::set_var("PRAX_RETRY_T2_MS", "2147483647");
            std::env::set_var("PRAX_RETRY_T3_MS", "abc");
        }
        let d = LockRetryPolicy::default();
        let zero = LockRetryPolicy::from_env_vars("PRAX_RETRY_T0_MS", "PRAX_RETRY_T0_N");
        assert_eq!(zero.timeout, d.timeout);
        assert_eq!(zero.retries, 3);
        let big = LockRetryPolicy::from_env_vars("PRAX_RETRY_T1_MS", "PRAX_RETRY_UNSET");
        assert_eq!(big, d);
        let max = LockRetryPolicy::from_env_vars("PRAX_RETRY_T2_MS", "PRAX_RETRY_UNSET");
        assert_eq!(max.timeout, Duration::from_millis(2_147_483_647));
        let junk = LockRetryPolicy::from_env_vars("PRAX_RETRY_T3_MS", "PRAX_RETRY_UNSET");
        assert_eq!(junk, d);
    }

    #[test]
    fn lock_timeout_sql_uses_millis() {
        assert_eq!(
            LockRetryPolicy::default().lock_timeout_sql(),
            "SET LOCAL lock_timeout = '5000ms'"
        );
    }

    #[test]
    fn retryable_states() {
        assert!(is_retryable_sql_state(Some("55P03")));
        assert!(is_retryable_sql_state(Some("40P01")));
        assert!(!is_retryable_sql_state(Some("23505")));
        assert!(!is_retryable_sql_state(None));
    }
}
