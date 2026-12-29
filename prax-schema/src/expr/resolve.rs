//! Checking an expression against the model it is declared on.

use indexmap::IndexMap;
use smol_str::SmolStr;

use super::{BinaryOp, Function, SchemaExpr};
use crate::ast::{Field, FieldType, ScalarType, Schema};

/// A checked expression in the database's terms: columns instead of fields,
/// enum variants as their database values, and the schema language's own
/// functions (`iff`, `both_or_neither`, ...) as what they mean.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlExpr {
    /// A column, by its database name.
    Column(String),
    /// A text or enum value.
    Text(String),
    /// An integer.
    Int(i64),
    /// `true` or `false`.
    Bool(bool),
    /// Two operands. `=` and `<>` may compare two conditions.
    Binary(Box<SqlExpr>, BinaryOp, Box<SqlExpr>),
    /// `NOT a`
    Not(Box<SqlExpr>),
    /// `a IS [NOT] NULL`
    IsNull {
        /// What is tested.
        expr: Box<SqlExpr>,
        /// Whether it is `IS NOT NULL`.
        negated: bool,
    },
    /// `a [NOT] IN (x, y)`
    In {
        /// What is looked up.
        expr: Box<SqlExpr>,
        /// The values.
        values: Vec<SqlExpr>,
        /// Whether it is `NOT IN`.
        negated: bool,
    },
    /// `a IS DISTINCT FROM b`
    IsDistinctFrom(Box<SqlExpr>, Box<SqlExpr>),
    /// `COALESCE(a, b, ...)`
    Coalesce(Vec<SqlExpr>),
    /// `LOWER(a)`
    Lower(Box<SqlExpr>),
    /// The current time.
    Now,
    /// `CAST(a AS type)`: a database's, which no schema writes.
    Cast(Box<SqlExpr>, String),
}

impl SchemaExpr {
    /// Check that the expression is a condition on `fields` (a model's or
    /// a view's, in `schema`), and translate it.
    ///
    /// # Errors
    ///
    /// It names something that is not a field, compares values that cannot
    /// be compared, or is not a condition on any field.
    pub fn resolve(
        &self,
        fields: &IndexMap<SmolStr, Field>,
        schema: &Schema,
    ) -> Result<SqlExpr, String> {
        let scope = Scope { fields, schema };
        let condition = scope.condition(self)?;
        if !self.any(&|e| matches!(e, Self::Name(name) if fields.contains_key(name))) {
            return Err(format!("`{self}` names no field"));
        }
        Ok(condition)
    }

    /// Check that the expression can be a key of an index on `fields`, and
    /// translate it.
    ///
    /// # Errors
    ///
    /// It names something that is not a field, has a value an index cannot
    /// sort, changes with time or the time zone, or is a constant other than
    /// `true` and `false`.
    pub fn resolve_key(
        &self,
        fields: &IndexMap<SmolStr, Field>,
        schema: &Schema,
    ) -> Result<SqlExpr, String> {
        if self.any(&|e| matches!(e, Self::Call(Function::Now, _))) {
            return Err("`now()` changes, and an index's key must not".to_string());
        }
        if let Self::Bool(value) = self
            && fields.contains_key(value.to_string().as_str())
        {
            return Err(format!("`{self}` is a field"));
        }
        let (key, kind) = Scope { fields, schema }.value(self, None)?;
        self.check_time_zones(fields)?;
        if kind == Kind::Incomparable {
            return Err(format!("`{self}` cannot be compared, so not be indexed"));
        }
        let constant = matches!(self, Self::Bool(_));
        if !constant && !self.any(&|e| matches!(e, Self::Name(name) if fields.contains_key(name))) {
            return Err(format!("`{self}` names no field"));
        }
        Ok(key)
    }
}

/// Whether a time is one with a time zone.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Moment {
    Zoned,
    /// A date, or a time without one.
    Plain,
}

