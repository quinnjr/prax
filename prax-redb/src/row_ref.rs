//! Bridge between stored rows and `prax_query::row::RowRef`.

use std::sync::Arc;

use prax_query::row::{RowError, RowRef};
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use time::format_description::BorrowedFormatItem;
use time::format_description::well_known::Rfc3339;
use time::{Date, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

use crate::value::Value;

/// One result row.
pub struct RedbRowRef {
    columns: Arc<[String]>,
    values: Vec<Value>,
}

fn wrong_type(column: &str, message: impl Into<String>) -> RowError {
    RowError::TypeConversion {
        column: column.to_string(),
        message: message.into(),
    }
}

type Format = &'static [BorrowedFormatItem<'static>];

mod format {
    use super::Format;
    use time::macros::format_description;

    /// Accepted shapes, with and without fractional seconds.
    pub(super) const DATETIME: [Format; 4] = [
        format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond]"),
        format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]"),
        format_description!("[year]-[month]-[day] [hour]:[minute]:[second].[subsecond]"),
        format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"),
    ];
    pub(super) const DATE: Format = format_description!("[year]-[month]-[day]");
    pub(super) const TIME: [Format; 2] = [
        format_description!("[hour]:[minute]:[second].[subsecond]"),
        format_description!("[hour]:[minute]:[second]"),
    ];
}

impl RedbRowRef {
    pub(crate) fn new(columns: Arc<[String]>, values: Vec<Value>) -> Self {
        Self { columns, values }
    }

    fn value(&self, column: &str) -> Result<&Value, RowError> {
        self.columns
            .iter()
            .position(|c| c == column)
            .map(|i| &self.values[i])
            .ok_or_else(|| RowError::ColumnNotFound(column.to_string()))
    }

    /// Convert a non-null cell, `None` for NULL.
    fn read<'a, T>(
        &'a self,
        column: &str,
        wanted: &str,
        convert: impl FnOnce(&'a Value) -> Option<T>,
    ) -> Result<Option<T>, RowError> {
        match self.value(column)? {
            Value::Null => Ok(None),
            v => convert(v)
                .map(Some)
                .ok_or_else(|| wrong_type(column, format!("not {wanted}"))),
        }
    }

    /// Parse a text cell, `None` for NULL.
    fn parse<T>(
        &self,
        column: &str,
        wanted: &str,
        parse: impl FnOnce(&str) -> Option<T>,
    ) -> Result<Option<T>, RowError> {
        match self.get_str_opt(column)? {
            None => Ok(None),
            Some(s) => parse(s)
                .map(Some)
                .ok_or_else(|| wrong_type(column, format!("{s:?} is not {wanted}"))),
        }
    }
}

fn required<T>(column: &str, value: Option<T>) -> Result<T, RowError> {
    value.ok_or_else(|| RowError::UnexpectedNull(column.to_string()))
}

fn to_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        Value::Bool(b) => Some((*b).into()),
        Value::Decimal(d) if d.is_integer() => d.to_i64(),
        _ => None,
    }
}

/// Generates the required getter next to its optional one.
macro_rules! required_getters {
    ($($name:ident => $optional:ident -> $ty:ty;)*) => {
        $(fn $name(&self, column: &str) -> Result<$ty, RowError> {
            required(column, self.$optional(column)?)
        })*
    };
}

impl RowRef for RedbRowRef {
    required_getters! {
        get_i32 => get_i32_opt -> i32;
        get_i64 => get_i64_opt -> i64;
        get_f64 => get_f64_opt -> f64;
        get_bool => get_bool_opt -> bool;
        get_str => get_str_opt -> &str;
        get_bytes => get_bytes_opt -> &[u8];
        get_datetime_utc => get_datetime_utc_opt -> OffsetDateTime;
        get_naive_datetime => get_naive_datetime_opt -> PrimitiveDateTime;
        get_naive_date => get_naive_date_opt -> Date;
        get_naive_time => get_naive_time_opt -> Time;
        get_uuid => get_uuid_opt -> uuid::Uuid;
        get_json => get_json_opt -> serde_json::Value;
        get_decimal => get_decimal_opt -> Decimal;
    }

    fn get_i32_opt(&self, column: &str) -> Result<Option<i32>, RowError> {
        self.read(column, "a 32-bit integer", |v| {
            to_i64(v).and_then(|i| i32::try_from(i).ok())
        })
    }

    fn get_i64_opt(&self, column: &str) -> Result<Option<i64>, RowError> {
        self.read(column, "an integer", to_i64)
    }

    fn get_f64_opt(&self, column: &str) -> Result<Option<f64>, RowError> {
        self.read(column, "a number", |v| match v {
            Value::Real(f) => Some(*f),
            Value::Int(i) => Some(*i as f64),
            Value::Decimal(d) => d.to_f64(),
            _ => None,
        })
    }

    fn get_bool_opt(&self, column: &str) -> Result<Option<bool>, RowError> {
        self.read(column, "a boolean", |v| match v {
            Value::Bool(b) => Some(*b),
            Value::Int(i) => Some(*i != 0),
            _ => None,
        })
    }

    fn get_str_opt(&self, column: &str) -> Result<Option<&str>, RowError> {
        self.read(column, "text", |v| match v {
            Value::Text(s) => Some(s.as_str()),
            _ => None,
        })
    }

