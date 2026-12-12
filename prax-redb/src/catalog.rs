//! Table definitions, kept in a redb table next to the data.

use serde::{Deserialize, Serialize};

use crate::error::{RedbError, RedbResult};
use crate::store::{Store, StoreMut};
use crate::value::{ColumnType, Value, decode_cell, decode_row, encode_key_parts};

/// Every redb table this driver creates starts with `prax:`, so it can share
/// a database with an application's own tables.
const CATALOG: &str = "prax:catalog";
const SEQUENCES: &str = "prax:sequences";

/// Version of the stored layout.
const FORMAT: u32 = 1;

/// A table.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TableDef {
    format: u32,
    pub(crate) name: String,
    pub(crate) columns: Vec<ColumnDef>,
    /// Positions of the primary-key columns. Empty means rows are keyed by a
    /// hidden sequence number.
    pub(crate) primary_key: Vec<usize>,
    pub(crate) indexes: Vec<IndexDef>,
}

/// The default of a column.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum ColumnDefault {
    /// An encoded cell.
    Value(Vec<u8>),
    /// An expression evaluated for every row, such as `CURRENT_TIMESTAMP`.
    Sql(String),
}

/// A column.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ColumnDef {
    pub(crate) name: String,
    pub(crate) ty: ColumnType,
    pub(crate) not_null: bool,
    pub(crate) default: Option<ColumnDefault>,
    /// Encoded cell that rows written before this column existed read as.
    pub(crate) fill: Option<Vec<u8>>,
}

/// A secondary index. Its entries map the indexed columns followed by the
/// row key to the row key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct IndexDef {
    pub(crate) name: String,
    pub(crate) columns: Vec<usize>,
    pub(crate) unique: bool,
}

fn catalog_key(table: &str) -> String {
    table.to_ascii_lowercase()
}

impl TableDef {
    pub(crate) fn new(name: String, columns: Vec<ColumnDef>, primary_key: Vec<usize>) -> Self {
        Self {
            format: FORMAT,
            name,
            columns,
            primary_key,
            indexes: Vec::new(),
        }
    }

    pub(crate) fn find(store: &dyn Store, name: &str) -> RedbResult<Option<Self>> {
        let Some(json) = store.get(CATALOG, catalog_key(name).as_bytes())? else {
            return Ok(None);
        };
        let def: Self = serde_json::from_slice(&json)
            .map_err(|e| RedbError::Corrupt(format!("definition of table {name}: {e}")))?;
        if def.format != FORMAT {
            return Err(RedbError::Corrupt(format!(
                "table {name} uses storage format {}, this version of prax-redb reads format {FORMAT}",
                def.format
            )));
        }
        Ok(Some(def))
    }

    pub(crate) fn load(store: &dyn Store, name: &str) -> RedbResult<Self> {
        Self::find(store, name)?.ok_or_else(|| RedbError::NoSuchTable(name.to_string()))
    }

    /// Every table, in name order.
    pub(crate) fn all(store: &dyn Store) -> RedbResult<Vec<Self>> {
        let mut names = Vec::new();
        let everything = (std::ops::Bound::Unbounded, std::ops::Bound::Unbounded);
        store.scan(CATALOG, everything, false, &mut |k, _| {
            names.push(String::from_utf8_lossy(k).into_owned());
            Ok(std::ops::ControlFlow::Continue(()))
        })?;
        names.iter().map(|n| Self::load(store, n)).collect()
    }

    pub(crate) fn save(&self, store: &dyn StoreMut) -> RedbResult<()> {
        let json = serde_json::to_vec(self)
            .map_err(|e| RedbError::Schema(format!("table {}: {e}", self.name)))?;
        store.put(CATALOG, catalog_key(&self.name).as_bytes(), &json)
    }

    /// Delete the definition, the rows and the indexes.
    pub(crate) fn delete(&self, store: &dyn StoreMut) -> RedbResult<()> {
        for index in &self.indexes {
            store.drop_table(&self.index_table(index))?;
        }
        store.drop_table(&self.row_table())?;
        let key = catalog_key(&self.name);
        store.remove(SEQUENCES, key.as_bytes())?;
        store.remove(CATALOG, key.as_bytes())
    }

    /// Name of the redb table holding the rows.
    pub(crate) fn row_table(&self) -> String {
        format!("prax:rows:{}", catalog_key(&self.name))
    }

    /// Name of the redb table holding an index. Index names are unique
    /// across the database.
    pub(crate) fn index_table(&self, index: &IndexDef) -> String {
        format!("prax:index:{}", catalog_key(&index.name))
    }

    pub(crate) fn column(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub(crate) fn require_column(&self, name: &str) -> RedbResult<usize> {
        self.column(name)
            .ok_or_else(|| RedbError::NoSuchColumn(format!("{}.{name}", self.name)))
    }

    /// Comma-separated names of some columns, for messages.
    pub(crate) fn column_names(&self, columns: &[usize]) -> String {
        let names: Vec<&str> = columns
            .iter()
            .map(|c| self.columns[*c].name.as_str())
            .collect();
        names.join(", ")
    }

    /// Decode a stored row, filling in columns added since it was written.
    pub(crate) fn decode(&self, data: &[u8]) -> RedbResult<Vec<Value>> {
        let mut row = decode_row(data)?;
        for column in self.columns.iter().skip(row.len()) {
            let fill = match &column.fill {
                Some(cell) => decode_cell(cell)?,
                None => Value::Null,
            };
            row.push(fill);
        }
        if row.len() != self.columns.len() {
            return Err(RedbError::Corrupt(format!(
                "row of {} has {} cells for {} columns",
                self.name,
                row.len(),
                self.columns.len()
            )));
        }
        Ok(row)
    }

    /// The key-encoded values of some columns of a row.
    pub(crate) fn key_of(&self, columns: &[usize], row: &[Value]) -> Vec<u8> {
        encode_key_parts(columns.iter().map(|c| &row[*c]))
    }

    /// The column the database numbers when an insert leaves it out: the
    /// only primary-key column, if it can hold integers.
    pub(crate) fn auto_column(&self) -> Option<usize> {
        match self.primary_key[..] {
            [c] if matches!(self.columns[c].ty, ColumnType::Int | ColumnType::Any) => Some(c),
            _ => None,
        }
    }

    /// Highest sequence number used so far. Numbers are never reused, even
    /// after their row is deleted.
    pub(crate) fn sequence(&self, store: &dyn Store) -> RedbResult<i64> {
        match store.get(SEQUENCES, catalog_key(&self.name).as_bytes())? {
            None => Ok(0),
            Some(bytes) => Ok(i64::from_le_bytes(bytes.try_into().map_err(|_| {
                RedbError::Corrupt(format!("sequence of table {}", self.name))
            })?)),
        }
    }

    pub(crate) fn set_sequence(&self, store: &dyn StoreMut, value: i64) -> RedbResult<()> {
        let key = catalog_key(&self.name);
        store.put(SEQUENCES, key.as_bytes(), &value.to_le_bytes())
    }
}
