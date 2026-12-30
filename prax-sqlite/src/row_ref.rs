//! Bridge between rusqlite rows and prax_query::row::RowRef.

use prax_query::row::{RowError, RowRef};
use rusqlite::Row;
use rusqlite::types::{Value, ValueRef};

/// Format descriptors for parsing SQLite text temporal columns. SQLite
/// stores dates/times as text in several shapes; `time` has no
/// variable-precision `%.f`, so we try fixed descriptors in sequence,
/// with and without a fractional-seconds component (the `[subsecond]`
/// component consumes however many fractional digits are present).
mod fmt {
    use time::format_description::BorrowedFormatItem;
    use time::macros::format_description;

    /// Naive datetime descriptors, tried in order.
    pub(super) const NAIVE_DATETIME: &[&[BorrowedFormatItem<'_>]] = &[
        format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond]"),
        format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]"),
        format_description!("[year]-[month]-[day] [hour]:[minute]:[second].[subsecond]"),
        format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"),
    ];
    /// `YYYY-MM-DD` date descriptor.
    pub(super) const DATE: &[BorrowedFormatItem<'_>] = format_description!("[year]-[month]-[day]");
    /// Time-of-day descriptors, tried in order.
    pub(super) const TIME: &[&[BorrowedFormatItem<'_>]] = &[
        format_description!("[hour]:[minute]:[second].[subsecond]"),
        format_description!("[hour]:[minute]:[second]"),
    ];
}

pub struct SqliteRowRef {
    values: Vec<(Box<str>, Value)>,
}

impl SqliteRowRef {
    pub fn from_rusqlite(row: &Row<'_>) -> Result<Self, RowError> {
        let stmt = row.as_ref();
        let mut values = Vec::with_capacity(stmt.column_count());
        for i in 0..stmt.column_count() {
            let name = stmt
                .column_name(i)
                .map_err(|e| RowError::TypeConversion {
                    column: i.to_string(),
                    message: e.to_string(),
                })?
                .to_string();
            let v: Value = match row.get_ref(i).map_err(|e| RowError::TypeConversion {
                column: name.clone(),
                message: e.to_string(),
            })? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(i) => Value::Integer(i),
                ValueRef::Real(f) => Value::Real(f),
                ValueRef::Text(b) => Value::Text(String::from_utf8_lossy(b).into_owned()),
                ValueRef::Blob(b) => Value::Blob(b.to_vec()),
            };
            values.push((name.into_boxed_str(), v));
        }
        Ok(Self { values })
    }

    /// Look up a column value by name via linear scan (column counts are small).
    fn value(&self, column: &str) -> Option<&Value> {
        self.values
            .iter()
            .find(|(name, _)| name.as_ref() == column)
            .map(|(_, v)| v)
    }

    fn tc(column: &str, msg: impl Into<String>) -> RowError {
        RowError::TypeConversion {
            column: column.into(),
            message: msg.into(),
        }
    }
}

