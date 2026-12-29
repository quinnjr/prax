//! Zero-copy row deserialization traits and utilities.
//!
//! This module provides traits for efficient row deserialization that minimizes
//! memory allocations by borrowing data directly from the database row.
//!
//! # Zero-Copy Deserialization
//!
//! The `FromRowRef` trait enables zero-copy deserialization for types that can
//! borrow string data directly from the row:
//!
//! ```rust,ignore
//! use prax_query::row::{FromRowRef, RowRef};
//!
//! struct UserRef<'a> {
//!     id: i32,
//!     email: &'a str,  // Borrowed from row
//!     name: Option<&'a str>,
//! }
//!
//! impl<'a> FromRowRef<'a> for UserRef<'a> {
//!     fn from_row_ref(row: &'a impl RowRef) -> Result<Self, RowError> {
//!         Ok(Self {
//!             id: row.get("id")?,
//!             email: row.get_str("email")?,
//!             name: row.get_str_opt("name")?,
//!         })
//!     }
//! }
//! ```
//!
//! # Performance
//!
//! Zero-copy deserialization can significantly reduce allocations:
//! - String fields borrow directly from row buffer (no allocation)
//! - Integer/float fields are copied (no difference)
//! - Optional fields return `Option<&'a str>` instead of `Option<String>`

use std::borrow::Cow;
use std::fmt;

/// Error type for row deserialization.
#[derive(Debug, Clone)]
pub enum RowError {
    /// Column not found.
    ColumnNotFound(String),
    /// Type conversion error.
    TypeConversion { column: String, message: String },
    /// Null value in non-nullable column.
    UnexpectedNull(String),
}

impl fmt::Display for RowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ColumnNotFound(col) => write!(f, "column '{}' not found", col),
            Self::TypeConversion { column, message } => {
                write!(f, "type conversion error for '{}': {}", column, message)
            }
            Self::UnexpectedNull(col) => write!(f, "unexpected null in column '{}'", col),
        }
    }
}

impl std::error::Error for RowError {}

/// A database row that supports zero-copy access.
///
/// This trait is implemented by database-specific row types to enable
/// efficient data extraction without unnecessary copying.
pub trait RowRef {
    /// Get an integer column value.
    fn get_i32(&self, column: &str) -> Result<i32, RowError>;

    /// Get an optional integer column value.
    fn get_i32_opt(&self, column: &str) -> Result<Option<i32>, RowError>;

    /// Get a 64-bit integer column value.
    fn get_i64(&self, column: &str) -> Result<i64, RowError>;

    /// Get an optional 64-bit integer column value.
    fn get_i64_opt(&self, column: &str) -> Result<Option<i64>, RowError>;

    /// Get a float column value.
    fn get_f64(&self, column: &str) -> Result<f64, RowError>;

    /// Get an optional float column value.
    fn get_f64_opt(&self, column: &str) -> Result<Option<f64>, RowError>;

    /// Get a boolean column value.
    fn get_bool(&self, column: &str) -> Result<bool, RowError>;

    /// Get an optional boolean column value.
    fn get_bool_opt(&self, column: &str) -> Result<Option<bool>, RowError>;

    /// Get a string column value as a borrowed reference (zero-copy).
    ///
    /// This is the key method for zero-copy deserialization. The returned
    /// string slice borrows directly from the row's internal buffer.
    fn get_str(&self, column: &str) -> Result<&str, RowError>;

    /// Get an optional string column value as a borrowed reference.
    fn get_str_opt(&self, column: &str) -> Result<Option<&str>, RowError>;

    /// Get a string column value as owned (for cases where ownership is needed).
    fn get_string(&self, column: &str) -> Result<String, RowError> {
        self.get_str(column).map(|s| s.to_string())
    }

    /// Get an optional string as owned.
    fn get_string_opt(&self, column: &str) -> Result<Option<String>, RowError> {
        self.get_str_opt(column)
            .map(|opt| opt.map(|s| s.to_string()))
    }

