//! Cell values: conversion, ordering, and the on-disk encodings.
//!
//! Two encodings are used:
//!
//! - **Keys** ([`encode_key`]) sort byte-wise in value order, so redb range
//!   scans return rows in primary-key or index order. Each value is
//!   self-delimiting, which makes the encoding of a column prefix a byte
//!   prefix of the whole key.
//! - **Rows** ([`encode_row`]) keep the exact variant of every cell.

use std::cmp::Ordering;

use prax_query::filter::FilterValue;
use rust_decimal::Decimal;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use serde::{Deserialize, Serialize};

use crate::error::{RedbError, RedbResult};

/// A single cell.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Decimal(Decimal),
    Text(String),
    Blob(Vec<u8>),
    Json(serde_json::Value),
}

/// Declared type of a column, reduced to what affects storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ColumnType {
    /// No declared type: values are stored exactly as given.
    Any,
    Bool,
    Int,
    Real,
    Decimal,
    Text,
    Blob,
    Json,
}

impl Value {
    pub(crate) fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    fn real(f: f64) -> Self {
        // NaN has no place in a total order; store it as NULL like SQLite.
        if f.is_nan() {
            Self::Null
        } else {
            Self::Real(f)
        }
    }

    fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "boolean",
            Self::Int(_) => "integer",
            Self::Real(_) => "float",
            Self::Decimal(_) => "decimal",
            Self::Text(_) => "text",
            Self::Blob(_) => "bytes",
            Self::Json(_) => "json",
        }
    }

    /// SQL truth value; `None` is UNKNOWN.
    pub(crate) fn truth(&self) -> RedbResult<Option<bool>> {
        match self {
            Self::Null => Ok(None),
            Self::Bool(b) => Ok(Some(*b)),
            Self::Int(i) => Ok(Some(*i != 0)),
            Self::Real(f) => Ok(Some(*f != 0.0)),
            Self::Decimal(d) => Ok(Some(!d.is_zero())),
            other => Err(RedbError::Type(format!(
                "expected a boolean condition, got {}",
                other.type_name()
            ))),
        }
    }

    pub(crate) fn from_truth(t: Option<bool>) -> Self {
        t.map_or(Self::Null, Self::Bool)
    }

    /// Rank of the comparison class: values of different classes order by it.
    fn class(&self) -> u8 {
        match self {
            Self::Null => 0x00,
            Self::Bool(_) | Self::Int(_) | Self::Real(_) | Self::Decimal(_) => 0x10,
            Self::Text(_) => 0x20,
            Self::Blob(_) => 0x30,
            Self::Json(_) => 0x40,
        }
    }

    /// Total order used by ORDER BY, MIN/MAX and comparisons. Agrees with
    /// the byte order of [`encode_key`]. Operands of different types are
    /// converted beforehand, see [`Self::convert`].
    pub(crate) fn compare(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Real(a), Self::Real(b)) => a.partial_cmp(b).unwrap_or(Ordering::Equal),
            (Self::Decimal(a), Self::Decimal(b)) => a.cmp(b),
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            (Self::Blob(a), Self::Blob(b)) => a.cmp(b),
            _ if self.class() != other.class() => self.class().cmp(&other.class()),
            _ => {
                let (mut a, mut b) = (Vec::new(), Vec::new());
                encode_key(&mut a, self);
                encode_key(&mut b, other);
                a.cmp(&b)
            }
        }
    }

    /// Convert to the declared column type for storage.
    pub(crate) fn coerce(self, ty: ColumnType) -> RedbResult<Self> {
        let found = self.type_name();
        let mismatch = || RedbError::Type(format!("cannot store {found} as {ty:?}"));
        Ok(match (ty, self) {
            (ColumnType::Any, v) | (_, v @ Self::Null) => v,
            (ColumnType::Bool, v @ Self::Bool(_)) => v,
            (ColumnType::Bool, Self::Int(i @ (0 | 1))) => Self::Bool(i == 1),
            (ColumnType::Int, v @ Self::Int(_)) => v,
            (ColumnType::Int, Self::Bool(b)) => Self::Int(b.into()),
            (ColumnType::Int, Self::Real(f)) => Self::Int(integral(f).ok_or_else(mismatch)?),
            (ColumnType::Int, Self::Decimal(d)) if d.is_integer() => {
                Self::Int(d.to_i64().ok_or_else(mismatch)?)
            }
            (ColumnType::Real, v @ Self::Real(_)) => v,
            (ColumnType::Real, Self::Int(i)) => Self::Real(i as f64),
            (ColumnType::Real, Self::Decimal(d)) => Self::real(d.to_f64().ok_or_else(mismatch)?),
            (ColumnType::Decimal, v @ Self::Decimal(_)) => v,
            (ColumnType::Decimal, Self::Int(i)) => Self::Decimal(i.into()),
            (ColumnType::Decimal, Self::Real(f)) => {
                Self::Decimal(Decimal::from_f64(f).ok_or_else(mismatch)?)
            }
            (ColumnType::Decimal, Self::Text(s)) => {
                Self::Decimal(parse_decimal(s.trim()).ok_or_else(mismatch)?)
            }
            (ColumnType::Text, v @ Self::Text(_)) => v,
            (ColumnType::Text, Self::Json(j)) => Self::Text(j.to_string()),
            (ColumnType::Blob, v @ Self::Blob(_)) => v,
            (ColumnType::Blob, Self::Text(s)) => Self::Blob(s.into_bytes()),
            (ColumnType::Json, v @ Self::Json(_)) => v,
            (ColumnType::Json, Self::Text(s)) => {
                Self::Json(serde_json::from_str(&s).map_err(|_| mismatch())?)
            }
            (ColumnType::Json, Self::Bool(b)) => Self::Json(b.into()),
            (ColumnType::Json, Self::Int(i)) => Self::Json(i.into()),
            (ColumnType::Json, Self::Real(f)) => Self::Json(f.into()),
            _ => return Err(mismatch()),
        })
    }

    /// Convert an operand of a comparison to the type of the other side. A
    /// value that cannot be converted is left alone, and then differs from
    /// every value of that type.
    pub(crate) fn convert(self, ty: ColumnType) -> Self {
        match (ty, self) {
            (ty, Self::Text(s)) if ty.is_numeric() => parse_number(&s, ty).unwrap_or(Self::Text(s)),
            (ColumnType::Text, v @ (Self::Int(_) | Self::Real(_) | Self::Decimal(_))) => {
                v.clone().cast(ty).unwrap_or(v)
            }
            (ColumnType::Text | ColumnType::Blob | ColumnType::Json, v) => {
                v.clone().coerce(ty).unwrap_or(v)
            }
            (_, v) => v,
        }
    }

    /// `CAST(self AS ty)`: like [`Self::coerce`] but also parses and prints
    /// text and truncates fractions.
    pub(crate) fn cast(self, ty: ColumnType) -> RedbResult<Self> {
        let bad = |s: &str| RedbError::Type(format!("cannot cast {s:?} to {ty:?}"));
        Ok(match (ty, self) {
            (ColumnType::Int, Self::Text(s)) => Self::Int(s.trim().parse().map_err(|_| bad(&s))?),
            (ColumnType::Int, Self::Real(f)) => {
                Self::Int(integral(f.trunc()).ok_or_else(|| bad(&f.to_string()))?)
            }
            (ColumnType::Int, Self::Decimal(d)) => {
                Self::Int(d.trunc().to_i64().ok_or_else(|| bad(&d.to_string()))?)
            }
            (ColumnType::Real, Self::Text(s)) => Self::real(s.trim().parse().map_err(|_| bad(&s))?),
            (ColumnType::Text, Self::Bool(b)) => Self::Text(b.to_string()),
            (ColumnType::Text, Self::Int(i)) => Self::Text(i.to_string()),
            (ColumnType::Text, Self::Real(f)) => Self::Text(f.to_string()),
            (ColumnType::Text, Self::Decimal(d)) => Self::Text(d.to_string()),
            (_, v) => v.coerce(ty)?,
        })
    }

    /// Apply `+ - * / %`. NULL propagates; integers stay integers.
    pub(crate) fn arithmetic(self, op: Arithmetic, other: Self) -> RedbResult<Self> {
        let overflow = || RedbError::Type(format!("numeric overflow in {op:?}"));
        let zero = || RedbError::Type("division by zero".into());
        let pair = match (self, other) {
            (Self::Null, _) | (_, Self::Null) => return Ok(Self::Null),
            // Decimal operands are bound as text.
            (a @ Self::Decimal(_), Self::Text(s)) => {
                (a, Self::Text(s).coerce(ColumnType::Decimal)?)
            }
            (Self::Text(s), b @ Self::Decimal(_)) => {
                (Self::Text(s).coerce(ColumnType::Decimal)?, b)
            }
            pair => pair,
        };
        match pair {
            (Self::Int(a), Self::Int(b)) => {
                let divides = matches!(op, Arithmetic::Div | Arithmetic::Rem);
                if divides && b == 0 {
                    return Err(zero());
                }
                match op {
                    Arithmetic::Add => a.checked_add(b),
                    Arithmetic::Sub => a.checked_sub(b),
                    Arithmetic::Mul => a.checked_mul(b),
                    Arithmetic::Div => a.checked_div(b),
                    Arithmetic::Rem => a.checked_rem(b),
                }
                .map(Self::Int)
                .ok_or_else(overflow)
            }
            (a @ (Self::Int(_) | Self::Real(_) | Self::Decimal(_)), b @ Self::Real(_))
            | (a @ Self::Real(_), b @ (Self::Int(_) | Self::Decimal(_))) => {
                let (Self::Real(a), Self::Real(b)) =
                    (a.coerce(ColumnType::Real)?, b.coerce(ColumnType::Real)?)
                else {
                    return Ok(Self::Null);
                };
                if matches!(op, Arithmetic::Div | Arithmetic::Rem) && b == 0.0 {
                    return Err(zero());
                }
                Ok(Self::real(match op {
                    Arithmetic::Add => a + b,
                    Arithmetic::Sub => a - b,
                    Arithmetic::Mul => a * b,
                    Arithmetic::Div => a / b,
                    Arithmetic::Rem => a % b,
                }))
            }
            (a @ (Self::Int(_) | Self::Decimal(_)), b @ Self::Decimal(_))
            | (a @ Self::Decimal(_), b @ Self::Int(_)) => {
                let (Self::Decimal(a), Self::Decimal(b)) = (
                    a.coerce(ColumnType::Decimal)?,
                    b.coerce(ColumnType::Decimal)?,
                ) else {
                    return Ok(Self::Null);
                };
                if matches!(op, Arithmetic::Div | Arithmetic::Rem) && b.is_zero() {
                    return Err(zero());
                }
                match op {
                    Arithmetic::Add => a.checked_add(b),
                    Arithmetic::Sub => a.checked_sub(b),
                    Arithmetic::Mul => a.checked_mul(b),
                    Arithmetic::Div => a.checked_div(b).map(|d| d.normalize()),
                    Arithmetic::Rem => a.checked_rem(b),
                }
                .map(Self::Decimal)
                .ok_or_else(overflow)
            }
            (a, b) => Err(RedbError::Type(format!(
                "cannot apply {op:?} to {} and {}",
                a.type_name(),
                b.type_name()
            ))),
        }
    }
}