    fn get_bytes_opt(&self, column: &str) -> Result<Option<&[u8]>, RowError> {
        self.read(column, "bytes", |v| match v {
            Value::Blob(b) => Some(b.as_slice()),
            Value::Text(s) => Some(s.as_bytes()),
            _ => None,
        })
    }

    fn get_datetime_utc_opt(&self, column: &str) -> Result<Option<OffsetDateTime>, RowError> {
        self.parse(column, "an RFC 3339 date and time", |s| {
            let parsed = OffsetDateTime::parse(s, &Rfc3339).ok()?;
            Some(parsed.to_offset(UtcOffset::UTC))
        })
    }

    fn get_naive_datetime_opt(&self, column: &str) -> Result<Option<PrimitiveDateTime>, RowError> {
        self.parse(column, "a date and time", |s| {
            if let Ok(dt) = OffsetDateTime::parse(s, &Rfc3339) {
                let utc = dt.to_offset(UtcOffset::UTC);
                return Some(PrimitiveDateTime::new(utc.date(), utc.time()));
            }
            format::DATETIME
                .iter()
                .find_map(|f| PrimitiveDateTime::parse(s, f).ok())
        })
    }

    fn get_naive_date_opt(&self, column: &str) -> Result<Option<Date>, RowError> {
        self.parse(column, "a date", |s| Date::parse(s, format::DATE).ok())
    }

    fn get_naive_time_opt(&self, column: &str) -> Result<Option<Time>, RowError> {
        self.parse(column, "a time", |s| {
            format::TIME.iter().find_map(|f| Time::parse(s, f).ok())
        })
    }

    fn get_uuid_opt(&self, column: &str) -> Result<Option<uuid::Uuid>, RowError> {
        self.parse(column, "a UUID", |s| s.parse().ok())
    }

    fn get_json_opt(&self, column: &str) -> Result<Option<serde_json::Value>, RowError> {
        self.read(column, "JSON", |v| match v {
            Value::Json(j) => Some(j.clone()),
            Value::Text(s) => serde_json::from_str(s).ok(),
            _ => None,
        })
    }

    fn get_decimal_opt(&self, column: &str) -> Result<Option<Decimal>, RowError> {
        self.read(column, "a decimal", |v| match v {
            Value::Decimal(d) => Some(*d),
            Value::Int(i) => Some((*i).into()),
            Value::Real(f) => Decimal::from_f64(*f),
            Value::Text(s) => s.parse().ok(),
            _ => None,
        })
    }

    fn get_vector(&self, column: &str) -> Result<Vec<f32>, RowError> {
        let json = self.get_json(column)?;
        serde_json::from_value(json).map_err(|e| wrong_type(column, e.to_string()))
    }

    fn get_string_array(&self, column: &str) -> Result<Vec<String>, RowError> {
        let json = self.get_json(column)?;
        serde_json::from_value(json).map_err(|e| wrong_type(column, e.to_string()))
    }

    fn is_null(&self, column: &str) -> Result<bool, RowError> {
        self.value(column).map(Value::is_null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(value: Value) -> RedbRowRef {
        RedbRowRef::new(vec!["c".to_string()].into(), vec![value])
    }

    fn text(s: &str) -> RedbRowRef {
        row(Value::Text(s.into()))
    }

    #[test]
    fn numbers_are_range_checked() {
        assert_eq!(row(Value::Int(7)).get_i32("c").unwrap(), 7);
        assert!(row(Value::Int(i64::MAX)).get_i32("c").is_err());
        assert_eq!(row(Value::Int(7)).get_f64("c").unwrap(), 7.0);
        assert!(row(Value::Real(1.5)).get_i64("c").is_err());
        assert!(row(Value::Bool(true)).get_bool("c").unwrap());
    }

    #[test]
    fn null_and_missing_are_distinct() {
        let r = row(Value::Null);
        assert!(r.is_null("c").unwrap());
        assert_eq!(r.get_str_opt("c").unwrap(), None);
        assert!(matches!(r.get_i64("c"), Err(RowError::UnexpectedNull(_))));
        assert!(matches!(
            r.get_i64_opt("other"),
            Err(RowError::ColumnNotFound(_))
        ));
    }

    /// Values are bound as text by `FilterValue`; they must read back equal.
    #[test]
    fn text_backed_types_round_trip() {
        use prax_query::filter::FilterValue;
        let stored = |v: FilterValue| row(v.into());

        let at = time::macros::datetime!(2026-01-02 03:04:05.678901 UTC);
        assert_eq!(stored(at.into()).get_datetime_utc("c").unwrap(), at);
        let naive = time::macros::datetime!(2026-01-02 03:04:05);
        assert_eq!(stored(naive.into()).get_naive_datetime("c").unwrap(), naive);
        assert_eq!(
            stored(naive.date().into()).get_naive_date("c").unwrap(),
            naive.date()
        );
        assert_eq!(
            stored(naive.time().into()).get_naive_time("c").unwrap(),
            naive.time()
        );
        let id = uuid::Uuid::new_v4();
        assert_eq!(stored(id.into()).get_uuid("c").unwrap(), id);
        let price: Decimal = "12.50".parse().unwrap();
        assert_eq!(stored(price.into()).get_decimal("c").unwrap(), price);
        let tags = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            stored(tags.clone().into()).get_string_array("c").unwrap(),
            tags
        );
        assert!(text("nope").get_uuid("c").is_err());
    }
}