    /// Get a bytes column value as a borrowed reference (zero-copy).
    fn get_bytes(&self, column: &str) -> Result<&[u8], RowError>;

    /// Get optional bytes as borrowed reference.
    fn get_bytes_opt(&self, column: &str) -> Result<Option<&[u8]>, RowError>;

    /// Get column value as a Cow, borrowing when possible.
    fn get_cow_str(&self, column: &str) -> Result<Cow<'_, str>, RowError> {
        self.get_str(column).map(Cow::Borrowed)
    }

    fn get_datetime_utc(&self, column: &str) -> Result<time::OffsetDateTime, RowError> {
        Err(unsupported_get(column, "datetime_utc"))
    }
    fn get_datetime_utc_opt(&self, column: &str) -> Result<Option<time::OffsetDateTime>, RowError> {
        Err(unsupported_get(column, "datetime_utc_opt"))
    }
    fn get_naive_datetime(&self, column: &str) -> Result<time::PrimitiveDateTime, RowError> {
        Err(unsupported_get(column, "naive_datetime"))
    }
    fn get_naive_datetime_opt(
        &self,
        column: &str,
    ) -> Result<Option<time::PrimitiveDateTime>, RowError> {
        Err(unsupported_get(column, "naive_datetime_opt"))
    }
    fn get_naive_date(&self, column: &str) -> Result<time::Date, RowError> {
        Err(unsupported_get(column, "naive_date"))
    }
    fn get_naive_date_opt(&self, column: &str) -> Result<Option<time::Date>, RowError> {
        Err(unsupported_get(column, "naive_date_opt"))
    }
    fn get_naive_time(&self, column: &str) -> Result<time::Time, RowError> {
        Err(unsupported_get(column, "naive_time"))
    }
    fn get_naive_time_opt(&self, column: &str) -> Result<Option<time::Time>, RowError> {
        Err(unsupported_get(column, "naive_time_opt"))
    }
    fn get_uuid(&self, column: &str) -> Result<uuid::Uuid, RowError> {
        Err(unsupported_get(column, "uuid"))
    }
    fn get_uuid_opt(&self, column: &str) -> Result<Option<uuid::Uuid>, RowError> {
        Err(unsupported_get(column, "uuid_opt"))
    }
    fn get_json(&self, column: &str) -> Result<serde_json::Value, RowError> {
        Err(unsupported_get(column, "json"))
    }
    fn get_json_opt(&self, column: &str) -> Result<Option<serde_json::Value>, RowError> {
        Err(unsupported_get(column, "json_opt"))
    }
    fn get_decimal(&self, column: &str) -> Result<rust_decimal::Decimal, RowError> {
        Err(unsupported_get(column, "decimal"))
    }
    fn get_decimal_opt(&self, column: &str) -> Result<Option<rust_decimal::Decimal>, RowError> {
        Err(unsupported_get(column, "decimal_opt"))
    }

    /// Get a pgvector column as a dense `Vec<f32>`.
    ///
    /// Default impl errors with `unsupported_get`; `prax-postgres`
    /// overrides this on its `RowRef` impl to decode the on-wire
    /// pgvector representation. Used by the blanket
    /// `FromColumn for Vec<f32>` impl below so schema-generated
    /// structs with a `Vector(N)` field compile out of the box.
    fn get_vector(&self, column: &str) -> Result<Vec<f32>, RowError> {
        Err(unsupported_get(column, "vector"))
    }

    /// Get a text-array column (`TEXT[]`, `VARCHAR[]`, ...) as `Vec<String>`.
    ///
    /// Default impl errors with `unsupported_get`; drivers with native
    /// array support (`prax-postgres`) override it. Used by
    /// `FromColumn for Vec<String>`, which is what schema-generated
    /// structs use for `String[]` scalar-list fields.
    fn get_string_array(&self, column: &str) -> Result<Vec<String>, RowError> {
        Err(unsupported_get(column, "string_array"))
    }

    /// Check whether the named column is NULL in this row.
    ///
    /// The default implementation delegates to `get_str_opt` — every
    /// driver backend already implements that one. Drivers with a
    /// faster null probe (e.g. postgres's `row.try_get::<_, Option<&str>>`
    /// avoids a full string allocation) can override this method.
    ///
    /// Used by the blanket `impl<T: FromColumn> FromColumn for Option<T>`
    /// to dispatch between a nullable decode and the inner type's
    /// non-null decode, so user-defined enums and other custom types
    /// can round-trip through a nullable column without needing a
    /// bespoke `FromColumn for Option<MyEnum>` (which the orphan rule
    /// would forbid the consumer crate from writing).
    fn is_null(&self, column: &str) -> Result<bool, RowError> {
        match self.get_str_opt(column) {
            // A value, only not one that reads as text.
            Err(RowError::TypeConversion { .. }) => Ok(false),
            text => text.map(|opt| opt.is_none()),
        }
    }
}

