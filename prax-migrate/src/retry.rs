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
        let timeout = std::env::var(timeout_ms_var).ok();
        let retries = std::env::var(retries_var).ok();
        Self::from_values(
            timeout.as_deref().map(|v| (timeout_ms_var, v)),
            retries.as_deref().map(|v| (retries_var, v)),
        )
    }

    /// Parse raw `(name, value)` settings; `None` keeps the default.
    ///
    /// Pure counterpart of [`from_env_vars`](Self::from_env_vars). The name is
    /// used only in the warning for an invalid value.
    pub fn from_values(timeout_ms: Option<(&str, &str)>, retries: Option<(&str, &str)>) -> Self {
        let mut policy = Self::default();
        if let Some((name, raw)) = timeout_ms {
            match raw.trim().parse::<u64>() {
                Ok(ms) if (1..=i32::MAX as u64).contains(&ms) => {
                    policy.timeout = Duration::from_millis(ms);
                }
                _ => {
                    warn_invalid(name, raw);
                }
            }
        }
        if let Some((name, raw)) = retries {
            match raw.trim().parse::<u32>() {
                Ok(n) => {
                    policy.retries = n;
                }
                Err(_) => {
                    warn_invalid(name, raw);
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
        let d = LockRetryPolicy::default();
        let parse = |t: &'static str| LockRetryPolicy::from_values(Some(("T", t)), None);
        assert_eq!(parse("0"), d);
        assert_eq!(parse("2147483648"), d);
        assert_eq!(parse("abc"), d);
        assert_eq!(
            parse("2147483647").timeout,
            Duration::from_millis(2_147_483_647)
        );
        assert_eq!(parse("1").timeout, Duration::from_millis(1));
        let r = LockRetryPolicy::from_values(Some(("T", "0")), Some(("N", "3")));
        assert_eq!(r.timeout, d.timeout);
        assert_eq!(r.retries, 3);
        assert_eq!(LockRetryPolicy::from_values(None, None), d);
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
