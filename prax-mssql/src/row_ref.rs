//! Bridge between tiberius rows and prax_query::row::RowRef.
//!
//! tiberius `Row`s contain owned `ColumnData` values. `MssqlRowRef`
//! materializes every column into an owned `HashMap<String, ColumnValue>`
//! at construction time so the generic RowRef trait (which hands out `&str`
//! and `&[u8]`) can be satisfied for the life of `&self`.

use std::collections::HashMap;

use prax_query::row::{RowError, RowRef};
use tiberius::Row;

/// Owned column value snapshot.
#[derive(Debug, Clone)]
pub(crate) enum ColumnValue {
    /// SQL NULL.
    Null,
    /// Boolean value (SQL BIT).
    Bool(bool),
    /// 8-bit unsigned integer (SQL TINYINT).
    U8(u8),
    /// 16-bit signed integer (SQL SMALLINT).
    I16(i16),
    /// 32-bit signed integer (SQL INT).
    I32(i32),
    /// 64-bit signed integer (SQL BIGINT).
    I64(i64),
    /// 32-bit floating point (SQL REAL / FLOAT(24)).
    F32(f32),
    /// 64-bit floating point (SQL FLOAT / FLOAT(53)).
    F64(f64),
    /// UTF-16 string (SQL NVARCHAR / NCHAR / VARCHAR / CHAR).
    String(String),
    /// Binary data (SQL VARBINARY / BINARY).
    Bytes(Vec<u8>),
    /// UUID (SQL UNIQUEIDENTIFIER).
    Uuid(uuid::Uuid),
    /// Decimal / numeric value (stored as string for now).
    Decimal(String),
    /// Temporal values.
    NaiveDateTime(time::PrimitiveDateTime),
    NaiveDate(time::Date),
    NaiveTime(time::Time),
    DateTimeUtc(time::OffsetDateTime),
}

/// Whether the value at `idx` is NULL. Only the types a column can be read as
/// answer that; the others are errors, whatever its value.
fn is_null(row: &Row, idx: usize) -> bool {
    macro_rules! any_reads_none {
        ($($t:ty),* $(,)?) => {
            $(matches!(row.try_get::<$t, _>(idx), Ok(None)))||*
        };
    }
    any_reads_none!(
        &str,
        bool,
        u8,
        i16,
        i32,
        i64,
        f32,
        f64,
        tiberius::numeric::Numeric,
        uuid::Uuid,
        &[u8],
        time::Date,
        time::Time,
        time::PrimitiveDateTime,
        time::OffsetDateTime,
    )
}

/// Bridge between tiberius Row and prax_query::row::RowRef.
pub struct MssqlRowRef {
    values: HashMap<String, ColumnValue>,
}

