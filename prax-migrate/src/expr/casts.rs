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
        if sql.contains('"') || sql.ends_with("[]") {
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
/// Literals come out without a cast: `e = 'A'::text` of a `citext` is
/// `(e)::text = 'A'`, what the cast does to the operator being all it does.
pub(crate) fn with_casts(expr: &SqlExpr, column: &dyn Fn(&str) -> Option<Type>) -> Option<SqlExpr> {
    Some(Casts { column }.of(expr)?.0)
}

/// Whether `expr` is a literal, cast or not.
pub(super) fn is_literal(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::Text(_) | SqlExpr::Int(_) | SqlExpr::Bool(_) => true,
        SqlExpr::Cast(inner, _) => is_literal(inner),
        _ => false,
    }
}

/// `expr` without the casts of its literals, as [`with_casts`] writes them.
pub(crate) fn without_literal_casts(expr: &SqlExpr) -> SqlExpr {
    let sub = |e: &SqlExpr| Box::new(without_literal_casts(e));
    let all = |values: &[SqlExpr]| values.iter().map(without_literal_casts).collect();
    match expr {
        SqlExpr::Cast(inner, _) if is_literal(inner) => without_literal_casts(inner),
        SqlExpr::Cast(inner, to) => SqlExpr::Cast(sub(inner), to.clone()),
        SqlExpr::Binary(left, op, right) => SqlExpr::Binary(sub(left), *op, sub(right)),
        SqlExpr::IsDistinctFrom(left, right) => SqlExpr::IsDistinctFrom(sub(left), sub(right)),
        SqlExpr::Not(inner) => SqlExpr::Not(sub(inner)),
        SqlExpr::Lower(inner) => SqlExpr::Lower(sub(inner)),
        SqlExpr::IsNull { expr, negated } => SqlExpr::IsNull {
            expr: sub(expr),
            negated: *negated,
        },
        SqlExpr::In {
            expr,
            values,
            negated,
        } => SqlExpr::In {
            expr: sub(expr),
            values: all(values),
            negated: *negated,
        },
        SqlExpr::Coalesce(values) => SqlExpr::Coalesce(all(values)),
        SqlExpr::Column(_)
        | SqlExpr::Text(_)
        | SqlExpr::Int(_)
        | SqlExpr::Bool(_)
        | SqlExpr::Now => expr.clone(),
    }
}

/// A literal cast to `to`: itself, unless the cast makes it another value,
/// or it was cast before to a type that is not known.
fn cast_literal((value, own): Typed, to: &Type) -> Option<SqlExpr> {
    let same = match &value {
        // What a `real` holds exactly.
        SqlExpr::Int(value) => *to != Type::Real || !is_rounded(*value),
        // A `bpchar`'s spaces at the end are none.
        SqlExpr::Text(text) => {
            own == *to
                || (!matches!(own, Type::Other(_)) && !(own == Type::Char && text.ends_with(' ')))
        }
        _ => true,
    };
    same.then_some(value)
}

/// Whether a `real` holds another number in place of `value`.
fn is_rounded(value: i64) -> bool {
    value.unsigned_abs() > 1 << 24
}

struct Casts<'a> {
    column: &'a dyn Fn(&str) -> Option<Type>,
}

type Typed = (SqlExpr, Type);

/// The integer in `value`, when it is one cast to a `real`, which holds
/// another number.
fn rounded_real(value: &SqlExpr) -> Option<i64> {
    let SqlExpr::Cast(inner, to) = value else {
        return None;
    };
    let number = match &**inner {
        SqlExpr::Int(number) => *number,
        SqlExpr::Cast(inner, own) if Type::named(own).is_integer() => match **inner {
            SqlExpr::Int(number) => number,
            _ => return None,
        },
        _ => return None,
    };
    (Type::named(to) == Type::Real && is_rounded(number)).then_some(number)
}