/// Build a default `TypeConversion` error for a `RowRef::get_*` method that a
/// driver has not overridden. Keeps the error phrasing identical across every
/// extended getter so a debug log like `"uuid not supported by this row type"`
/// always looks the same no matter which getter a model hit.
fn unsupported_get(column: &str, getter: &str) -> RowError {
    RowError::TypeConversion {
        column: column.to_string(),
        message: format!("{getter} not supported by this row type"),
    }
}

/// Map a driver-level error into a `RowError::TypeConversion` tagged with the
/// column the caller asked for. Shared by every driver's `RowRef` bridge so
/// the diagnostic message shape is identical across Postgres, SQLite, MySQL,
/// and MSSQL. The happy path is an unchanged `Ok(value)`.
pub fn into_row_error<T, E: std::fmt::Display>(
    column: &str,
    res: Result<T, E>,
) -> Result<T, RowError> {
    res.map_err(|e| RowError::TypeConversion {
        column: column.to_string(),
        message: e.to_string(),
    })
}

/// Trait for types that can be deserialized from a row reference (zero-copy).
///
/// This trait uses lifetimes to enable borrowing string data directly
/// from the row, avoiding allocations.
pub trait FromRowRef<'a>: Sized {
    /// Deserialize from a row reference.
    fn from_row_ref(row: &'a impl RowRef) -> Result<Self, RowError>;
}

/// Trait for types that can be deserialized from a row (owning).
///
/// This is the traditional deserialization trait that takes ownership
/// of all data.
pub trait FromRow: Sized {
    /// Deserialize from a row.
    fn from_row(row: &impl RowRef) -> Result<Self, RowError>;
}

// Blanket implementation: any FromRow can be used with any row
impl<T: FromRow> FromRowRef<'_> for T {
    fn from_row_ref(row: &impl RowRef) -> Result<Self, RowError> {
        T::from_row(row)
    }
}

/// A row iterator that yields zero-copy deserialized values.
pub struct RowRefIter<'a, R: RowRef, T: FromRowRef<'a>> {
    rows: std::slice::Iter<'a, R>,
    _marker: std::marker::PhantomData<T>,
}

impl<'a, R: RowRef, T: FromRowRef<'a>> RowRefIter<'a, R, T> {
    /// Create a new row iterator.
    pub fn new(rows: &'a [R]) -> Self {
        Self {
            rows: rows.iter(),
            _marker: std::marker::PhantomData,
        }
    }
}

impl<'a, R: RowRef, T: FromRowRef<'a>> Iterator for RowRefIter<'a, R, T> {
    type Item = Result<T, RowError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.rows.next().map(|row| T::from_row_ref(row))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.rows.size_hint()
    }
}