impl MssqlRowRef {
    /// Materialize a tiberius row into an owned [`ColumnValue`] snapshot.
    ///
    /// tiberius doesn't expose `ColumnData` accessors that cleanly dispatch
    /// on the column's declared SQL type; we instead probe `try_get::<T>`
    /// for each Rust type we want to materialize. The branch order matters
    /// because tiberius's `FromSql` impls are lenient — e.g. a NUMERIC
    /// column can successfully decode as `f64` with precision loss.
    ///
    /// The branches are ordered by specificity: exact types first, lossy
    /// coercions last. NUMERIC is probed before `f64`/`f32` so decimal
    /// columns don't silently lose precision. NULL comes last: see [`is_null`].
    ///
    /// Unsupported tiberius types (TIME OFFSET, XML, geography, etc.) fall
    /// through to the final `else` arm and produce a `RowError::TypeConversion`
    /// naming the column so the caller can diagnose.
    pub fn from_row(row: &Row) -> Result<Self, RowError> {
        let mut values = HashMap::with_capacity(row.len());
        for (idx, col) in row.columns().iter().enumerate() {
            let name = col.name().to_string();
            let val = if let Ok(Some(s)) = row.try_get::<&str, _>(idx) {
                ColumnValue::String(s.to_string())
            } else if let Ok(Some(v)) = row.try_get::<bool, _>(idx) {
                ColumnValue::Bool(v)
            } else if let Ok(Some(v)) = row.try_get::<i16, _>(idx) {
                ColumnValue::I16(v)
            } else if let Ok(Some(v)) = row.try_get::<i32, _>(idx) {
                ColumnValue::I32(v)
            } else if let Ok(Some(v)) = row.try_get::<i64, _>(idx) {
                ColumnValue::I64(v)
            } else if let Ok(Some(v)) = row.try_get::<u8, _>(idx) {
                ColumnValue::U8(v)
            } else if let Ok(Some(v)) = row.try_get::<tiberius::numeric::Numeric, _>(idx) {
                // tiberius doesn't surface a typed Decimal; materialize via its
                // Display impl and let `get_decimal` parse into rust_decimal.
                ColumnValue::Decimal(v.to_string())
            } else if let Ok(Some(v)) = row.try_get::<f32, _>(idx) {
                ColumnValue::F32(v)
            } else if let Ok(Some(v)) = row.try_get::<f64, _>(idx) {
                ColumnValue::F64(v)
            } else if let Ok(Some(v)) = row.try_get::<uuid::Uuid, _>(idx) {
                ColumnValue::Uuid(v)
            } else if let Ok(Some(v)) = row.try_get::<&[u8], _>(idx) {
                ColumnValue::Bytes(v.to_vec())
            } else if let Ok(Some(v)) = row.try_get::<time::Date, _>(idx) {
                ColumnValue::NaiveDate(v)
            } else if let Ok(Some(v)) = row.try_get::<time::PrimitiveDateTime, _>(idx) {
                ColumnValue::NaiveDateTime(v)
            } else if let Ok(Some(v)) = row.try_get::<time::Time, _>(idx) {
                ColumnValue::NaiveTime(v)
            } else if let Ok(Some(v)) = row.try_get::<time::OffsetDateTime, _>(idx) {
                ColumnValue::DateTimeUtc(v.to_offset(time::UtcOffset::UTC))
            } else if is_null(row, idx) {
                ColumnValue::Null
            } else {
                return Err(Self::tc(
                    &name,
                    format!("unsupported or ambiguous tiberius type at column {}", idx),
                ));
            };
            values.insert(name, val);
        }
        Ok(Self { values })
    }

    fn tc(column: &str, msg: impl Into<String>) -> RowError {
        RowError::TypeConversion {
            column: column.into(),
            message: msg.into(),
        }
    }
}

impl RowRef for MssqlRowRef {
    fn get_i32(&self, c: &str) -> Result<i32, RowError> {
        match self
            .values
            .get(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            ColumnValue::Null => Err(RowError::UnexpectedNull(c.into())),
            ColumnValue::I32(v) => Ok(*v),
            ColumnValue::I16(v) => Ok(*v as i32),
            ColumnValue::U8(v) => Ok(*v as i32),
            _ => Err(Self::tc(c, "not an i32")),
        }
    }

    fn get_i32_opt(&self, c: &str) -> Result<Option<i32>, RowError> {
        match self.values.get(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(ColumnValue::Null) => Ok(None),
            Some(ColumnValue::I32(v)) => Ok(Some(*v)),
            Some(ColumnValue::I16(v)) => Ok(Some(*v as i32)),
            Some(ColumnValue::U8(v)) => Ok(Some(*v as i32)),
            Some(_) => Err(Self::tc(c, "not an i32")),
        }
    }

    fn get_i64(&self, c: &str) -> Result<i64, RowError> {
        match self
            .values
            .get(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            ColumnValue::Null => Err(RowError::UnexpectedNull(c.into())),
            ColumnValue::I64(v) => Ok(*v),
            ColumnValue::I32(v) => Ok(*v as i64),
            ColumnValue::I16(v) => Ok(*v as i64),
            ColumnValue::U8(v) => Ok(*v as i64),
            _ => Err(Self::tc(c, "not an i64")),
        }
    }

    fn get_i64_opt(&self, c: &str) -> Result<Option<i64>, RowError> {
        match self.values.get(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(ColumnValue::Null) => Ok(None),
            Some(ColumnValue::I64(v)) => Ok(Some(*v)),
            Some(ColumnValue::I32(v)) => Ok(Some(*v as i64)),
            Some(ColumnValue::I16(v)) => Ok(Some(*v as i64)),
            Some(ColumnValue::U8(v)) => Ok(Some(*v as i64)),
            Some(_) => Err(Self::tc(c, "not an i64")),
        }
    }