impl SchemaExpr {
    /// Check that no time with a time zone meets one without: which is the
    /// earlier depends on the session's, so PostgreSQL has no such index.
    pub(crate) fn check_time_zones(&self, fields: &IndexMap<SmolStr, Field>) -> Result<(), String> {
        let meet = match self {
            Self::Binary(_, op, _) => !matches!(op, BinaryOp::And | BinaryOp::Or),
            Self::Call(function, _) => {
                matches!(function, Function::Coalesce | Function::IsDistinctFrom)
            }
            _ => false,
        };
        let operands = self.operands();
        let has = |moment| operands.iter().any(|e| e.moment(fields) == Some(moment));
        if meet && has(Moment::Zoned) && has(Moment::Plain) {
            return Err(format!(
                "`{self}` depends on the session's time zone, and an index must not: one time \
                 has a time zone and another has none"
            ));
        }
        operands.iter().try_for_each(|e| e.check_time_zones(fields))
    }

    fn moment(&self, fields: &IndexMap<SmolStr, Field>) -> Option<Moment> {
        match self {
            Self::Name(name) => {
                let field = fields.get(name)?;
                let native = field
                    .attributes
                    .iter()
                    .find_map(|a| a.name().strip_prefix("db."));
                let native = native.map(str::to_ascii_lowercase);
                match (&field.field_type, native.as_deref()) {
                    (
                        FieldType::Scalar(ScalarType::Date | ScalarType::DateTime),
                        Some("date" | "timestamp"),
                    )
                    | (FieldType::Scalar(ScalarType::Date), None) => Some(Moment::Plain),
                    (
                        FieldType::Scalar(ScalarType::Date | ScalarType::DateTime),
                        Some("timestamptz"),
                    )
                    | (FieldType::Scalar(ScalarType::DateTime), None) => Some(Moment::Zoned),
                    _ => None,
                }
            }
            Self::Call(Function::Now, _) => Some(Moment::Zoned),
            // Checked itself: all are the same.
            Self::Call(Function::Coalesce, args) => args.iter().find_map(|e| e.moment(fields)),
            _ => None,
        }
    }
}

/// What a value is, as far as comparing it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Condition,
    Number,
    Text,
    Enum(SmolStr),
    DateTime,
    /// Compared only with its own type, and only for equality.
    Opaque(&'static str),
    /// Only tested for null: lists, JSON, vectors.
    Incomparable,
}

impl Kind {
    fn is_ordered(&self) -> bool {
        matches!(
            self,
            Self::Number
                | Self::Text
                | Self::DateTime
                | Self::Opaque("a time" | "a time with time zone" | "money")
        )
    }
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Condition => f.write_str("a condition"),
            Self::Number => f.write_str("a number"),
            Self::Text => f.write_str("text"),
            Self::Enum(name) => write!(f, "a `{name}`"),
            Self::DateTime => f.write_str("a date and time"),
            Self::Opaque(what) => f.write_str(what),
            Self::Incomparable => f.write_str("a value that cannot be compared"),
        }
    }
}

type Typed = (SqlExpr, Kind);

struct Scope<'a> {
    fields: &'a IndexMap<SmolStr, Field>,
    schema: &'a Schema,
}

