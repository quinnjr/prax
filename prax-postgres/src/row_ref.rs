//! Bridge between `tokio_postgres::Row` and `prax_query::row::RowRef`.
//!
//! `RowRef` is defined in `prax-query` and `Row` is defined in `tokio-postgres`;
//! both are foreign to this crate, so Rust's orphan rules forbid a direct
//! `impl RowRef for Row`. We wrap the row in a `#[repr(transparent)]` newtype
//! (`PgRow`) and implement the trait on the wrapper.
//!
//! ## Dual API surface
//!
//! `PgRow` derefs to the wrapped `Row`, so callers can use either API:
//! * The generic `RowRef` interface (`pg_row.get_i32("id")`) — portable across
//!   drivers and what generated `FromRow` impls use.
//! * The native `tokio_postgres::Row` interface (`pg_row.try_get::<_, i32>("id")`)
//!   — full access to the driver's type system for columns `RowRef` does not
//!   model (arrays, range types, etc.).
//!
//! ## `rust_decimal` support
//!
//! `tokio-postgres` 0.7 ships no `with-rust_decimal-*` feature gate of its
//! own; instead the `rust_decimal` crate's `db-tokio-postgres` feature
//! (enabled in this crate's `Cargo.toml`) provides the `FromSql`/`ToSql`
//! impls bridging NUMERIC and `rust_decimal::Decimal`. `PgRow::get_decimal`
//! and `PgRow::get_decimal_opt` therefore decode NUMERIC columns directly
//! through the driver, the same way `decode_aggregate_cell` reads AVG()
//! results.

use std::error::Error as StdError;

use prax_query::row::{RowError, RowRef, into_row_error};
use tokio_postgres::Row;
use tokio_postgres::types::{FromSql, Kind, Type};

/// `FromSql` shim that accepts any column type and decodes its raw
/// bytes as UTF-8.
///
/// Used to read postgres `ENUM` columns into a Rust `String`, since
/// `&str: FromSql` only `accepts` TEXT/VARCHAR/BPCHAR/NAME/UNKNOWN
/// (plus a few citext-shaped names). User-defined enums encode as
/// raw UTF-8 on the wire — the same shape `text_from_sql` would
/// produce — so this just runs the bytes through `str::from_utf8`.
struct AnyText(String);

impl<'a> FromSql<'a> for AnyText {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        Ok(AnyText(std::str::from_utf8(raw)?.to_owned()))
    }
    fn accepts(_ty: &Type) -> bool {
        true
    }
}

/// `FromSql` shim decoding a TSVECTOR into the text PostgreSQL prints for
/// it: `'dog':1A,3 'walk':2`.
///
/// Its binary form is a count, then for each word its text, a zero byte, a
/// count and that many positions (the weight in the two highest bits).
struct SearchVectorText(String);

impl<'a> FromSql<'a> for SearchVectorText {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        fn take<'b>(raw: &mut &'b [u8], n: usize) -> Result<&'b [u8], &'static str> {
            let (taken, rest) = raw.split_at_checked(n).ok_or("a tsvector is cut short")?;
            *raw = rest;
            Ok(taken)
        }
        fn number(raw: &mut &[u8]) -> Result<u16, &'static str> {
            let bytes = take(raw, 2)?;
            Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
        }
        let mut raw = raw;
        let count = take(&mut raw, 4)?;
        let count = u32::from_be_bytes([count[0], count[1], count[2], count[3]]);
        let mut text = String::new();
        for i in 0..count {
            let end = raw.iter().position(|b| *b == 0);
            let word = take(&mut raw, end.ok_or("a tsvector is cut short")?)?;
            take(&mut raw, 1)?;
            let word = std::str::from_utf8(word)?;
            if i > 0 {
                text.push(' ');
            }
            let word = word.replace('\\', "\\\\").replace('\'', "''");
            text.push_str(&format!("'{word}'"));
            for n in 0..number(&mut raw)? {
                let position = number(&mut raw)?;
                let weight = ["", "C", "B", "A"][usize::from(position >> 14)];
                let separator = if n == 0 { ':' } else { ',' };
                text.push_str(&format!("{separator}{}{weight}", position & 0x3fff));
            }
        }
        Ok(SearchVectorText(text))
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::TS_VECTOR
    }
}

/// `FromSql` shim decoding TIMESTAMPTZ *and* TIMESTAMP into
/// `OffsetDateTime` (always UTC).
///
/// `time::OffsetDateTime: FromSql` only accepts TIMESTAMPTZ, but schemas
/// (Prisma's `DateTime` maps to `timestamp(3)`) often store UTC wall time
/// in `timestamp without time zone` columns that generated models declare
/// as `OffsetDateTime`. A TIMESTAMP value is read as UTC, matching how
/// `PgString` binds an `OffsetDateTime` to a TIMESTAMP parameter.
struct UtcDateTime(time::OffsetDateTime);