impl ColumnType {
    pub(crate) fn is_numeric(self) -> bool {
        matches!(self, Self::Bool | Self::Int | Self::Real | Self::Decimal)
    }

    /// The type in which operands of these types are compared, or `None` if
    /// none of them has a type. Does not depend on their order.
    pub(crate) fn common(types: impl IntoIterator<Item = Self>) -> Option<Self> {
        let rank = |ty: &Self| match ty {
            Self::Any => 0,
            Self::Text => 1,
            Self::Blob => 2,
            Self::Json => 3,
            Self::Bool => 4,
            Self::Real => 5,
            Self::Int => 6,
            Self::Decimal => 7,
        };
        types
            .into_iter()
            .max_by_key(rank)
            .filter(|ty| *ty != Self::Any)
    }
}

/// `Decimal` would also accept digit separators.
fn parse_decimal(s: &str) -> Option<Decimal> {
    if s.contains('_') {
        return None;
    }
    s.parse().ok()
}

/// Read text as a number to compare with a column of type `ty`.
fn parse_number(s: &str, ty: ColumnType) -> Option<Value> {
    let s = s.trim();
    let real = || {
        s.parse()
            .ok()
            .filter(|f: &f64| f.is_finite())
            .map(Value::Real)
    };
    if ty == ColumnType::Real {
        return real();
    }
    let int = || s.parse().ok().map(Value::Int);
    let decimal = || parse_decimal(s).map(Value::Decimal);
    int().or_else(decimal).or_else(real)
}