    fn get_f64(&self, c: &str) -> Result<f64, RowError> {
        match self
            .values
            .get(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            ColumnValue::Null => Err(RowError::UnexpectedNull(c.into())),
            ColumnValue::F64(v) => Ok(*v),
            ColumnValue::F32(v) => Ok(*v as f64),
            ColumnValue::I64(v) => Ok(*v as f64),
            ColumnValue::I32(v) => Ok(*v as f64),
            ColumnValue::I16(v) => Ok(*v as f64),
            ColumnValue::U8(v) => Ok(*v as f64),
            _ => Err(Self::tc(c, "not a number")),
        }
    }

    fn get_f64_opt(&self, c: &str) -> Result<Option<f64>, RowError> {
        match self.values.get(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(ColumnValue::Null) => Ok(None),
            Some(ColumnValue::F64(v)) => Ok(Some(*v)),
            Some(ColumnValue::F32(v)) => Ok(Some(*v as f64)),
            Some(ColumnValue::I64(v)) => Ok(Some(*v as f64)),
            Some(ColumnValue::I32(v)) => Ok(Some(*v as f64)),
            Some(ColumnValue::I16(v)) => Ok(Some(*v as f64)),
            Some(ColumnValue::U8(v)) => Ok(Some(*v as f64)),
            Some(_) => Err(Self::tc(c, "not a number")),
        }
    }

    fn get_bool(&self, c: &str) -> Result<bool, RowError> {
        match self
            .values
            .get(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            ColumnValue::Null => Err(RowError::UnexpectedNull(c.into())),
            ColumnValue::Bool(v) => Ok(*v),
            _ => Err(Self::tc(c, "not a bool")),
        }
    }

    fn get_bool_opt(&self, c: &str) -> Result<Option<bool>, RowError> {
        match self.values.get(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(ColumnValue::Null) => Ok(None),
            Some(ColumnValue::Bool(v)) => Ok(Some(*v)),
            Some(_) => Err(Self::tc(c, "not a bool")),
        }
    }

    fn get_str(&self, c: &str) -> Result<&str, RowError> {
        match self
            .values
            .get(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            ColumnValue::Null => Err(RowError::UnexpectedNull(c.into())),
            ColumnValue::String(s) => Ok(s.as_str()),
            _ => Err(Self::tc(c, "not text")),
        }
    }

    fn get_str_opt(&self, c: &str) -> Result<Option<&str>, RowError> {
        match self.values.get(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(ColumnValue::Null) => Ok(None),
            Some(ColumnValue::String(s)) => Ok(Some(s.as_str())),
            Some(_) => Err(Self::tc(c, "not text")),
        }
    }

    fn get_bytes(&self, c: &str) -> Result<&[u8], RowError> {
        match self
            .values
            .get(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            ColumnValue::Null => Err(RowError::UnexpectedNull(c.into())),
            ColumnValue::Bytes(b) => Ok(b.as_slice()),
            ColumnValue::String(s) => Ok(s.as_bytes()),
            _ => Err(Self::tc(c, "not bytes")),
        }
    }

    fn get_bytes_opt(&self, c: &str) -> Result<Option<&[u8]>, RowError> {
        match self.values.get(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(ColumnValue::Null) => Ok(None),
            Some(ColumnValue::Bytes(b)) => Ok(Some(b.as_slice())),
            Some(ColumnValue::String(s)) => Ok(Some(s.as_bytes())),
            Some(_) => Err(Self::tc(c, "not bytes")),
        }
    }

    fn get_datetime_utc(&self, c: &str) -> Result<time::OffsetDateTime, RowError> {
        match self
            .values
            .get(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            ColumnValue::Null => Err(RowError::UnexpectedNull(c.into())),
            ColumnValue::DateTimeUtc(dt) => Ok(*dt),
            _ => Err(Self::tc(c, "not a DateTimeOffset")),
        }
    }

    fn get_datetime_utc_opt(&self, c: &str) -> Result<Option<time::OffsetDateTime>, RowError> {
        match self.values.get(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(ColumnValue::Null) => Ok(None),
            Some(ColumnValue::DateTimeUtc(dt)) => Ok(Some(*dt)),
            Some(_) => Err(Self::tc(c, "not a DateTimeOffset")),
        }
    }