impl Scope<'_> {
    fn condition(&self, expr: &SchemaExpr) -> Result<SqlExpr, String> {
        match self.value(expr, None)? {
            (sql, Kind::Condition) => Ok(sql),
            (_, kind) => Err(format!("`{expr}` is {kind}, not a condition")),
        }
    }

    /// Translate `expr`. `expected` is what it is compared with: a name
    /// that is not a field is then that enum's variant.
    fn value(&self, expr: &SchemaExpr, expected: Option<&Kind>) -> Result<Typed, String> {
        let boxed = Box::new;
        Ok(match expr {
            SchemaExpr::Name(name) => return self.name(name, expected),
            SchemaExpr::Text(text) => {
                if let Some(Kind::Enum(name)) = expected {
                    return Err(format!(
                        "write the variant of `{name}` without quotes, not {expr}"
                    ));
                }
                (SqlExpr::Text(text.clone()), Kind::Text)
            }
            SchemaExpr::Int(value) => (SqlExpr::Int(*value), Kind::Number),
            SchemaExpr::Bool(value) => (SqlExpr::Bool(*value), Kind::Condition),
            SchemaExpr::Binary(left, op, right) => return self.binary(expr, left, *op, right),
            SchemaExpr::Not(inner) => {
                let inner = self.condition(inner)?;
                (SqlExpr::Not(boxed(inner)), Kind::Condition)
            }
            SchemaExpr::IsNull { expr, negated } => {
                (self.is_null(expr, *negated)?, Kind::Condition)
            }
            SchemaExpr::In {
                expr: looked_up,
                values,
                negated,
            } => {
                let (sql, kind) = self.value(looked_up, None)?;
                let values = values
                    .iter()
                    .map(|value| match self.value(value, Some(&kind))? {
                        (SqlExpr::Column(_), _) => Err(format!(
                            "`{value}` in the list of `in` is a field: only literals are allowed"
                        )),
                        (sql, own) => {
                            comparable(expr, &kind, &own)?;
                            Ok(sql)
                        }
                    })
                    .collect::<Result<_, String>>()?;
                let set = SqlExpr::In {
                    expr: boxed(sql),
                    values,
                    negated: *negated,
                };
                (set, Kind::Condition)
            }
            SchemaExpr::Call(function, args) => return self.call(expr, *function, args),
        })
    }

    fn name(&self, name: &SmolStr, expected: Option<&Kind>) -> Result<Typed, String> {
        if let Some(field) = self.fields.get(name) {
            return Ok((column(field), self.kind(field)?));
        }
        let Some(Kind::Enum(enum_name)) = expected else {
            return Err(format!("there is no field `{name}`"));
        };
        let variant = self
            .schema
            .enums
            .get(enum_name)
            .and_then(|e| e.variants.iter().find(|v| v.name() == name));
        match variant {
            Some(variant) => Ok((
                SqlExpr::Text(variant.db_value().to_string()),
                Kind::Enum(enum_name.clone()),
            )),
            None => Err(format!("`{enum_name}` has no variant `{name}`")),
        }
    }

    fn kind(&self, field: &Field) -> Result<Kind, String> {
        if field.modifier.is_list() {
            return Ok(Kind::Incomparable);
        }
        if let Some(kind) = native_kind(field) {
            return Ok(kind);
        }
        Ok(match &field.field_type {
            FieldType::Enum(name) => Kind::Enum(name.clone()),
            FieldType::Model(name) if self.schema.enums.contains_key(name) => {
                Kind::Enum(name.clone())
            }
            FieldType::Model(_) => {
                return Err(format!(
                    "`{}` is a relation, not a column: use the field that holds its key",
                    field.name.as_str()
                ));
            }
            FieldType::Scalar(scalar) => match scalar {
                ScalarType::Int | ScalarType::BigInt | ScalarType::Float | ScalarType::Decimal => {
                    Kind::Number
                }
                ScalarType::String
                | ScalarType::Cuid
                | ScalarType::Cuid2
                | ScalarType::NanoId
                | ScalarType::Ulid => Kind::Text,
                ScalarType::Boolean => Kind::Condition,
                ScalarType::DateTime | ScalarType::Date => Kind::DateTime,
                ScalarType::Time => Kind::Opaque("a time"),
                ScalarType::Uuid => Kind::Opaque("a UUID"),
                ScalarType::Bytes => Kind::Opaque("binary data"),
                _ => Kind::Incomparable,
            },
            _ => Kind::Incomparable,
        })
    }

    fn binary(
        &self,
        whole: &SchemaExpr,
        left: &SchemaExpr,
        op: BinaryOp,
        right: &SchemaExpr,
    ) -> Result<Typed, String> {
        let join = |l, r| SqlExpr::Binary(Box::new(l), op, Box::new(r));
        match op {
            BinaryOp::And | BinaryOp::Or => Ok((
                join(self.condition(left)?, self.condition(right)?),
                Kind::Condition,
            )),
            BinaryOp::Add | BinaryOp::Sub => {
                let number = |side: &SchemaExpr| match self.value(side, None)? {
                    (sql, Kind::Number) => Ok(sql),
                    (_, kind) => Err(format!("`{side}` is {kind}, not a number")),
                };
                Ok((join(number(left)?, number(right)?), Kind::Number))
            }
            _ => {
                let (l, r, kind) = self.pair(whole, left, right)?;
                if !matches!(op, BinaryOp::Eq | BinaryOp::Ne) && !kind.is_ordered() {
                    return Err(format!("`{whole}`: {kind} has no order"));
                }
                Ok((join(l, r), Kind::Condition))
            }
        }
    }

    /// Two operands that are compared with each other.
    fn pair(
        &self,
        whole: &SchemaExpr,
        left: &SchemaExpr,
        right: &SchemaExpr,
    ) -> Result<(SqlExpr, SqlExpr, Kind), String> {
        // The side that is a field says which enum the other's variant is of.
        let is_variant =
            |e: &SchemaExpr| matches!(e, SchemaExpr::Name(n) if !self.fields.contains_key(n));
        if is_variant(left) && !is_variant(right) {
            let (r, kind) = self.value(right, None)?;
            let (l, own) = self.value(left, Some(&kind))?;
            comparable(whole, &own, &kind)?;
            return Ok((l, r, kind));
        }
        let (l, kind) = self.value(left, None)?;
        let (r, own) = self.value(right, Some(&kind))?;
        comparable(whole, &kind, &own)?;
        Ok((l, r, kind))
    }

    fn is_null(&self, expr: &SchemaExpr, negated: bool) -> Result<SqlExpr, String> {
        let (sql, _) = self.value(expr, None)?;
        Ok(SqlExpr::IsNull {
            expr: Box::new(sql),
            negated,
        })
    }

    fn call(
        &self,
        whole: &SchemaExpr,
        function: Function,
        args: &[SchemaExpr],
    ) -> Result<Typed, String> {
        let boxed = Box::new;
        let nulls = |op, negated| -> Result<SqlExpr, String> {
            Ok(SqlExpr::Binary(
                boxed(self.is_null(&args[0], negated)?),
                op,
                boxed(self.is_null(&args[1], negated)?),
            ))
        };
        let condition = match function {
            Function::Now => return Ok((SqlExpr::Now, Kind::DateTime)),
            Function::Lower => {
                return match self.value(&args[0], None)? {
                    (sql, Kind::Text) => Ok((SqlExpr::Lower(boxed(sql)), Kind::Text)),
                    (_, kind) => Err(format!("`{}` is {kind}, not text", args[0])),
                };
            }
            Function::Coalesce => {
                let (first, kind) = self.value(&args[0], None)?;
                let mut values = vec![first];
                for arg in &args[1..] {
                    let (sql, own) = self.value(arg, Some(&kind))?;
                    comparable(whole, &kind, &own)?;
                    values.push(sql);
                }
                return Ok((SqlExpr::Coalesce(values), kind));
            }
            Function::Iff => SqlExpr::Binary(
                boxed(self.condition(&args[0])?),
                BinaryOp::Eq,
                boxed(self.condition(&args[1])?),
            ),
            Function::BothOrNeither => nulls(BinaryOp::Eq, false)?,
            Function::ExactlyOne => nulls(BinaryOp::Ne, false)?,
            Function::NotBoth => SqlExpr::Not(boxed(nulls(BinaryOp::And, true)?)),
            Function::IsDistinctFrom => {
                let (l, r, _) = self.pair(whole, &args[0], &args[1])?;
                SqlExpr::IsDistinctFrom(boxed(l), boxed(r))
            }
        };
        Ok((condition, Kind::Condition))
    }
}