impl Casts<'_> {
    /// Values that take one type, and that type. One a `real` rounds is
    /// itself where all are `real`s, as an uncast one becomes there.
    fn values(&self, values: &[SqlExpr]) -> Option<(Vec<Typed>, Type)> {
        let mut common = Type::Unknown;
        let mut typed = Vec::new();
        for value in values {
            let value = match rounded_real(value) {
                Some(number) => (SqlExpr::Int(number), Type::Real),
                None => self.of(value)?,
            };
            common = common_type(common, &value.1)?;
            typed.push(value);
        }
        let rounds = values.iter().any(|v| rounded_real(v).is_some());
        (!rounds || common == Type::Real).then_some((typed, common))
    }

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
                let inner = self.of(inner)?;
                if is_literal(&inner.0) {
                    (cast_literal(inner, &to)?, to)
                } else {
                    (cast(inner, &to)?, to)
                }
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
                let looked_up = self.of(expr)?;
                let (literals, mut common) = self.values(values)?;
                // As a `char`, which another in the list or the column can
                // make it, a text has no spaces at its end.
                let spaced = |v: &Typed| matches!(&v.0, SqlExpr::Text(t) if t.ends_with(' '));
                let is_char = |kind: &Type| *kind == Type::Char;
                let some = is_char(&looked_up.1) || literals.iter().any(|v| is_char(&v.1));
                let all = is_char(&looked_up.1)
                    && literals
                        .iter()
                        .all(|v| matches!(v.1, Type::Char | Type::Unknown));
                if some && !all && literals.iter().any(spaced) {
                    return None;
                }
                let literals = literals.into_iter().map(|v| v.0).collect();
                // `a IN (1)` is `a = 1`; several uncast integers take the
                // column's type.
                let several = values.len() > 1;
                let uncast = !values.iter().any(|v| matches!(v, SqlExpr::Cast(..)));
                if uncast && common.is_number() {
                    common = match looked_up.1 {
                        Type::Real if several => Type::Real,
                        _ => Type::Integer,
                    };
                }
                // A `real` is another number as a `double precision`.
                let real = |kind: &Type| *kind == Type::Real;
                let rounds = values.iter().any(|v| rounded_real(v).is_some());
                if (several && common.is_number() && real(&looked_up.1) != real(&common))
                    || (rounds && !several)
                {
                    return None;
                }
                let value = (SqlExpr::Text(String::new()), common);
                let (expr, _) = operands(looked_up, value)?.0;
                (
                    SqlExpr::In {
                        expr: boxed(expr),
                        values: literals,
                        negated: *negated,
                    },
                    Type::Boolean,
                )
            }
            SqlExpr::Coalesce(values) => {
                let rounds = values.iter().any(|v| rounded_real(v).is_some());
                let (values, mut common) = self.values(values)?;
                // Nothing says that they are `real`s.
                if rounds && values.iter().all(|v| is_literal(&v.0)) {
                    return None;
                }
                // As text, when nothing says otherwise.
                if common == Type::Unknown {
                    common = Type::Text;
                }
                let own = matches!(common, Type::Citext | Type::Char);
                if own && values.iter().all(|v| is_literal(&v.0)) {
                    return None;
                }
                let values = values
                    .into_iter()
                    .map(|v| cast(v, &common))
                    .collect::<Option<_>>()?;
                (SqlExpr::Coalesce(values), common)
            }
            SqlExpr::Lower(inner) => {
                let inner = self.of(inner)?;
                if inner.1 != Type::Unknown && !inner.1.is_text() {
                    return None;
                }
                let inner = cast(inner, &Type::Text)?;
                (SqlExpr::Lower(boxed(inner)), Type::Text)
            }
        })
    }
}

/// `value` as a `to`: a literal needs no cast. `None` when that makes it
/// another value: a `bpchar`'s spaces at the end are none.
fn cast((value, own): Typed, to: &Type) -> Option<SqlExpr> {
    if own == *to {
        return Some(value);
    }
    if is_literal(&value) {
        let cut = matches!(&value, SqlExpr::Text(text) if text.ends_with(' '));
        return (own != Type::Char || !cut).then_some(value);
    }
    Some(SqlExpr::Cast(Box::new(value), to.name().to_string()))
}

/// The two operands of a comparison, `+` or `-`, as the operator PostgreSQL
/// picks takes them.
fn operands(left: Typed, right: Typed) -> Option<(Typed, Typed)> {
    use Type::{Char, Citext, Double, Numeric, Text, Unknown, VarChar};
    let to = |(left, right): (Typed, Typed), a: Type, b: Type| {
        Some(((cast(left, &a)?, a), (cast(right, &b)?, b)))
    };
    let (a, b) = (left.1.clone(), right.1.clone());
    // Two literals say nothing of a type that compares in its own way.
    if is_literal(&left.0)
        && is_literal(&right.0)
        && [&a, &b].iter().any(|t| matches!(t, Citext | Char))
    {
        return None;
    }
    let sides = (left, right);
    match (&a, &b) {
        // There is no `varchar` operator.
        (VarChar, VarChar | Unknown) | (Unknown, VarChar) => to(sides, Text, Text),
        (Unknown, _) => to(sides, b.clone(), b),
        (_, Unknown) => to(sides, a.clone(), a),
        (Char, VarChar) | (VarChar, Char) => to(sides, Char, Char),
        (Text, Text) | (Char, Char) | (Citext, Citext) => Some(sides),
        _ if a.is_text() && b.is_text() => to(sides, Text, Text),
        _ if a.is_number() && b.is_number() => {
            // Integers of any size, and floats, have operators of their own.
            if a == b || (a.is_integer() && b.is_integer()) || (a.is_float() && b.is_float()) {
                Some(sides)
            } else if a.is_float() {
                to(sides, a, Double)
            } else if b.is_float() {
                to(sides, Double, b)
            } else {
                to(sides, Numeric, Numeric)
            }
        }
        _ if a.is_moment() && b.is_moment() => Some(sides),
        _ if a == b => Some(sides),
        _ => None,
    }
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