    fn get_naive_datetime(&self, c: &str) -> Result<time::PrimitiveDateTime, RowError> {
        match self
            .values
            .get(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            ColumnValue::Null => Err(RowError::UnexpectedNull(c.into())),
            ColumnValue::NaiveDateTime(dt) => Ok(*dt),
            _ => Err(Self::tc(c, "not a naive datetime")),
        }
    }

    fn get_naive_datetime_opt(&self, c: &str) -> Result<Option<time::PrimitiveDateTime>, RowError> {
        match self.values.get(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(ColumnValue::Null) => Ok(None),
            Some(ColumnValue::NaiveDateTime(dt)) => Ok(Some(*dt)),
            Some(_) => Err(Self::tc(c, "not a naive datetime")),
        }
    }

    fn get_naive_date(&self, c: &str) -> Result<time::Date, RowError> {
        match self
            .values
            .get(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            ColumnValue::Null => Err(RowError::UnexpectedNull(c.into())),
            ColumnValue::NaiveDate(d) => Ok(*d),
            _ => Err(Self::tc(c, "not a date")),
        }
    }

    fn get_naive_date_opt(&self, c: &str) -> Result<Option<time::Date>, RowError> {
        match self.values.get(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(ColumnValue::Null) => Ok(None),
            Some(ColumnValue::NaiveDate(d)) => Ok(Some(*d)),
            Some(_) => Err(Self::tc(c, "not a date")),
        }
    }

    fn get_naive_time(&self, c: &str) -> Result<time::Time, RowError> {
        match self
            .values
            .get(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            ColumnValue::Null => Err(RowError::UnexpectedNull(c.into())),
            ColumnValue::NaiveTime(t) => Ok(*t),
            _ => Err(Self::tc(c, "not a time")),
        }
    }

    fn get_naive_time_opt(&self, c: &str) -> Result<Option<time::Time>, RowError> {
        match self.values.get(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(ColumnValue::Null) => Ok(None),
            Some(ColumnValue::NaiveTime(t)) => Ok(Some(*t)),
            Some(_) => Err(Self::tc(c, "not a time")),
        }
    }

    fn get_uuid(&self, c: &str) -> Result<uuid::Uuid, RowError> {
        match self
            .values
            .get(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            ColumnValue::Null => Err(RowError::UnexpectedNull(c.into())),
            ColumnValue::Uuid(u) => Ok(*u),
            _ => Err(Self::tc(c, "not a uuid")),
        }
    }

    fn get_uuid_opt(&self, c: &str) -> Result<Option<uuid::Uuid>, RowError> {
        match self.values.get(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(ColumnValue::Null) => Ok(None),
            Some(ColumnValue::Uuid(u)) => Ok(Some(*u)),
            Some(_) => Err(Self::tc(c, "not a uuid")),
        }
    }

    fn get_json(&self, c: &str) -> Result<serde_json::Value, RowError> {
        let s = self.get_str(c)?;
        serde_json::from_str(s).map_err(|e| Self::tc(c, e.to_string()))
    }

    fn get_json_opt(&self, c: &str) -> Result<Option<serde_json::Value>, RowError> {
        match self.get_str_opt(c)? {
            None => Ok(None),
            Some(s) => serde_json::from_str(s)
                .map(Some)
                .map_err(|e| Self::tc(c, e.to_string())),
        }
    }

    fn get_decimal(&self, c: &str) -> Result<rust_decimal::Decimal, RowError> {
        match self
            .values
            .get(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            ColumnValue::Null => Err(RowError::UnexpectedNull(c.into())),
            ColumnValue::Decimal(s) => s
                .parse::<rust_decimal::Decimal>()
                .map_err(|e| Self::tc(c, e.to_string())),
            _ => Err(Self::tc(c, "not a decimal")),
        }
    }

    fn get_decimal_opt(&self, c: &str) -> Result<Option<rust_decimal::Decimal>, RowError> {
        match self.values.get(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(ColumnValue::Null) => Ok(None),
            Some(ColumnValue::Decimal(s)) => s
                .parse::<rust_decimal::Decimal>()
                .map(Some)
                .map_err(|e| Self::tc(c, e.to_string())),
            Some(_) => Err(Self::tc(c, "not a decimal")),
        }
    }
}

#[cfg(test)]
mod tests {
    // Row tests require integration testing with a real SQL Server database.
}