impl<'a, R: RowRef, T: FromRowRef<'a>> ExactSizeIterator for RowRefIter<'a, R, T> {}

/// A collected result that can either borrow or own data.
///
/// This is useful for caching query results while still supporting
/// zero-copy deserialization for fresh queries.
#[derive(Debug, Clone)]
pub enum RowData<'a> {
    /// Borrowed string data.
    Borrowed(&'a str),
    /// Owned string data.
    Owned(String),
}

impl<'a> RowData<'a> {
    /// Get the string value.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(s) => s,
            Self::Owned(s) => s,
        }
    }

    /// Convert to owned data.
    pub fn into_owned(self) -> String {
        match self {
            Self::Borrowed(s) => s.to_string(),
            Self::Owned(s) => s,
        }
    }

    /// Create borrowed data.
    pub const fn borrowed(s: &'a str) -> Self {
        Self::Borrowed(s)
    }

    /// Create owned data.
    pub fn owned(s: impl Into<String>) -> Self {
        Self::Owned(s.into())
    }
}

impl<'a> From<&'a str> for RowData<'a> {
    fn from(s: &'a str) -> Self {
        Self::Borrowed(s)
    }
}

impl From<String> for RowData<'static> {
    fn from(s: String) -> Self {
        Self::Owned(s)
    }
}

impl<'a> AsRef<str> for RowData<'a> {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

/// Macro to implement FromRow for simple structs.
///
/// This generates efficient deserialization code that minimizes allocations.
///
/// # Example
///
/// ```rust,ignore
/// use prax_query::impl_from_row;
///
/// struct User {
///     id: i32,
///     email: String,
///     name: Option<String>,
/// }
///
/// impl_from_row!(User {
///     id: i32,
///     email: String,
///     name: Option<String>,
/// });
/// ```
#[macro_export]
macro_rules! impl_from_row {
    ($type:ident { $($field:ident : i32),* $(,)? }) => {
        impl $crate::row::FromRow for $type {
            fn from_row(row: &impl $crate::row::RowRef) -> Result<Self, $crate::row::RowError> {
                Ok(Self {
                    $(
                        $field: row.get_i32(stringify!($field))?,
                    )*
                })
            }
        }
    };
    ($type:ident { $($field:ident : $field_type:ty),* $(,)? }) => {
        impl $crate::row::FromRow for $type {
            fn from_row(row: &impl $crate::row::RowRef) -> Result<Self, $crate::row::RowError> {
                Ok(Self {
                    $(
                        $field: $crate::row::_get_typed_value::<$field_type>(row, stringify!($field))?,
                    )*
                })
            }
        }
    };
}

/// Helper function for the impl_from_row macro.
#[doc(hidden)]
pub fn _get_typed_value<T: FromColumn>(row: &impl RowRef, column: &str) -> Result<T, RowError> {
    T::from_column(row, column)
}

/// Trait for types that can be extracted from a column.
pub trait FromColumn: Sized {
    /// Extract value from a row column.
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError>;
}

impl FromColumn for i32 {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_i32(column)
    }
}

/// Decodes through the `i32` getter (INT4 columns on Postgres; SMALLINT is
/// not supported) and range-checks the value into `u8`.
impl FromColumn for u8 {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        let v = row.get_i32(column)?;
        u8::try_from(v).map_err(|_| RowError::TypeConversion {
            column: column.to_string(),
            message: format!("value {v} out of range for u8"),
        })
    }
}

impl FromColumn for i64 {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_i64(column)
    }
}

impl FromColumn for f64 {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_f64(column)
    }
}

impl FromColumn for bool {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_bool(column)
    }
}

impl FromColumn for String {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_string(column)
    }
}

impl FromColumn for Vec<u8> {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_bytes(column).map(|b| b.to_vec())
    }
}