impl RowRef for SqliteRowRef {
    fn get_i32(&self, c: &str) -> Result<i32, RowError> {
        match self
            .value(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            Value::Integer(i) => i32::try_from(*i).map_err(|_| Self::tc(c, "i64 overflow")),
            Value::Null => Err(RowError::UnexpectedNull(c.into())),
            _ => Err(Self::tc(c, "not an integer")),
        }
    }
    fn get_i32_opt(&self, c: &str) -> Result<Option<i32>, RowError> {
        match self.value(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(Value::Null) => Ok(None),
            Some(Value::Integer(i)) => i32::try_from(*i)
                .map(Some)
                .map_err(|_| Self::tc(c, "overflow")),
            Some(_) => Err(Self::tc(c, "not an integer")),
        }
    }
    fn get_i64(&self, c: &str) -> Result<i64, RowError> {
        match self
            .value(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            Value::Integer(i) => Ok(*i),
            Value::Null => Err(RowError::UnexpectedNull(c.into())),
            _ => Err(Self::tc(c, "not an integer")),
        }
    }
    fn get_i64_opt(&self, c: &str) -> Result<Option<i64>, RowError> {
        match self.value(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(Value::Null) => Ok(None),
            Some(Value::Integer(i)) => Ok(Some(*i)),
            Some(_) => Err(Self::tc(c, "not an integer")),
        }
    }
    fn get_f64(&self, c: &str) -> Result<f64, RowError> {
        match self
            .value(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            Value::Real(f) => Ok(*f),
            Value::Integer(i) => Ok(*i as f64),
            Value::Null => Err(RowError::UnexpectedNull(c.into())),
            _ => Err(Self::tc(c, "not a number")),
        }
    }
    fn get_f64_opt(&self, c: &str) -> Result<Option<f64>, RowError> {
        match self.value(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(Value::Null) => Ok(None),
            Some(Value::Real(f)) => Ok(Some(*f)),
            Some(Value::Integer(i)) => Ok(Some(*i as f64)),
            Some(_) => Err(Self::tc(c, "not a number")),
        }
    }
    fn get_bool(&self, c: &str) -> Result<bool, RowError> {
        self.get_i64(c).map(|i| i != 0)
    }
    fn get_bool_opt(&self, c: &str) -> Result<Option<bool>, RowError> {
        self.get_i64_opt(c).map(|o| o.map(|i| i != 0))
    }
    fn get_str(&self, c: &str) -> Result<&str, RowError> {
        match self
            .value(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            Value::Text(s) => Ok(s.as_str()),
            Value::Null => Err(RowError::UnexpectedNull(c.into())),
            _ => Err(Self::tc(c, "not text")),
        }
    }
    fn get_str_opt(&self, c: &str) -> Result<Option<&str>, RowError> {
        match self.value(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(Value::Null) => Ok(None),
            Some(Value::Text(s)) => Ok(Some(s.as_str())),
            Some(_) => Err(Self::tc(c, "not text")),
        }
    }
    fn get_bytes(&self, c: &str) -> Result<&[u8], RowError> {
        match self
            .value(c)
            .ok_or_else(|| RowError::ColumnNotFound(c.into()))?
        {
            Value::Blob(b) => Ok(b.as_slice()),
            Value::Text(s) => Ok(s.as_bytes()),
            Value::Null => Err(RowError::UnexpectedNull(c.into())),
            _ => Err(Self::tc(c, "not blob")),
        }
    }
    fn get_bytes_opt(&self, c: &str) -> Result<Option<&[u8]>, RowError> {
        match self.value(c) {
            None => Err(RowError::ColumnNotFound(c.into())),
            Some(Value::Null) => Ok(None),
            Some(Value::Blob(b)) => Ok(Some(b.as_slice())),
            Some(Value::Text(s)) => Ok(Some(s.as_bytes())),
            Some(_) => Err(Self::tc(c, "not blob")),
        }
    }
    fn get_datetime_utc(&self, c: &str) -> Result<time::OffsetDateTime, RowError> {
        let s = self.get_str(c)?;
        time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
            .map(|d| d.to_offset(time::UtcOffset::UTC))
            .map_err(|e| Self::tc(c, e.to_string()))
    }
    fn get_datetime_utc_opt(&self, c: &str) -> Result<Option<time::OffsetDateTime>, RowError> {
        match self.get_str_opt(c)? {
            None => Ok(None),
            Some(s) => {
                time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
                    .map(|d| Some(d.to_offset(time::UtcOffset::UTC)))
                    .map_err(|e| Self::tc(c, e.to_string()))
            }
        }
    }
    fn get_naive_datetime(&self, c: &str) -> Result<time::PrimitiveDateTime, RowError> {
        let s = self.get_str(c)?;
        // Accept RFC3339 (strip tz to naive UTC) OR naive
        // "YYYY-MM-DD HH:MM:SS[.fff]" / "YYYY-MM-DDTHH:MM:SS[.fff]" formats.
        if let Ok(dt) =
            time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        {
            let utc = dt.to_offset(time::UtcOffset::UTC);
            return Ok(time::PrimitiveDateTime::new(utc.date(), utc.time()));
        }
        for desc in fmt::NAIVE_DATETIME {
            if let Ok(dt) = time::PrimitiveDateTime::parse(s, desc) {
                return Ok(dt);
            }
        }
        Err(Self::tc(
            c,
            format!("unrecognized naive datetime format: {s}"),
        ))
    }
    fn get_naive_datetime_opt(&self, c: &str) -> Result<Option<time::PrimitiveDateTime>, RowError> {
        match self.get_str_opt(c)? {
            None => Ok(None),
            Some(_) => self.get_naive_datetime(c).map(Some),
        }
    }
    fn get_naive_date(&self, c: &str) -> Result<time::Date, RowError> {
        let s = self.get_str(c)?;
        time::Date::parse(s, fmt::DATE).map_err(|e| Self::tc(c, e.to_string()))
    }
    fn get_naive_date_opt(&self, c: &str) -> Result<Option<time::Date>, RowError> {
        match self.get_str_opt(c)? {
            None => Ok(None),
            Some(s) => time::Date::parse(s, fmt::DATE)
                .map(Some)
                .map_err(|e| Self::tc(c, e.to_string())),
        }
    }
    fn get_naive_time(&self, c: &str) -> Result<time::Time, RowError> {
        let s = self.get_str(c)?;
        for desc in fmt::TIME {
            if let Ok(t) = time::Time::parse(s, desc) {
                return Ok(t);
            }
        }
        Err(Self::tc(c, format!("unrecognized naive time format: {s}")))
    }
    fn get_naive_time_opt(&self, c: &str) -> Result<Option<time::Time>, RowError> {
        match self.get_str_opt(c)? {
            None => Ok(None),
            Some(_) => self.get_naive_time(c).map(Some),
        }
    }
    fn get_uuid(&self, c: &str) -> Result<uuid::Uuid, RowError> {
        uuid::Uuid::parse_str(self.get_str(c)?).map_err(|e| Self::tc(c, e.to_string()))
    }
    fn get_uuid_opt(&self, c: &str) -> Result<Option<uuid::Uuid>, RowError> {
        match self.get_str_opt(c)? {
            None => Ok(None),
            Some(s) => uuid::Uuid::parse_str(s)
                .map(Some)
                .map_err(|e| Self::tc(c, e.to_string())),
        }
    }
    fn get_json(&self, c: &str) -> Result<serde_json::Value, RowError> {
        serde_json::from_str(self.get_str(c)?).map_err(|e| Self::tc(c, e.to_string()))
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
        self.get_str(c)?
            .parse::<rust_decimal::Decimal>()
            .map_err(|e| Self::tc(c, e.to_string()))
    }
    fn get_decimal_opt(&self, c: &str) -> Result<Option<rust_decimal::Decimal>, RowError> {
        match self.get_str_opt(c)? {
            None => Ok(None),
            Some(s) => s
                .parse::<rust_decimal::Decimal>()
                .map(Some)
                .map_err(|e| Self::tc(c, e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn materializes_row_from_rusqlite() {
        let conn = Connection::open_in_memory().unwrap();
        let mut stmt = conn.prepare("SELECT 42 AS n, 'hello' AS s").unwrap();
        let mut rows = stmt.query([]).unwrap();
        let row = rows.next().unwrap().unwrap();
        let r = SqliteRowRef::from_rusqlite(row).unwrap();
        assert_eq!(r.get_i32("n").unwrap(), 42);
        assert_eq!(r.get_str("s").unwrap(), "hello");
    }

    /// A nullable column of any type is read, not only text.
    #[test]
    fn reads_nullable_columns_that_are_not_text() {
        use prax_query::row::FromColumn;
        let conn = Connection::open_in_memory().unwrap();
        let mut stmt = conn
            .prepare("SELECT 42 AS n, 1.5 AS f, NULL AS none")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        let row = rows.next().unwrap().unwrap();
        let r = SqliteRowRef::from_rusqlite(row).unwrap();
        assert_eq!(Option::<i32>::from_column(&r, "n").unwrap(), Some(42));
        assert_eq!(Option::<f64>::from_column(&r, "f").unwrap(), Some(1.5));
        assert_eq!(Option::<i64>::from_column(&r, "none").unwrap(), None);
        assert!(Option::<i64>::from_column(&r, "missing").is_err());
    }

    #[test]
    fn materializes_naive_temporal_values() {
        let conn = Connection::open_in_memory().unwrap();
        let mut stmt = conn
            .prepare("SELECT '2026-04-27T15:30:45' AS dt, '2026-04-27' AS d, '15:30:45' AS t")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        let row = rows.next().unwrap().unwrap();
        let r = SqliteRowRef::from_rusqlite(row).unwrap();
        assert_eq!(
            r.get_naive_datetime("dt").unwrap(),
            time::macros::datetime!(2026 - 04 - 27 15:30:45)
        );
        assert_eq!(
            r.get_naive_date("d").unwrap(),
            time::macros::date!(2026 - 04 - 27)
        );
        assert_eq!(
            r.get_naive_time("t").unwrap(),
            time::macros::time!(15:30:45)
        );
    }

    #[test]
    fn opt_methods_distinguish_missing_column_from_null() {
        let conn = Connection::open_in_memory().unwrap();
        let mut stmt = conn
            .prepare("SELECT 42 AS present, NULL AS nulled")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        let row = rows.next().unwrap().unwrap();
        let r = SqliteRowRef::from_rusqlite(row).unwrap();

        // Present column with a value → Ok(Some(_)).
        assert_eq!(r.get_i32_opt("present").unwrap(), Some(42));

        // Present column whose value is NULL → Ok(None).
        assert_eq!(r.get_i32_opt("nulled").unwrap(), None);

        // Absent column (typo / not in the SELECT list) → Err(ColumnNotFound).
        let err = r.get_i32_opt("missing").unwrap_err();
        assert!(
            matches!(err, RowError::ColumnNotFound(ref col) if col == "missing"),
            "expected ColumnNotFound for absent column, got {err:?}",
        );
    }
}