/// `f` as an integer, if it is one and fits.
fn integral(f: f64) -> Option<i64> {
    // 2^63 is exactly representable; i64::MAX is not.
    let limit = 9_223_372_036_854_775_808.0;
    (f.fract() == 0.0 && f >= -limit && f < limit).then_some(f as i64)
}

/// Arithmetic operators.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Arithmetic {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

/// Levels of arrays and objects that `serde_json` reads back.
const MAX_JSON_DEPTH: usize = 127;

impl Value {
    /// Convert a statement parameter.
    ///
    /// # Errors
    ///
    /// Fails for JSON nested so deeply that it could be stored but not read.
    pub(crate) fn from_parameter(v: FilterValue) -> RedbResult<Self> {
        fn fits(j: &serde_json::Value, levels: usize) -> bool {
            use serde_json::Value as J;
            match j {
                J::Array(items) => levels > 0 && items.iter().all(|j| fits(j, levels - 1)),
                J::Object(members) => levels > 0 && members.values().all(|j| fits(j, levels - 1)),
                _ => true,
            }
        }
        match v.into() {
            Self::Json(j) if !fits(&j, MAX_JSON_DEPTH) => Err(RedbError::Type(format!(
                "JSON is nested more than {MAX_JSON_DEPTH} levels deep"
            ))),
            v => Ok(v),
        }
    }
}

