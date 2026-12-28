//! The casts PostgreSQL adds to a condition: it stores `price >= qty`, of a
//! `numeric` and an `integer`, as `price >= (qty)::numeric`.
//!
//! [`with_casts`] adds them to a condition as a schema writes it, and leaves
//! one PostgreSQL stored as it is. A cast someone wrote (`a::text < b::text`)
//! is not one PostgreSQL adds, so the condition with it stays different from
//! the one without.

use prax_schema::expr::{BinaryOp, SqlExpr};

/// A column's type, as far as PostgreSQL's choice of casts goes. The
/// numbers, and the points in time, are in the order they widen.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Type {
    /// A text literal's: whatever it is compared with.
    Unknown,
    Boolean,
    SmallInt,
    Integer,
    BigInt,
    Numeric,
    Real,
    Double,
    Text,
    VarChar,
    Char,
    Citext,
    Date,
    Timestamp,
    TimestampTz,
    /// Another, by its name: never cast.
    Other(String),
}

impl Type {
    /// The type named `sql` (`VARCHAR(20)`, `timestamp with time zone`).
    pub(crate) fn named(sql: &str) -> Self {
        let sql = sql.trim();
        if sql.starts_with('"') || sql.ends_with("[]") {
            return Self::Other(sql.to_string());
        }
        let mut name = sql.to_ascii_uppercase();
        if let (Some(open), Some(close)) = (name.find('('), name.find(')')) {
            name.replace_range(open..=close, " ");
        }
        let words: Vec<&str> = name.split_whitespace().collect();
        match words.join(" ").as_str() {
            "BOOLEAN" | "BOOL" => Self::Boolean,
            "SMALLINT" | "INT2" | "SMALLSERIAL" => Self::SmallInt,
            "INTEGER" | "INT" | "INT4" | "SERIAL" => Self::Integer,
            "BIGINT" | "INT8" | "BIGSERIAL" => Self::BigInt,
            "NUMERIC" | "DECIMAL" => Self::Numeric,
            "REAL" | "FLOAT4" => Self::Real,
            "DOUBLE PRECISION" | "FLOAT8" => Self::Double,
            "TEXT" => Self::Text,
            "CHARACTER VARYING" | "VARCHAR" => Self::VarChar,
            "CHARACTER" | "CHAR" | "BPCHAR" => Self::Char,
            "CITEXT" => Self::Citext,
            "DATE" => Self::Date,
            "TIMESTAMP" | "TIMESTAMP WITHOUT TIME ZONE" => Self::Timestamp,
            "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" => Self::TimestampTz,
            name => Self::Other(name.to_string()),
        }
    }

    /// The name a cast to it has.
    fn name(&self) -> &str {
        match self {
            Self::Unknown => "unknown",
            Self::Boolean => "boolean",
            Self::SmallInt => "smallint",
            Self::Integer => "integer",
            Self::BigInt => "bigint",
            Self::Numeric => "numeric",
            Self::Real => "real",
            Self::Double => "double precision",
            Self::Text => "text",
            Self::VarChar => "character varying",
            Self::Char => "bpchar",
            Self::Citext => "citext",
            Self::Date => "date",
            Self::Timestamp => "timestamp without time zone",
            Self::TimestampTz => "timestamp with time zone",
            Self::Other(name) => name,
        }
    }

    fn is_integer(&self) -> bool {
        matches!(self, Self::SmallInt | Self::Integer | Self::BigInt)
    }

    fn is_float(&self) -> bool {
        matches!(self, Self::Real | Self::Double)
    }

    fn is_number(&self) -> bool {
        self.is_integer() || self.is_float() || *self == Self::Numeric
    }

    fn is_text(&self) -> bool {
        matches!(self, Self::Text | Self::VarChar | Self::Char | Self::Citext)
    }

    fn is_moment(&self) -> bool {
        matches!(self, Self::Date | Self::Timestamp | Self::TimestampTz)
    }
}

/// `expr` with every cast PostgreSQL adds to it, `column` giving the
/// columns' types. `None` when a column is unknown, or types meet that a
/// schema's conditions do not compare.
///
/// Literals carry no cast: the types they are used with say theirs.
pub(crate) fn with_casts(expr: &SqlExpr, column: &dyn Fn(&str) -> Option<Type>) -> Option<SqlExpr> {
    Some(Casts { column }.of(expr)?.0)
}

struct Casts<'a> {
    column: &'a dyn Fn(&str) -> Option<Type>,
}

type Typed = (SqlExpr, Type);

