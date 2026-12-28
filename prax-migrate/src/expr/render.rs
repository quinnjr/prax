//! Writing conditions.

use prax_schema::expr::{BinaryOp, SqlExpr};

use crate::dialect::SqlBackend;

/// SQL text, and whether it is one operand: a name, a literal or a call,
/// which needs no parentheses inside another expression.
struct Sql {
    text: String,
    single: bool,
}

impl Sql {
    fn single(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            single: true,
        }
    }

    fn compound(text: String) -> Self {
        Self {
            text,
            single: false,
        }
    }

    fn operand(self) -> String {
        if self.single {
            self.text
        } else {
            format!("({})", self.text)
        }
    }
}

impl SqlBackend {
    /// Write `condition` for a CHECK constraint or a partial index.
    ///
    /// # Errors
    ///
    /// The database cannot express it.
    pub fn render_condition(self, condition: &SqlExpr) -> Result<String, String> {
        Ok(self.condition(condition)?.text)
    }

    /// `expr` where a condition stands. T-SQL has no boolean values: a BIT
    /// is compared with 1.
    fn condition(self, expr: &SqlExpr) -> Result<Sql, String> {
        if self != Self::Mssql {
            return self.expr(expr);
        }
        Ok(match expr {
            SqlExpr::Bool(value) => Sql::compound(format!("1 = {}", u8::from(*value))),
            SqlExpr::Column(_) | SqlExpr::Coalesce(_) => {
                Sql::compound(format!("{} = 1", self.expr(expr)?.operand()))
            }
            _ => self.expr(expr)?,
        })
    }

    /// `expr` where a value stands. In T-SQL a condition becomes 1 or 0,
    /// or null while it is unknown, as elsewhere.
    fn value(self, expr: &SqlExpr) -> Result<String, String> {
        if self == Self::Mssql && is_condition(expr) {
            let condition = self.condition(expr)?.text;
            return Ok(format!(
                "CASE WHEN {condition} THEN 1 WHEN NOT ({condition}) THEN 0 END"
            ));
        }
        Ok(self.expr(expr)?.operand())
    }

    fn expr(self, expr: &SqlExpr) -> Result<Sql, String> {
        Ok(match expr {
            SqlExpr::Column(name) => Sql::single(self.quoted(name)),
            SqlExpr::Text(text) => Sql::single(self.text(text)),
            SqlExpr::Int(value) => Sql::single(value.to_string()),
            SqlExpr::Bool(value) => Sql::single(match (self, value) {
                (Self::Sqlite | Self::Mssql, true) => "1",
                (Self::Sqlite | Self::Mssql, false) => "0",
                (_, true) => "TRUE",
                (_, false) => "FALSE",
            }),
            SqlExpr::Binary(left, op @ (BinaryOp::And | BinaryOp::Or), right) => {
                Sql::compound(format!(
                    "{} {} {}",
                    self.condition(left)?.operand(),
                    op.symbol().to_ascii_uppercase(),
                    self.condition(right)?.operand()
                ))
            }
            SqlExpr::Binary(left, op, right) => Sql::compound(format!(
                "{} {} {}",
                self.value(left)?,
                op.symbol(),
                self.value(right)?
            )),
            SqlExpr::Not(inner) => {
                Sql::compound(format!("NOT {}", self.condition(inner)?.operand()))
            }
            SqlExpr::IsNull { expr, negated } => Sql::compound(format!(
                "{} IS {}NULL",
                self.value(expr)?,
                if *negated { "NOT " } else { "" }
            )),
            SqlExpr::In {
                expr,
                values,
                negated,
            } => Sql::compound(format!(
                "{} {}IN ({})",
                self.value(expr)?,
                if *negated { "NOT " } else { "" },
                self.list(values)?
            )),
            SqlExpr::IsDistinctFrom(left, right) => {
                let (left, right) = (self.value(left)?, self.value(right)?);
                Sql::compound(match self {
                    Self::MySql => format!("NOT ({left} <=> {right})"),
                    Self::Sqlite => format!("{left} IS NOT {right}"),
                    _ => format!("{left} IS DISTINCT FROM {right}"),
                })
            }
            SqlExpr::Coalesce(values) => Sql::single(format!("COALESCE({})", self.list(values)?)),
            SqlExpr::Lower(inner) => Sql::single(format!("LOWER({})", self.expr(inner)?.text)),
            // A literal of a type not known here.
            SqlExpr::Cast(inner, to) if to == super::casts::UNKNOWN => self.expr(inner)?,
            SqlExpr::Cast(inner, to) => {
                Sql::single(format!("CAST({} AS {to})", self.expr(inner)?.text))
            }
            SqlExpr::Now => Sql::single(match self {
                Self::Postgres | Self::DuckDb => "NOW()",
                Self::Mssql => "SYSUTCDATETIME()",
                Self::MySql | Self::Sqlite => {
                    return Err(format!(
                        "{} does not allow `now()` in a condition of the schema",
                        if self == Self::MySql {
                            "MySQL"
                        } else {
                            "SQLite"
                        }
                    ));
                }
            }),
        })
    }

    fn list(self, values: &[SqlExpr]) -> Result<String, String> {
        let values: Result<Vec<_>, _> = values.iter().map(|v| self.value(v)).collect();
        Ok(values?.join(", "))
    }

    fn quoted(self, name: &str) -> String {
        match self {
            Self::MySql => format!("`{}`", name.replace('`', "``")),
            Self::Mssql => format!("[{}]", name.replace(']', "]]")),
            _ => format!("\"{}\"", name.replace('"', "\"\"")),
        }
    }

    fn text(self, text: &str) -> String {
        let text = text.replace('\'', "''");
        match self {
            // A backslash escapes in MySQL's strings.
            Self::MySql => format!("'{}'", text.replace('\\', "\\\\")),
            Self::Mssql => format!("N'{text}'"),
            _ => format!("'{text}'"),
        }
    }
}

/// Whether `expr` is an SQL condition rather than a (maybe boolean) value.
pub(crate) fn is_condition(expr: &SqlExpr) -> bool {
    match expr {
        SqlExpr::Binary(_, op, _) => !matches!(op, BinaryOp::Add | BinaryOp::Sub),
        SqlExpr::Not(_)
        | SqlExpr::IsNull { .. }
        | SqlExpr::In { .. }
        | SqlExpr::IsDistinctFrom(..) => true,
        _ => false,
    }
}