impl From<FilterValue> for Value {
    fn from(v: FilterValue) -> Self {
        match v {
            FilterValue::Null => Self::Null,
            FilterValue::Bool(b) => Self::Bool(b),
            FilterValue::Int(i) => Self::Int(i),
            FilterValue::Float(f) => Self::real(f),
            FilterValue::String(s) => Self::Text(s),
            FilterValue::Bytes(b) => Self::Blob(b),
            FilterValue::Json(j) => Self::Json(j),
            // Arrays (and any future variant) are stored as JSON.
            other => Self::Json(other.to_json_value()),
        }
    }
}

impl From<Value> for FilterValue {
    fn from(v: Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(b),
            Value::Int(i) => Self::Int(i),
            Value::Real(f) => Self::Float(f),
            Value::Decimal(d) => Self::String(d.to_string()),
            Value::Text(s) => Self::String(s),
            Value::Blob(b) => Self::Bytes(b),
            Value::Json(j) => Self::Json(j),
        }
    }
}

// ---------------------------------------------------------------------------
// Key encoding
// ---------------------------------------------------------------------------

/// Append the order-preserving encoding of `v`.
pub(crate) fn encode_key(out: &mut Vec<u8>, v: &Value) {
    out.push(v.class());
    match v {
        Value::Null => {}
        Value::Bool(b) => encode_int(out, i64::from(*b)),
        Value::Int(i) => encode_int(out, *i),
        Value::Real(f) if f.is_infinite() => {
            // An exponent beyond any finite value, with a single digit.
            encode_number(out, *f < 0.0, b"1", i16::MAX);
        }
        // Exact, so that it equals the same integer.
        Value::Real(f) if integral(*f).is_some() => encode_int(out, *f as i64),
        Value::Real(f) => {
            // `{:e}` prints the shortest digits that round-trip: `d.ddde±x`.
            let s = format!("{:e}", f.abs());
            let (mantissa, exp) = s.split_once('e').unwrap_or((&s, "0"));
            let digits: Vec<u8> = mantissa.bytes().filter(|b| *b != b'.').collect();
            let exp: i16 = exp.parse().unwrap_or(0);
            encode_number(out, *f < 0.0, &digits, exp + 1);
        }
        Value::Decimal(d) => {
            let digits = d.mantissa().unsigned_abs().to_string();
            // At most 29 digits and a scale of at most 28.
            let exp = digits.len() as i16 - d.scale() as i16;
            encode_number(out, d.is_sign_negative(), digits.as_bytes(), exp);
        }
        Value::Text(s) => encode_bytes(out, s.as_bytes()),
        Value::Blob(b) => encode_bytes(out, b),
        Value::Json(j) => encode_bytes(out, sorted_json(j).as_bytes()),
    }
}