impl Casts<'_> {
    fn of(&self, expr: &SqlExpr) -> Option<Typed> {
        let boxed = |e| Box::new(e);
        Some(match expr {
            SqlExpr::Column(name) => (expr.clone(), (self.column)(name)?),
            SqlExpr::Text(_) => (expr.clone(), Type::Unknown),
            SqlExpr::Int(value) => {
                let fits = i32::try_from(*value).is_ok();
                let kind = if fits { Type::Integer } else { Type::BigInt };
                (expr.clone(), kind)
            }
            SqlExpr::Bool(_) => (expr.clone(), Type::Boolean),
            SqlExpr::Now => (expr.clone(), Type::TimestampTz),
            SqlExpr::Cast(inner, name) => {
                let to = Type::named(name);
                (cast(self.of(inner)?, &to), to)
            }
            SqlExpr::Binary(left, op @ (BinaryOp::And | BinaryOp::Or), right) => {
                let (left, right) = (self.of(left)?.0, self.of(right)?.0);
                let joined = SqlExpr::Binary(boxed(left), *op, boxed(right));
                (joined, Type::Boolean)
            }
            SqlExpr::Binary(left, op, right) => {
                let (left, right) = operands(self.of(left)?, self.of(right)?)?;
                let kind = match op {
                    BinaryOp::Add | BinaryOp::Sub if left.1.is_number() => {
                        left.1.clone().max(right.1.clone())
                    }
                    BinaryOp::Add | BinaryOp::Sub => return None,
                    _ => Type::Boolean,
                };
                (SqlExpr::Binary(boxed(left.0), *op, boxed(right.0)), kind)
            }
            SqlExpr::IsDistinctFrom(left, right) => {
                let (left, right) = operands(self.of(left)?, self.of(right)?)?;
                let distinct = SqlExpr::IsDistinctFrom(boxed(left.0), boxed(right.0));
                (distinct, Type::Boolean)
            }
            SqlExpr::Not(inner) => (SqlExpr::Not(boxed(self.of(inner)?.0)), Type::Boolean),
            SqlExpr::IsNull { expr, negated } => (
                SqlExpr::IsNull {
                    expr: boxed(self.of(expr)?.0),
                    negated: *negated,
                },
                Type::Boolean,
            ),
            SqlExpr::In {
                expr,
                values,
                negated,
            } => {
                // The values are literals, which take the column's type.
                let (expr, _) = operands(self.of(expr)?, unknown())?.0;
                (
                    SqlExpr::In {
                        expr: boxed(expr),
                        values: values.clone(),
                        negated: *negated,
                    },
                    Type::Boolean,
                )
            }
            SqlExpr::Coalesce(values) => {
                let values: Vec<Typed> = values
                    .iter()
                    .map(|value| self.of(value))
                    .collect::<Option<_>>()?;
                let mut common = Type::Unknown;
                for (_, own) in &values {
                    common = common_type(common, own)?;
                }
                let values = values.into_iter().map(|v| cast(v, &common)).collect();
                (SqlExpr::Coalesce(values), common)
            }
            SqlExpr::Lower(inner) => {
                let inner = self.of(inner)?;
                if inner.1 != Type::Unknown && !inner.1.is_text() {
                    return None;
                }
                let inner = cast(inner, &Type::Text);
                (SqlExpr::Lower(boxed(inner)), Type::Text)
            }
        })
    }
}

fn unknown() -> Typed {
    (SqlExpr::Text(String::new()), Type::Unknown)
}

/// `value` as a `to`: a literal needs no cast.
fn cast((value, own): Typed, to: &Type) -> SqlExpr {
    let literal = matches!(value, SqlExpr::Text(_) | SqlExpr::Int(_) | SqlExpr::Bool(_));
    if own == *to || literal {
        value
    } else {
        SqlExpr::Cast(Box::new(value), to.name().to_string())
    }
}

/// The two operands of a comparison, `+` or `-`, as the operator PostgreSQL
/// picks takes them.
fn operands(left: Typed, right: Typed) -> Option<(Typed, Typed)> {
    use Type::{Char, Citext, Double, Numeric, Text, Unknown, VarChar};
    let to = |(left, right): (Typed, Typed), a: Type, b: Type| {
        ((cast(left, &a), a), (cast(right, &b), b))
    };
    let (a, b) = (left.1.clone(), right.1.clone());
    let sides = (left, right);
    Some(match (&a, &b) {
        // There is no `varchar` operator.
        (VarChar, VarChar | Unknown) | (Unknown, VarChar) => to(sides, Text, Text),
        (Unknown, _) => to(sides, b.clone(), b),
        (_, Unknown) => to(sides, a.clone(), a),
        (Char, VarChar) | (VarChar, Char) => to(sides, Char, Char),
        (Text, Text) | (Char, Char) | (Citext, Citext) => sides,
        _ if a.is_text() && b.is_text() => to(sides, Text, Text),
        _ if a.is_number() && b.is_number() => {
            // Integers of any size, and floats, have operators of their own.
            if a == b || (a.is_integer() && b.is_integer()) || (a.is_float() && b.is_float()) {
                sides
            } else if a.is_float() {
                to(sides, a, Double)
            } else if b.is_float() {
                to(sides, Double, b)
            } else {
                to(sides, Numeric, Numeric)
            }
        }
        _ if a.is_moment() && b.is_moment() => sides,
        _ if a == b => sides,
        _ => return None,
    })
}

/// The type of a COALESCE of an `own` after the ones of type `common`.
fn common_type(common: Type, own: &Type) -> Option<Type> {
    use Type::{Citext, Text, Unknown, VarChar};
    Some(match (&common, own) {
        (_, Unknown) => common,
        (Unknown, _) => own.clone(),
        // The only one of the text types that does not convert both ways.
        (Citext, Text | VarChar) => own.clone(),
        (Citext, Type::Char) | (Type::Char, Citext) => return None,
        _ if common.is_text() && own.is_text() => common,
        _ if common.is_number() && own.is_number() => common.max(own.clone()),
        _ if common.is_moment() && own.is_moment() => common.max(own.clone()),
        _ if common == *own => common,
        _ => return None,
    })
}