impl<'a> FromSql<'a> for UtcDateTime {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        if *ty == Type::TIMESTAMP {
            let naive = time::PrimitiveDateTime::from_sql(ty, raw)?;
            return Ok(UtcDateTime(naive.assume_utc()));
        }
        Ok(UtcDateTime(
            time::OffsetDateTime::from_sql(ty, raw)?.to_offset(time::UtcOffset::UTC),
        ))
    }
    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIMESTAMP || <time::OffsetDateTime as FromSql>::accepts(ty)
    }
}

/// `FromSql` shim used exclusively for null-probe logic.
///
/// `NullProbe` accepts every Postgres wire type and discards the bytes
/// entirely — we only care whether the column is NULL, not what the
/// value is. This avoids the UTF-8 conversion failure that `AnyText`
/// would incur on binary-encoded types (UUID, INTEGER, BYTEA, etc.)
/// when probing a non-null column.
///
/// `Option<NullProbe>` deserialises to `None` on NULL and `Some(NullProbe)`
/// on any non-null value regardless of the column's OID, making it the
/// correct type for `RowRef::is_null` overrides on drivers where the
/// default `get_str_opt` fallback would reject non-text columns.
struct NullProbe;

impl<'a> FromSql<'a> for NullProbe {
    fn from_sql(_ty: &Type, _raw: &'a [u8]) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        Ok(NullProbe)
    }
    fn accepts(_ty: &Type) -> bool {
        true
    }
}

/// Newtype wrapper around `tokio_postgres::Row` that implements
/// `prax_query::row::RowRef`.
///
/// The inner row is private; use [`PgRow::into_inner`] when ownership is
/// needed (e.g., forwarding to a tokio-postgres API that consumes `Row`).
/// For read-only access, the `Deref<Target = Row>` impl lets you call
/// any `Row` method directly.
#[repr(transparent)]
pub struct PgRow(Row);

impl PgRow {
    /// Move the wrapped `tokio_postgres::Row` out of this wrapper.
    pub fn into_inner(self) -> Row {
        self.0
    }
}

