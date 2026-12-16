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

/// Environment variable overriding the lock timeout, in milliseconds.
pub const LOCK_TIMEOUT_ENV: &str = "PRAX_MIGRATE_LOCK_TIMEOUT_MS";
/// Environment variable overriding the number of lock-timeout retries.
pub const LOCK_RETRIES_ENV: &str = "PRAX_MIGRATE_LOCK_RETRIES";

/// Largest valid lock timeout, in milliseconds: Postgres's `lock_timeout`
/// is an `int` of milliseconds.
pub const MAX_LOCK_TIMEOUT_MS: u64 = i32::MAX as u64;

/// Whether `ms` is a valid lock timeout: `1..=i32::MAX` milliseconds. `0`
/// would disable the timeout (wait forever) and anything larger overflows
/// Postgres's setting.
pub fn is_valid_lock_timeout_ms(ms: u64) -> bool {
    (1..=MAX_LOCK_TIMEOUT_MS).contains(&ms)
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
    /// Read the policy from two environment variables, over the defaults.
    ///
    /// The timeout is in milliseconds and must be within `1..=i32::MAX`
    /// (Postgres's `lock_timeout` range). Unset, unparsable or out-of-range
    /// values fall back to the default, with a warning when set but invalid.
    /// Backoff is not read from the environment. The CLI reads
    /// [`LOCK_TIMEOUT_ENV`] and [`LOCK_RETRIES_ENV`].
    pub fn from_env_vars(timeout_ms_var: &str, retries_var: &str) -> Self {
        Self::default().override_from_env_vars(timeout_ms_var, retries_var)
    }

    /// Like [`from_env_vars`](Self::from_env_vars), over `self` instead of
    /// the defaults: each variable that is set and valid replaces the
    /// corresponding field; anything else keeps `self`'s value.
    pub fn override_from_env_vars(self, timeout_ms_var: &str, retries_var: &str) -> Self {
        let timeout = std::env::var(timeout_ms_var).ok();
        let retries = std::env::var(retries_var).ok();
        self.override_from_values(
            timeout.as_deref().map(|v| (timeout_ms_var, v)),
            retries.as_deref().map(|v| (retries_var, v)),
        )
    }

    /// Parse raw `(name, value)` settings; `None` keeps the default.
    ///
    /// Pure counterpart of [`from_env_vars`](Self::from_env_vars). The name is
    /// used only in the warning for an invalid value.
    pub fn from_values(timeout_ms: Option<(&str, &str)>, retries: Option<(&str, &str)>) -> Self {
        Self::default().override_from_values(timeout_ms, retries)
    }

    /// Pure counterpart of
    /// [`override_from_env_vars`](Self::override_from_env_vars).
    pub fn override_from_values(
        mut self,
        timeout_ms: Option<(&str, &str)>,
        retries: Option<(&str, &str)>,
    ) -> Self {
        if let Some((name, raw)) = timeout_ms {
            match raw.trim().parse::<u64>() {
                Ok(ms) if is_valid_lock_timeout_ms(ms) => {
                    self.timeout = Duration::from_millis(ms);
                }
                _ => {
                    warn_invalid(name, raw);
                }
            }
        }
        if let Some((name, raw)) = retries {
            match raw.trim().parse::<u32>() {
                Ok(n) => {
                    self.retries = n;
                }
                Err(_) => {
                    warn_invalid(name, raw);
                }
            }
        }
        self
    }

    /// Check that [`timeout`](Self::timeout) is a valid lock timeout: at
    /// least 1ms (a sub-millisecond timeout would become `0ms`, which
    /// disables it) and at most `i32::MAX` ms. `PgMigratorBuilder::build`
    /// refuses an invalid policy.
    pub fn validate(&self) -> crate::error::MigrateResult<()> {
        let ms = self.timeout.as_millis();
        if ms == 0 || ms > u128::from(MAX_LOCK_TIMEOUT_MS) {
            return Err(crate::error::MigrationError::other(format!(
                "invalid lock timeout {:?}: must be between 1ms and {MAX_LOCK_TIMEOUT_MS}ms",
                self.timeout
            )));
        }
        Ok(())
    }

    /// The timeout in whole milliseconds, clamped to the valid range
    /// `1..=i32::MAX`, so a sub-millisecond timeout never becomes `0ms`.
    pub fn timeout_ms(&self) -> u64 {
        let ms = u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX);
        ms.clamp(1, MAX_LOCK_TIMEOUT_MS)
    }

    /// SQL that applies the timeout to the current transaction.
    pub fn lock_timeout_sql(&self) -> String {
        format!("SET LOCAL lock_timeout = '{}ms'", self.timeout_ms())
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
    fn override_keeps_base_for_unset_or_invalid_values() {
        let base = LockRetryPolicy {
            timeout: Duration::from_millis(1234),
            retries: 2,
            backoff: Duration::from_millis(50),
        };
        assert_eq!(base.clone().override_from_values(None, None), base);
        let bad = base
            .clone()
            .override_from_values(Some(("T", "0")), Some(("N", "x")));
        assert_eq!(bad, base);
        let set = base
            .clone()
            .override_from_values(Some(("T", "700")), Some(("N", "4")));
        assert_eq!(set.timeout, Duration::from_millis(700));
        assert_eq!(set.retries, 4);
        assert_eq!(set.backoff, base.backoff);
    }

    #[test]
    fn validate_and_clamp_the_timeout() {
        let with = |timeout: Duration| LockRetryPolicy {
            timeout,
            ..LockRetryPolicy::default()
        };
        assert!(LockRetryPolicy::default().validate().is_ok());
        assert!(with(Duration::from_millis(1)).validate().is_ok());
        assert!(
            with(Duration::from_millis(MAX_LOCK_TIMEOUT_MS))
                .validate()
                .is_ok()
        );
        assert!(with(Duration::ZERO).validate().is_err());
        assert!(with(Duration::from_micros(500)).validate().is_err());
        assert!(
            with(Duration::from_millis(MAX_LOCK_TIMEOUT_MS + 1))
                .validate()
                .is_err()
        );

        // A sub-millisecond timeout never renders as 0ms.
        assert_eq!(with(Duration::from_micros(500)).timeout_ms(), 1);
        assert_eq!(
            with(Duration::from_micros(500)).lock_timeout_sql(),
            "SET LOCAL lock_timeout = '1ms'"
        );
        assert_eq!(
            with(Duration::from_secs(u64::MAX / 1000)).timeout_ms(),
            MAX_LOCK_TIMEOUT_MS
        );
        assert!(is_valid_lock_timeout_ms(1));
        assert!(!is_valid_lock_timeout_ms(0));
        assert!(!is_valid_lock_timeout_ms(MAX_LOCK_TIMEOUT_MS + 1));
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