/// JSON text with object members in name order: their order in a document
/// carries no meaning.
fn sorted_json(j: &serde_json::Value) -> String {
    use serde_json::Value as J;
    match j {
        J::Object(members) => {
            let mut members: Vec<_> = members.iter().collect();
            members.sort_by_key(|(name, _)| *name);
            let members = members
                .iter()
                .map(|(name, v)| format!("{}:{}", J::from(name.as_str()), sorted_json(v)));
            format!("{{{}}}", members.collect::<Vec<_>>().join(","))
        }
        J::Array(items) => {
            let items: Vec<_> = items.iter().map(sorted_json).collect();
            format!("[{}]", items.join(","))
        }
        scalar => scalar.to_string(),
    }
}

/// The key encoding of several columns.
pub(crate) fn encode_key_parts<'a>(values: impl IntoIterator<Item = &'a Value>) -> Vec<u8> {
    let mut out = Vec::new();
    for v in values {
        encode_key(&mut out, v);
    }
    out
}

fn encode_int(out: &mut Vec<u8>, i: i64) {
    let digits = i.unsigned_abs().to_string();
    encode_number(out, i < 0, digits.as_bytes(), digits.len() as i16);
}

/// Encode `±0.d1d2d3… × 10^exp` so that equal numbers of any type share one
/// encoding: sign, biased exponent, then digits closed by a zero byte. The
/// bytes are inverted for negative numbers.
fn encode_number(out: &mut Vec<u8>, negative: bool, digits: &[u8], exp: i16) {
    let leading = digits.iter().take_while(|d| **d == b'0').count();
    let exp = exp.saturating_sub(leading as i16);
    let digits = &digits[leading..];
    let trailing = digits.iter().rev().take_while(|d| **d == b'0').count();
    let digits = &digits[..digits.len() - trailing];
    if digits.is_empty() {
        out.push(1);
        return;
    }
    out.push(if negative { 0 } else { 2 });
    let start = out.len();
    out.extend(((i32::from(exp) + 0x8000) as u16).to_be_bytes());
    out.extend(digits.iter().map(|d| d - b'0' + 1));
    out.push(0);
    if negative {
        for b in &mut out[start..] {
            *b = !*b;
        }
    }
}

/// Encode bytes with `00` escaped as `00 FF`, closed by `00 01`.
fn encode_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    for &b in bytes {
        out.push(b);
        if b == 0 {
            out.push(0xFF);
        }
    }
    out.extend([0, 1]);
}

/// The smallest byte string greater than every string starting with
/// `prefix`, or `None` if there is none.
pub(crate) fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|b| *b != 0xFF)?;
    let mut end = prefix[..=last].to_vec();
    end[last] += 1;
    Some(end)
}

// ---------------------------------------------------------------------------
// Row encoding
// ---------------------------------------------------------------------------

/// Encode a row as its cells back to back.
pub(crate) fn encode_row(row: &[Value]) -> RedbResult<Vec<u8>> {
    let mut out = Vec::with_capacity(row.len() * 10);
    for v in row {
        match v {
            Value::Null => out.push(0),
            Value::Bool(false) => out.push(1),
            Value::Bool(true) => out.push(2),
            Value::Int(i) => {
                out.push(3);
                out.extend(i.to_le_bytes());
            }
            Value::Real(f) => {
                out.push(4);
                out.extend(f.to_le_bytes());
            }
            Value::Decimal(d) => {
                out.push(5);
                out.extend(d.serialize());
            }
            Value::Text(s) => push_bytes(&mut out, 6, s.as_bytes())?,
            Value::Blob(b) => push_bytes(&mut out, 7, b)?,
            Value::Json(j) => push_bytes(&mut out, 8, j.to_string().as_bytes())?,
        }
    }
    Ok(out)
}