impl FromColumn for time::OffsetDateTime {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_datetime_utc(column)
    }
}
impl FromColumn for time::PrimitiveDateTime {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_naive_datetime(column)
    }
}
impl FromColumn for time::Date {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_naive_date(column)
    }
}
impl FromColumn for time::Time {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_naive_time(column)
    }
}
impl FromColumn for uuid::Uuid {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_uuid(column)
    }
}
impl FromColumn for serde_json::Value {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_json(column)
    }
}
impl FromColumn for rust_decimal::Decimal {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_decimal(column)
    }
}

/// Dense pgvector columns decode into `Vec<f32>`. The schema-generated
/// client uses this for `Vector(N)` and `HalfVector(N)` scalar fields.
/// The underlying driver implements `RowRef::get_vector` — drivers that
/// don't have a pgvector binding will surface an unsupported error
/// at query time rather than at compile time.
impl FromColumn for Vec<f32> {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_vector(column)
    }
}

/// Text-array columns decode into `Vec<String>`. The schema-generated
/// client uses this for `String[]` scalar-list fields. Drivers without
/// array support surface an unsupported error at query time.
impl FromColumn for Vec<String> {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        row.get_string_array(column)
    }
}

/// Blanket impl so every `FromColumn` type also satisfies
/// `FromColumn` through `Option<T>` without each consumer needing a
/// hand-written nullable wrapper — schema-generated enum types can't
/// write their own `impl FromColumn for Option<MyEnum>` because of the
/// orphan rule (both `Option` and `FromColumn` are foreign from the
/// consumer crate's perspective).
///
/// Uses `RowRef::is_null` to short-circuit null rows to `None`; the
/// non-null path delegates to `T::from_column`. Drivers that had a
/// faster native `Option<primitive>` path previously now go through
/// this blanket — the extra `is_null` round-trip is a small
/// per-column cost in exchange for the orphan-rule unblock.
impl<T: FromColumn> FromColumn for Option<T> {
    fn from_column(row: &impl RowRef, column: &str) -> Result<Self, RowError> {
        if row.is_null(column)? {
            Ok(None)
        } else {
            T::from_column(row, column).map(Some)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Mock row for testing
    struct MockRow {
        data: std::collections::HashMap<String, String>,
    }

    impl RowRef for MockRow {
        fn get_i32(&self, column: &str) -> Result<i32, RowError> {
            self.data
                .get(column)
                .ok_or_else(|| RowError::ColumnNotFound(column.to_string()))?
                .parse()
                .map_err(|e| RowError::TypeConversion {
                    column: column.to_string(),
                    message: format!("{}", e),
                })
        }

        fn get_i32_opt(&self, column: &str) -> Result<Option<i32>, RowError> {
            match self.data.get(column) {
                Some(v) if v == "NULL" => Ok(None),
                Some(v) => v.parse().map(Some).map_err(|e| RowError::TypeConversion {
                    column: column.to_string(),
                    message: format!("{}", e),
                }),
                None => Ok(None),
            }
        }

        fn get_i64(&self, column: &str) -> Result<i64, RowError> {
            self.data
                .get(column)
                .ok_or_else(|| RowError::ColumnNotFound(column.to_string()))?
                .parse()
                .map_err(|e| RowError::TypeConversion {
                    column: column.to_string(),
                    message: format!("{}", e),
                })
        }

        fn get_i64_opt(&self, column: &str) -> Result<Option<i64>, RowError> {
            match self.data.get(column) {
                Some(v) if v == "NULL" => Ok(None),
                Some(v) => v.parse().map(Some).map_err(|e| RowError::TypeConversion {
                    column: column.to_string(),
                    message: format!("{}", e),
                }),
                None => Ok(None),
            }
        }

        fn get_f64(&self, column: &str) -> Result<f64, RowError> {
            self.data
                .get(column)
                .ok_or_else(|| RowError::ColumnNotFound(column.to_string()))?
                .parse()
                .map_err(|e| RowError::TypeConversion {
                    column: column.to_string(),
                    message: format!("{}", e),
                })
        }

        fn get_f64_opt(&self, column: &str) -> Result<Option<f64>, RowError> {
            match self.data.get(column) {
                Some(v) if v == "NULL" => Ok(None),
                Some(v) => v.parse().map(Some).map_err(|e| RowError::TypeConversion {
                    column: column.to_string(),
                    message: format!("{}", e),
                }),
                None => Ok(None),
            }
        }

        fn get_bool(&self, column: &str) -> Result<bool, RowError> {
            let v = self
                .data
                .get(column)
                .ok_or_else(|| RowError::ColumnNotFound(column.to_string()))?;
            match v.as_str() {
                "true" | "t" | "1" => Ok(true),
                "false" | "f" | "0" => Ok(false),
                _ => Err(RowError::TypeConversion {
                    column: column.to_string(),
                    message: "invalid boolean".to_string(),
                }),
            }
        }

        fn get_bool_opt(&self, column: &str) -> Result<Option<bool>, RowError> {
            match self.data.get(column) {
                Some(v) if v == "NULL" => Ok(None),
                Some(v) => match v.as_str() {
                    "true" | "t" | "1" => Ok(Some(true)),
                    "false" | "f" | "0" => Ok(Some(false)),
                    _ => Err(RowError::TypeConversion {
                        column: column.to_string(),
                        message: "invalid boolean".to_string(),
                    }),
                },
                None => Ok(None),
            }
        }

        fn get_str(&self, column: &str) -> Result<&str, RowError> {
            self.data
                .get(column)
                .map(|s| s.as_str())
                .ok_or_else(|| RowError::ColumnNotFound(column.to_string()))
        }

        fn get_str_opt(&self, column: &str) -> Result<Option<&str>, RowError> {
            match self.data.get(column) {
                Some(v) if v == "NULL" => Ok(None),
                Some(v) => Ok(Some(v.as_str())),
                None => Ok(None),
            }
        }

        fn get_bytes(&self, column: &str) -> Result<&[u8], RowError> {
            self.data
                .get(column)
                .map(|s| s.as_bytes())
                .ok_or_else(|| RowError::ColumnNotFound(column.to_string()))
        }

        fn get_bytes_opt(&self, column: &str) -> Result<Option<&[u8]>, RowError> {
            match self.data.get(column) {
                Some(v) if v == "NULL" => Ok(None),
                Some(v) => Ok(Some(v.as_bytes())),
                None => Ok(None),
            }
        }
    }

    #[test]
    fn test_row_ref_get_i32() {
        let mut data = std::collections::HashMap::new();
        data.insert("id".to_string(), "42".to_string());
        let row = MockRow { data };

        assert_eq!(row.get_i32("id").unwrap(), 42);
    }

    #[test]
    fn test_row_ref_get_str_zero_copy() {
        let mut data = std::collections::HashMap::new();
        data.insert("email".to_string(), "test@example.com".to_string());
        let row = MockRow { data };

        let email = row.get_str("email").unwrap();
        assert_eq!(email, "test@example.com");
        // Note: In a real implementation, this would be zero-copy
        // borrowing directly from the row's buffer
    }

    #[test]
    fn test_row_data() {
        let borrowed: RowData = RowData::borrowed("hello");
        assert_eq!(borrowed.as_str(), "hello");

        let owned: RowData = RowData::owned("world".to_string());
        assert_eq!(owned.as_str(), "world");
    }

    /// `MockRow` plus a `get_string_array` override that reads `"a,b"`
    /// (empty string = empty array), like a driver with array support.
    struct ArrayRow(MockRow);

    impl RowRef for ArrayRow {
        fn get_i32(&self, c: &str) -> Result<i32, RowError> {
            self.0.get_i32(c)
        }
        fn get_i32_opt(&self, c: &str) -> Result<Option<i32>, RowError> {
            self.0.get_i32_opt(c)
        }
        fn get_i64(&self, c: &str) -> Result<i64, RowError> {
            self.0.get_i64(c)
        }
        fn get_i64_opt(&self, c: &str) -> Result<Option<i64>, RowError> {
            self.0.get_i64_opt(c)
        }
        fn get_f64(&self, c: &str) -> Result<f64, RowError> {
            self.0.get_f64(c)
        }
        fn get_f64_opt(&self, c: &str) -> Result<Option<f64>, RowError> {
            self.0.get_f64_opt(c)
        }
        fn get_bool(&self, c: &str) -> Result<bool, RowError> {
            self.0.get_bool(c)
        }
        fn get_bool_opt(&self, c: &str) -> Result<Option<bool>, RowError> {
            self.0.get_bool_opt(c)
        }
        fn get_str(&self, c: &str) -> Result<&str, RowError> {
            self.0.get_str(c)
        }
        fn get_str_opt(&self, c: &str) -> Result<Option<&str>, RowError> {
            self.0.get_str_opt(c)
        }
        fn get_bytes(&self, c: &str) -> Result<&[u8], RowError> {
            self.0.get_bytes(c)
        }
        fn get_bytes_opt(&self, c: &str) -> Result<Option<&[u8]>, RowError> {
            self.0.get_bytes_opt(c)
        }
        fn get_string_array(&self, c: &str) -> Result<Vec<String>, RowError> {
            let raw = self.get_str(c)?;
            Ok(if raw.is_empty() {
                vec![]
            } else {
                raw.split(',').map(str::to_string).collect()
            })
        }
    }

    fn array_row(pairs: &[(&str, &str)]) -> ArrayRow {
        let data = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        ArrayRow(MockRow { data })
    }

    #[test]
    fn vec_string_decodes_through_get_string_array() {
        let row = array_row(&[("scopes", "read,write"), ("none", "")]);
        assert_eq!(
            Vec::<String>::from_column(&row, "scopes").unwrap(),
            vec!["read".to_string(), "write".to_string()]
        );
        assert!(Vec::<String>::from_column(&row, "none").unwrap().is_empty());
    }

    #[test]
    fn option_vec_string_maps_null_to_none() {
        let row = array_row(&[("scopes", "NULL"), ("tags", "a")]);
        assert_eq!(
            Option::<Vec<String>>::from_column(&row, "scopes").unwrap(),
            None
        );
        assert_eq!(
            Option::<Vec<String>>::from_column(&row, "tags").unwrap(),
            Some(vec!["a".to_string()])
        );
    }

    #[test]
    fn default_string_array_method_errors() {
        let mut data = std::collections::HashMap::new();
        data.insert("scopes".into(), "read".into());
        let row = MockRow { data };
        assert!(matches!(
            Vec::<String>::from_column(&row, "scopes"),
            Err(RowError::TypeConversion { message, .. }) if message.contains("string_array")
        ));
    }

    #[test]
    fn default_datetime_method_errors() {
        let mut data = std::collections::HashMap::new();
        data.insert("created_at".into(), "2026-04-27T00:00:00Z".into());
        let row = MockRow { data };
        assert!(matches!(
            row.get_datetime_utc("created_at"),
            Err(RowError::TypeConversion { .. })
        ));
    }

    #[test]
    fn from_column_u8_range_checks() {
        let mut data = std::collections::HashMap::new();
        data.insert("ok".to_string(), "255".to_string());
        data.insert("big".to_string(), "256".to_string());
        data.insert("neg".to_string(), "-1".to_string());
        let row = MockRow { data };
        assert_eq!(u8::from_column(&row, "ok").unwrap(), 255);
        assert!(matches!(
            u8::from_column(&row, "big"),
            Err(RowError::TypeConversion { .. })
        ));
        assert!(matches!(
            u8::from_column(&row, "neg"),
            Err(RowError::TypeConversion { .. })
        ));
    }
}