impl std::ops::Deref for PgRow {
    type Target = Row;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<Row> for PgRow {
    fn from(row: Row) -> Self {
        PgRow(row)
    }
}

impl RowRef for PgRow {
    fn get_i32(&self, c: &str) -> Result<i32, RowError> {
        into_row_error(c, self.try_get::<_, i32>(c))
    }
    fn get_i32_opt(&self, c: &str) -> Result<Option<i32>, RowError> {
        into_row_error(c, self.try_get::<_, Option<i32>>(c))
    }
    fn get_i64(&self, c: &str) -> Result<i64, RowError> {
        into_row_error(c, self.try_get::<_, i64>(c))
    }
    fn get_i64_opt(&self, c: &str) -> Result<Option<i64>, RowError> {
        into_row_error(c, self.try_get::<_, Option<i64>>(c))
    }
    fn get_f64(&self, c: &str) -> Result<f64, RowError> {
        into_row_error(c, self.try_get::<_, f64>(c))
    }
    fn get_f64_opt(&self, c: &str) -> Result<Option<f64>, RowError> {
        into_row_error(c, self.try_get::<_, Option<f64>>(c))
    }
    fn get_bool(&self, c: &str) -> Result<bool, RowError> {
        into_row_error(c, self.try_get::<_, bool>(c))
    }
    fn get_bool_opt(&self, c: &str) -> Result<Option<bool>, RowError> {
        into_row_error(c, self.try_get::<_, Option<bool>>(c))
    }
    fn get_str(&self, c: &str) -> Result<&str, RowError> {
        into_row_error(c, self.try_get::<_, &str>(c))
    }
    fn get_str_opt(&self, c: &str) -> Result<Option<&str>, RowError> {
        into_row_error(c, self.try_get::<_, Option<&str>>(c))
    }
    /// Override the trait default (which is `get_str + to_string`) so
    /// we can decode columns whose Postgres-side type is *not* TEXT but
    /// whose Rust-side codegen has emitted `pub field: String`:
    ///
    /// * `UUID` columns — emitted as `String` for Prisma `String @db.Uuid`
    ///   fields. We decode via `uuid::Uuid::from_sql` and stringify.
    /// * `TSVECTOR` columns — `String @db.TsVector` fields, as PostgreSQL
    ///   prints them (`SearchVectorText`).
    /// * User-defined `ENUM` columns — also emitted as `String` via
    ///   `FromColumn`'s `get_string` call (see codegen for `enum`
    ///   variants). We decode via `AnyText` since `&str: FromSql` does
    ///   not accept enum types.
    ///
    /// Without this override, the row decode fails with `"error
    /// deserializing column N"` and the whole query bubbles up a
    /// `[P6003] type conversion error`.
    ///
    /// A matching override on `get_string_opt` covers nullable variants.
    fn get_string(&self, c: &str) -> Result<String, RowError> {
        let columns = self.0.columns();
        if let Some(col) = columns.iter().find(|col| col.name() == c) {
            let ty = col.type_();
            if *ty == Type::UUID {
                return into_row_error(c, self.try_get::<_, ::uuid::Uuid>(c))
                    .map(|u| u.to_string());
            }
            if matches!(ty.kind(), Kind::Enum(_)) {
                return into_row_error(c, self.try_get::<_, AnyText>(c)).map(|t| t.0);
            }
            if *ty == Type::TS_VECTOR {
                return into_row_error(c, self.try_get::<_, SearchVectorText>(c)).map(|t| t.0);
            }
        }
        into_row_error(c, self.try_get::<_, &str>(c)).map(|s| s.to_string())
    }
    fn get_string_opt(&self, c: &str) -> Result<Option<String>, RowError> {
        let columns = self.0.columns();
        if let Some(col) = columns.iter().find(|col| col.name() == c) {
            let ty = col.type_();
            if *ty == Type::UUID {
                return into_row_error(c, self.try_get::<_, Option<::uuid::Uuid>>(c))
                    .map(|opt| opt.map(|u| u.to_string()));
            }
            if matches!(ty.kind(), Kind::Enum(_)) {
                return into_row_error(c, self.try_get::<_, Option<AnyText>>(c))
                    .map(|opt| opt.map(|t| t.0));
            }
            if *ty == Type::TS_VECTOR {
                return into_row_error(c, self.try_get::<_, Option<SearchVectorText>>(c))
                    .map(|opt| opt.map(|t| t.0));
            }
        }
        into_row_error(c, self.try_get::<_, Option<&str>>(c)).map(|opt| opt.map(|s| s.to_string()))
    }
    /// Override the trait default (which falls back to `get_str_opt`, and
    /// therefore fails for non-TEXT column types like INTEGER, UUID, etc.)
    /// with a type-agnostic null probe.
    ///
    /// `NullProbe: FromSql` accepts every Postgres wire type and discards
    /// the payload entirely, so `Option<NullProbe>` deserialises to `None`
    /// on NULL and `Some(NullProbe)` on any non-null value — regardless of
    /// the column's OID — without attempting any byte interpretation. This
    /// is exactly what the blanket `impl<T: FromColumn> FromColumn for
    /// Option<T>` needs to short-circuit nullable columns of any type.
    fn is_null(&self, c: &str) -> Result<bool, RowError> {
        into_row_error(c, self.try_get::<_, Option<NullProbe>>(c)).map(|opt| opt.is_none())
    }