fn push_bytes(out: &mut Vec<u8>, tag: u8, bytes: &[u8]) -> RedbResult<()> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| RedbError::Type("value is larger than 4 GiB".into()))?;
    out.push(tag);
    out.extend(len.to_le_bytes());
    out.extend(bytes);
    Ok(())
}

/// Decode a row of one cell.
pub(crate) fn decode_cell(data: &[u8]) -> RedbResult<Value> {
    Ok(decode_row(data)?.pop().unwrap_or(Value::Null))
}

/// Decode every cell of a row.
pub(crate) fn decode_row(mut data: &[u8]) -> RedbResult<Vec<Value>> {
    let mut row = Vec::new();
    while let Some((tag, rest)) = data.split_first() {
        data = rest;
        row.push(match tag {
            0 => Value::Null,
            1 => Value::Bool(false),
            2 => Value::Bool(true),
            3 => Value::Int(i64::from_le_bytes(take_array(&mut data)?)),
            4 => Value::Real(f64::from_le_bytes(take_array(&mut data)?)),
            5 => Value::Decimal(Decimal::deserialize(take_array(&mut data)?)),
            6 => Value::Text(
                String::from_utf8(take_bytes(&mut data)?.to_vec())
                    .map_err(|e| RedbError::Corrupt(e.to_string()))?,
            ),
            7 => Value::Blob(take_bytes(&mut data)?.to_vec()),
            8 => Value::Json(
                serde_json::from_slice(take_bytes(&mut data)?)
                    .map_err(|e| RedbError::Corrupt(e.to_string()))?,
            ),
            other => return Err(RedbError::Corrupt(format!("unknown cell tag {other}"))),
        });
    }
    Ok(row)
}

fn take_array<const N: usize>(data: &mut &[u8]) -> RedbResult<[u8; N]> {
    let (head, rest) = data
        .split_first_chunk::<N>()
        .ok_or_else(|| RedbError::Corrupt("truncated row".into()))?;
    *data = rest;
    Ok(*head)
}

