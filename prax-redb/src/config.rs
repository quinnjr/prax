//! Configuration for opening a redb database.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a write waits for another write transaction by default.
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Where and how to open the database.
///
/// ```rust
/// use std::time::Duration;
/// use prax_redb::RedbConfig;
///
/// let config = RedbConfig::file("app.redb")
///     .cache_size(64 * 1024 * 1024)
///     .write_timeout(Duration::from_secs(2));
/// ```
#[derive(Debug, Clone)]
pub struct RedbConfig {
    pub(crate) path: Option<PathBuf>,
    pub(crate) cache_size: Option<usize>,
    pub(crate) write_timeout: Duration,
    pub(crate) durable: bool,
}

impl RedbConfig {
    fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            cache_size: None,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            durable: true,
        }
    }

    /// Store the database in a file, created if it does not exist.
    pub fn file(path: impl AsRef<Path>) -> Self {
        Self::new(Some(path.as_ref().to_path_buf()))
    }

    /// Keep the database in memory; its contents are lost when the last
    /// engine clone is dropped.
    pub fn in_memory() -> Self {
        Self::new(None)
    }

    /// Memory redb may use for its page cache, in bytes.
    #[must_use]
    pub fn cache_size(mut self, bytes: usize) -> Self {
        self.cache_size = Some(bytes);
        self
    }

    /// How long a write waits for the current write transaction to finish
    /// before failing. redb allows one writer at a time. Defaults to 5
    /// seconds.
    #[must_use]
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = timeout;
        self
    }

    /// Whether commits are flushed to disk before they return (the default).
    ///
    /// With `false`, commits are faster but a crash loses every commit made
    /// since the last durable one. The database itself stays consistent.
    #[must_use]
    pub fn durable(mut self, durable: bool) -> Self {
        self.durable = durable;
        self
    }
}