fn comparable(whole: &SchemaExpr, left: &Kind, right: &Kind) -> Result<(), String> {
    if *left == Kind::Incomparable || *right == Kind::Incomparable {
        return Err(format!(
            "`{whole}`: this type cannot be compared, only tested with `is null`"
        ));
    }
    if left != right {
        return Err(format!("`{whole}`: cannot compare {left} with {right}"));
    }
    Ok(())
}

/// What a `@db.*` type makes of a `String` or `DateTime` field, when that
/// is not what its own type is compared as.
fn native_kind(field: &Field) -> Option<Kind> {
    let native = field
        .attributes
        .iter()
        .find_map(|a| a.name().strip_prefix("db."))?;
    match (&field.field_type, native) {
        (FieldType::Scalar(ScalarType::String), "Uuid") => Some(Kind::Opaque("a UUID")),
        (FieldType::Scalar(ScalarType::String), _) => {
            let native = native.to_ascii_lowercase();
            let text = native.contains("text") || native.contains("char");
            (!text).then_some(Kind::Incomparable)
        }
        (FieldType::Scalar(_), "Time") => Some(Kind::Opaque("a time")),
        (FieldType::Scalar(_), "Timetz") => Some(Kind::Opaque("a time with time zone")),
        (FieldType::Scalar(_), "Money") => Some(Kind::Opaque("money")),
        _ => None,
    }
}

fn column(field: &Field) -> SqlExpr {
    let name = field.extract_attributes().map;
    SqlExpr::Column(name.unwrap_or_else(|| field.name.as_str().to_string()))
}
