//! Byte-level access to redb tables, the same for both transaction kinds.

use std::ops::{Bound, ControlFlow};

use redb::{ReadTransaction, ReadableTable, ReadableTableMetadata, TableDefinition, TableError};
use redb::{WriteTransaction, backends::InMemoryBackend};

use crate::error::RedbResult;

fn table(name: &str) -> TableDefinition<'_, &'static [u8], &'static [u8]> {
    TableDefinition::new(name)
}

/// Called for each key/value pair of a scan; breaking stops the scan.
pub(crate) type Visitor<'a> = &'a mut dyn FnMut(&[u8], &[u8]) -> RedbResult<ControlFlow<()>>;

/// A key range, as start and end bounds.
pub(crate) type KeyRange<'a> = (Bound<&'a [u8]>, Bound<&'a [u8]>);

/// Read access. Tables that do not exist read as empty.
pub(crate) trait Store {
    fn get(&self, name: &str, key: &[u8]) -> RedbResult<Option<Vec<u8>>>;
    fn len(&self, name: &str) -> RedbResult<u64>;
    fn scan(
        &self,
        name: &str,
        range: KeyRange<'_>,
        reverse: bool,
        visit: Visitor<'_>,
    ) -> RedbResult<()>;
}

/// Write access.
pub(crate) trait StoreMut: Store {
    fn put(&self, name: &str, key: &[u8], value: &[u8]) -> RedbResult<()>;
    fn remove(&self, name: &str, key: &[u8]) -> RedbResult<()>;
    fn drop_table(&self, name: &str) -> RedbResult<()>;
}

/// `Ok(None)` when the table does not exist yet.
fn existing<T>(opened: Result<T, TableError>) -> RedbResult<Option<T>> {
    match opened {
        Ok(t) => Ok(Some(t)),
        Err(TableError::TableDoesNotExist(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl Store for ReadTransaction {
    fn get(&self, name: &str, key: &[u8]) -> RedbResult<Option<Vec<u8>>> {
        let Some(t) = existing(self.open_table(table(name)))? else {
            return Ok(None);
        };
        Ok(t.get(key)?.map(|v| v.value().to_vec()))
    }

    fn len(&self, name: &str) -> RedbResult<u64> {
        match existing(self.open_table(table(name)))? {
            Some(t) => Ok(t.len()?),
            None => Ok(0),
        }
    }

    fn scan(
        &self,
        name: &str,
        range: KeyRange<'_>,
        reverse: bool,
        visit: Visitor<'_>,
    ) -> RedbResult<()> {
        let Some(t) = existing(self.open_table(table(name)))? else {
            return Ok(());
        };
        let mut rows = t.range(range)?;
        while let Some(row) = if reverse {
            rows.next_back()
        } else {
            rows.next()
        } {
            let (k, v) = row?;
            if visit(k.value(), v.value())?.is_break() {
                break;
            }
        }
        Ok(())
    }
}

/// Entries read per batch when scanning inside a write transaction.
const WRITE_SCAN_BATCH: usize = 256;

impl Store for WriteTransaction {
    fn get(&self, name: &str, key: &[u8]) -> RedbResult<Option<Vec<u8>>> {
        let t = self.open_table(table(name))?;
        Ok(t.get(key)?.map(|v| v.value().to_vec()))
    }

    fn len(&self, name: &str) -> RedbResult<u64> {
        Ok(self.open_table(table(name))?.len()?)
    }

    /// A write transaction cannot open a table twice, and `visit` may read
    /// the same table (a correlated subquery does), so entries are copied
    /// out in batches and the table is closed before they are visited.
    fn scan(
        &self,
        name: &str,
        range: KeyRange<'_>,
        reverse: bool,
        visit: Visitor<'_>,
    ) -> RedbResult<()> {
        let (mut lower, mut upper) = (range.0.map(<[u8]>::to_vec), range.1.map(<[u8]>::to_vec));
        loop {
            let mut batch = Vec::with_capacity(WRITE_SCAN_BATCH);
            {
                let t = self.open_table(table(name))?;
                let bounds = (
                    lower.as_ref().map(Vec::as_slice),
                    upper.as_ref().map(Vec::as_slice),
                );
                let mut rows = t.range(bounds)?;
                while batch.len() < WRITE_SCAN_BATCH {
                    let next = if reverse {
                        rows.next_back()
                    } else {
                        rows.next()
                    };
                    let Some(row) = next else { break };
                    let (k, v) = row?;
                    batch.push((k.value().to_vec(), v.value().to_vec()));
                }
            }
            for (k, v) in &batch {
                if visit(k, v)?.is_break() {
                    return Ok(());
                }
            }
            if batch.len() < WRITE_SCAN_BATCH {
                return Ok(());
            }
            if let Some((k, _)) = batch.pop() {
                let next = Bound::Excluded(k);
                if reverse {
                    upper = next;
                } else {
                    lower = next;
                }
            }
        }
    }
}

impl StoreMut for WriteTransaction {
    fn put(&self, name: &str, key: &[u8], value: &[u8]) -> RedbResult<()> {
        self.open_table(table(name))?.insert(key, value)?;
        Ok(())
    }

    fn remove(&self, name: &str, key: &[u8]) -> RedbResult<()> {
        self.open_table(table(name))?.remove(key)?;
        Ok(())
    }

    fn drop_table(&self, name: &str) -> RedbResult<()> {
        self.delete_table(table(name))?;
        Ok(())
    }
}

/// Backend for in-memory databases.
pub(crate) fn memory_backend() -> InMemoryBackend {
    InMemoryBackend::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> redb::Database {
        redb::Database::builder()
            .create_with_backend(memory_backend())
            .unwrap()
    }

    fn collect(store: &dyn Store, range: KeyRange<'_>, reverse: bool) -> Vec<u32> {
        let mut out = Vec::new();
        store
            .scan("t", range, reverse, &mut |k, _| {
                out.push(u32::from_be_bytes(k.try_into().unwrap()));
                Ok(ControlFlow::Continue(()))
            })
            .unwrap();
        out
    }

    /// Batched scans must not skip or repeat entries at batch boundaries.
    #[test]
    fn write_scans_cross_batches() {
        let db = database();
        let txn = db.begin_write().unwrap();
        let n = WRITE_SCAN_BATCH as u32 * 2 + 3;
        for i in 0..n {
            txn.put("t", &i.to_be_bytes(), b"").unwrap();
        }
        let all: Vec<u32> = (0..n).collect();
        let everything = (Bound::Unbounded, Bound::Unbounded);
        assert_eq!(collect(&txn, everything, false), all);
        let reversed: Vec<u32> = (0..n).rev().collect();
        assert_eq!(collect(&txn, everything, true), reversed);
        let exactly_one_batch = (WRITE_SCAN_BATCH as u32).to_be_bytes();
        let range = (Bound::Unbounded, Bound::Excluded(&exactly_one_batch[..]));
        assert_eq!(collect(&txn, range, false).len(), WRITE_SCAN_BATCH);
    }

    #[test]
    fn missing_tables_read_as_empty() {
        use redb::ReadableDatabase;
        let db = database();
        let txn = db.begin_read().unwrap();
        assert_eq!(txn.get("t", b"k").unwrap(), None);
        assert_eq!(Store::len(&txn, "t").unwrap(), 0);
        assert!(collect(&txn, (Bound::Unbounded, Bound::Unbounded), false).is_empty());
    }
}