    fn get_bytes(&self, c: &str) -> Result<&[u8], RowError> {
        into_row_error(c, self.try_get::<_, &[u8]>(c))
    }
    fn get_bytes_opt(&self, c: &str) -> Result<Option<&[u8]>, RowError> {
        into_row_error(c, self.try_get::<_, Option<&[u8]>>(c))
    }
    fn get_datetime_utc(&self, c: &str) -> Result<time::OffsetDateTime, RowError> {
        into_row_error(c, self.try_get::<_, UtcDateTime>(c).map(|v| v.0))
    }
    fn get_datetime_utc_opt(&self, c: &str) -> Result<Option<time::OffsetDateTime>, RowError> {
        into_row_error(
            c,
            self.try_get::<_, Option<UtcDateTime>>(c)
                .map(|v| v.map(|v| v.0)),
        )
    }
    fn get_naive_datetime(&self, c: &str) -> Result<time::PrimitiveDateTime, RowError> {
        into_row_error(c, self.try_get::<_, time::PrimitiveDateTime>(c))
    }
    fn get_naive_datetime_opt(&self, c: &str) -> Result<Option<time::PrimitiveDateTime>, RowError> {
        into_row_error(c, self.try_get::<_, Option<time::PrimitiveDateTime>>(c))
    }
    fn get_naive_date(&self, c: &str) -> Result<time::Date, RowError> {
        into_row_error(c, self.try_get::<_, time::Date>(c))
    }
    fn get_naive_date_opt(&self, c: &str) -> Result<Option<time::Date>, RowError> {
        into_row_error(c, self.try_get::<_, Option<time::Date>>(c))
    }
    fn get_naive_time(&self, c: &str) -> Result<time::Time, RowError> {
        into_row_error(c, self.try_get::<_, time::Time>(c))
    }
    fn get_naive_time_opt(&self, c: &str) -> Result<Option<time::Time>, RowError> {
        into_row_error(c, self.try_get::<_, Option<time::Time>>(c))
    }
    fn get_uuid(&self, c: &str) -> Result<uuid::Uuid, RowError> {
        into_row_error(c, self.try_get::<_, uuid::Uuid>(c))
    }
    fn get_uuid_opt(&self, c: &str) -> Result<Option<uuid::Uuid>, RowError> {
        into_row_error(c, self.try_get::<_, Option<uuid::Uuid>>(c))
    }
    fn get_json(&self, c: &str) -> Result<serde_json::Value, RowError> {
        into_row_error(c, self.try_get::<_, serde_json::Value>(c))
    }
    fn get_json_opt(&self, c: &str) -> Result<Option<serde_json::Value>, RowError> {
        into_row_error(c, self.try_get::<_, Option<serde_json::Value>>(c))
    }
    fn get_decimal(&self, c: &str) -> Result<rust_decimal::Decimal, RowError> {
        into_row_error(c, self.try_get::<_, rust_decimal::Decimal>(c))
    }
    fn get_decimal_opt(&self, c: &str) -> Result<Option<rust_decimal::Decimal>, RowError> {
        into_row_error(c, self.try_get::<_, Option<rust_decimal::Decimal>>(c))
    }
    /// `TEXT[]` / `VARCHAR[]` / `CHAR[]` / `NAME[]` columns. A NULL element
    /// inside the array is a decode error: `Vec<String>` has no slot for it.
    fn get_string_array(&self, c: &str) -> Result<Vec<String>, RowError> {
        into_row_error(c, self.try_get::<_, Vec<String>>(c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_postgres::types::ToSql;

    fn encode(value: &(dyn ToSql + Sync), ty: &Type) -> bytes::BytesMut {
        let mut buf = bytes::BytesMut::new();
        value.to_sql_checked(ty, &mut buf).unwrap();
        buf
    }

    #[test]
    fn utc_datetime_reads_timestamp_as_utc() {
        let naive = time::PrimitiveDateTime::new(
            time::macros::date!(2024 - 01 - 02),
            time::Time::from_hms_micro(3, 4, 5, 123_456).unwrap(),
        );
        let buf = encode(&naive, &Type::TIMESTAMP);
        let decoded = UtcDateTime::from_sql(&Type::TIMESTAMP, &buf).unwrap();
        assert_eq!(decoded.0, naive.assume_utc());
    }

    #[test]
    fn utc_datetime_reads_timestamptz_unchanged() {
        let at = time::OffsetDateTime::parse(
            "2024-01-02T03:04:05+02:00",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap()
        .to_offset(time::UtcOffset::UTC);
        let buf = encode(&at, &Type::TIMESTAMPTZ);
        let decoded = UtcDateTime::from_sql(&Type::TIMESTAMPTZ, &buf).unwrap();
        assert_eq!(decoded.0, at);
    }

    /// Bytes and text both PostgreSQL's own.
    #[test]
    fn a_search_vector_reads_as_postgres_prints_it() {
        let hex = "000000056127625c630000014009646f67000002c001c003697400000100047300\
                   0001000577616c6b000001c002";
        let raw: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let read = |raw: &[u8]| SearchVectorText::from_sql(&Type::TS_VECTOR, raw).map(|t| t.0);
        assert_eq!(
            read(&raw).unwrap(),
            r"'a''b\\c':9C 'dog':1A,3A 'it':4 's':5 'walk':2A"
        );
        assert_eq!(read(&[0, 0, 0, 0]).unwrap(), "");
        for cut in 0..raw.len() {
            assert!(read(&raw[..cut]).is_err(), "{cut}");
        }
    }

    #[test]
    fn utc_datetime_accepts_only_timestamp_types() {
        assert!(<UtcDateTime as FromSql>::accepts(&Type::TIMESTAMP));
        assert!(<UtcDateTime as FromSql>::accepts(&Type::TIMESTAMPTZ));
        assert!(!<UtcDateTime as FromSql>::accepts(&Type::DATE));
        assert!(!<UtcDateTime as FromSql>::accepts(&Type::TEXT));
    }
}