fn take_bytes<'a>(data: &mut &'a [u8]) -> RedbResult<&'a [u8]> {
    let len = u32::from_le_bytes(take_array(data)?) as usize;
    let (head, rest) = data
        .split_at_checked(len)
        .ok_or_else(|| RedbError::Corrupt("truncated row".into()))?;
    *data = rest;
    Ok(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(v: &Value) -> Vec<u8> {
        encode_key_parts([v])
    }

    fn dec(s: &str) -> Value {
        Value::Decimal(s.parse().unwrap())
    }

    fn text(s: &str) -> Value {
        Value::Text(s.into())
    }

    #[test]
    fn keys_sort_in_value_order() {
        let sorted = [
            Value::Null,
            Value::Real(f64::NEG_INFINITY),
            Value::Real(-1e300),
            Value::Int(i64::MIN),
            Value::Int(-100),
            Value::Int(-12),
            dec("-11.5"),
            Value::Int(-11),
            Value::Int(-1),
            Value::Real(-0.5),
            Value::Real(-1e-300),
            Value::Int(0),
            Value::Real(5e-324),
            dec("0.05"),
            Value::Real(0.5),
            Value::Int(1),
            dec("1.5"),
            Value::Int(2),
            Value::Int(9),
            Value::Int(10),
            Value::Int(11),
            Value::Int(100),
            Value::Int(i64::MAX - 1),
            Value::Int(i64::MAX),
            Value::Real(1e300),
            Value::Real(f64::INFINITY),
            text(""),
            text("\0"),
            text("\0a"),
            text("a"),
            text("a\0"),
            text("a\0b"),
            text("aa"),
            text("b"),
            Value::Blob(vec![]),
            Value::Blob(vec![0xFF]),
            Value::Json(serde_json::json!([1])),
        ];
        for (i, a) in sorted.iter().enumerate() {
            for (j, b) in sorted.iter().enumerate() {
                assert_eq!(key(a).cmp(&key(b)), i.cmp(&j), "keys of {a:?} and {b:?}");
                assert_eq!(a.compare(b), i.cmp(&j), "compare {a:?} and {b:?}");
            }
        }
    }

    #[test]
    fn equal_numbers_share_a_key() {
        let one = key(&Value::Int(1));
        assert_eq!(one, key(&Value::Bool(true)));
        assert_eq!(one, key(&Value::Real(1.0)));
        assert_eq!(one, key(&dec("1.00")));
        let zero = key(&Value::Int(0));
        assert_eq!(zero, key(&Value::Real(-0.0)));
        assert_eq!(zero, key(&dec("0.00")));
        assert_eq!(key(&Value::Int(1200)), key(&dec("1200.0")));
        assert_eq!(key(&Value::Real(0.1)), key(&dec("0.1")));
    }

    #[test]
    fn prefix_end_bounds_the_prefix() {
        assert_eq!(prefix_end(&[1, 2]), Some(vec![1, 3]));
        assert_eq!(prefix_end(&[1, 0xFF]), Some(vec![2]));
        assert_eq!(prefix_end(&[0xFF, 0xFF]), None);
        assert_eq!(prefix_end(&[]), None);
    }

    #[test]
    fn rows_round_trip() {
        let row = vec![
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Int(i64::MIN),
            Value::Real(1.25),
            dec("-12.340"),
            text("héllo\0"),
            Value::Blob(vec![0, 255]),
            Value::Json(serde_json::json!({"a": [1, null]})),
        ];
        let bytes = encode_row(&row).unwrap();
        assert_eq!(decode_row(&bytes).unwrap(), row);
        assert!(matches!(
            decode_row(&bytes[..bytes.len() - 1]),
            Err(RedbError::Corrupt(_))
        ));
        assert!(matches!(decode_row(&[99]), Err(RedbError::Corrupt(_))));
    }

    #[test]
    fn coercion_follows_the_declared_type() {
        assert_eq!(
            text("10.50").coerce(ColumnType::Decimal).unwrap(),
            dec("10.50")
        );
        assert_eq!(
            Value::Int(1).coerce(ColumnType::Bool).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            Value::Real(3.0).coerce(ColumnType::Int).unwrap(),
            Value::Int(3)
        );
        assert!(Value::Real(3.5).coerce(ColumnType::Int).is_err());
        assert!(Value::Real(1e30).coerce(ColumnType::Int).is_err());
        assert!(text("x").coerce(ColumnType::Int).is_err());
        assert_eq!(text("7").cast(ColumnType::Int).unwrap(), Value::Int(7));
        assert_eq!(
            Value::Real(3.9).cast(ColumnType::Int).unwrap(),
            Value::Int(3)
        );
    }

    #[test]
    fn arithmetic_promotes_and_checks() {
        use Arithmetic::*;
        let calc = |a: Value, op, b: Value| a.arithmetic(op, b);
        assert_eq!(
            calc(Value::Int(7), Div, Value::Int(2)).unwrap(),
            Value::Int(3)
        );
        assert_eq!(
            calc(Value::Int(1), Add, Value::Real(0.5)).unwrap(),
            Value::Real(1.5)
        );
        assert_eq!(calc(dec("1.10"), Add, text("2.20")).unwrap(), dec("3.30"));
        assert_eq!(calc(Value::Null, Add, Value::Int(1)).unwrap(), Value::Null);
        assert!(calc(Value::Int(i64::MAX), Add, Value::Int(1)).is_err());
        assert!(calc(Value::Int(1), Div, Value::Int(0)).is_err());
        assert!(calc(Value::Real(1.0), Div, Value::Int(0)).is_err());
        assert!(calc(text("a"), Add, Value::Int(1)).is_err());
    }
}
