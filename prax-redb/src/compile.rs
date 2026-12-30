//! Turns parsed SQL into [`Expr`]s and [`SelectPlan`]s.
//!
//! The supported subset is what `prax-query`'s operation builders emit, plus
//! common hand-written variations. Anything else is an explicit
//! [`RedbError::Unsupported`], never silently ignored.

use std::cell::Cell;
use std::sync::Arc;

use sqlparser::ast::{self, BinaryOperator, SelectItem, SetExpr, TableFactor, UnaryOperator};
use sqlparser::dialect::SQLiteDialect;
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, TokenWithSpan, Tokenizer};

use crate::catalog::TableDef;
use crate::error::{RedbError, RedbResult};
use crate::expr::{Comparison, Env, Expr, Function, Subquery};
use crate::select::{Aggregate, AggregateKind, Scan, SelectPlan, SortKey, in_set};
use crate::store::Store;
use crate::value::{Arithmetic, ColumnType, Value};

pub(crate) fn unsupported<T>(what: impl std::fmt::Display) -> RedbResult<T> {
    Err(RedbError::Unsupported(what.to_string()))
}

/// Size (see [`Script::size`]) up to which a statement can be handled on an
/// ordinary stack, also in debug builds.
const SMALL: usize = 120;

/// Nesting beyond which a statement is refused.
const MAX_NESTING: usize = 400_000;

/// Enough stack for a statement of [`MAX_NESTING`]. Only the part that is
/// used takes up memory.
const DEEP_STACK: usize = 256 << 20;

/// Levels an expression may be nested, as in SQLite. Chains of AND or OR
/// count as one.
const MAX_DEPTH: usize = 1000;

/// Levels a column default may be nested: inserts evaluate it on an ordinary
/// stack.
const MAX_DEFAULT_DEPTH: usize = 16;

/// Whether a statement starts like a query, without parsing it.
pub(crate) fn is_query(mut sql: &str) -> bool {
    loop {
        sql = sql.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '(' | ';'));
        sql = if let Some(comment) = sql.strip_prefix("--") {
            comment.split_once('\n').map_or("", |(_, rest)| rest)
        } else if let Some(comment) = sql.strip_prefix("/*") {
            comment.split_once("*/").map_or("", |(_, rest)| rest)
        } else {
            break;
        };
    }
    let word = sql.split(|c: char| !c.is_ascii_alphabetic()).next();
    ["SELECT", "VALUES", "WITH"]
        .iter()
        .any(|k| word.is_some_and(|w| w.eq_ignore_ascii_case(k)))
}

/// Reject statements that are certainly not supported. Parsing them can need
/// much stack for a single token.
fn check_kind(tokens: &[TokenWithSpan]) -> RedbResult<()> {
    let mut tokens = tokens
        .iter()
        .map(|t| &t.token)
        .filter(|t| !matches!(t, Token::Whitespace(_)))
        .skip_while(|t| matches!(t, Token::LParen | Token::SemiColon));
    let start = tokens.next();
    let second = tokens.clone().next();
    if tokens
        .skip_while(|t| !matches!(t, Token::SemiColon))
        .any(|t| !matches!(t, Token::SemiColon | Token::EOF))
    {
        return unsupported("several statements in one call");
    }
    let Some(Token::Word(start)) = start else {
        return Ok(());
    };
    let supported = match start.keyword {
        Keyword::CREATE => match second {
            Some(Token::Word(w)) => {
                matches!(w.keyword, Keyword::TABLE | Keyword::UNIQUE | Keyword::INDEX)
            }
            _ => true,
        },
        // Not a statement at all, left to the parser to report.
        Keyword::NoKeyword => true,
        keyword => matches!(
            keyword,
            Keyword::SELECT
                | Keyword::VALUES
                | Keyword::WITH
                | Keyword::INSERT
                | Keyword::REPLACE
                | Keyword::UPDATE
                | Keyword::DELETE
                | Keyword::DROP
                | Keyword::ALTER
        ),
    };
    match (supported, second) {
        (true, _) => Ok(()),
        (false, Some(Token::Word(second))) => unsupported(format!("{start} {second}")),
        (false, _) => unsupported(start),
    }
}

/// A statement split into tokens.
pub(crate) struct Script {
    tokens: Vec<TokenWithSpan>,
    /// Number of tokens, weighted by how much stack they can need. No syntax
    /// tree is deeper than this.
    size: usize,
}

impl Script {
    pub(crate) fn new(sql: &str) -> RedbResult<Self> {
        let mut tokens = Tokenizer::new(&SQLiteDialect {}, sql)
            .tokenize_with_location()
            .map_err(|e| RedbError::Syntax(e.to_string()))?;
        check_kind(&tokens)?;
        let mut placeholders = 0;
        // Long statements are mostly lists, which need little stack. For the
        // limit, estimate the depth instead: leave out what a comma ended.
        // This is the part of it a comma ends, per open parenthesis.
        let mut open = vec![0];
        let (mut current, mut nesting, mut size) = (0_usize, 0, 0);
        for t in &mut tokens {
            let weight = match &mut t.token {
                // Number bare `?` placeholders in textual order.
                Token::Placeholder(p) if p == "?" => {
                    placeholders += 1;
                    *p = format!("?{placeholders}");
                    1
                }
                // These start constructs that are not supported anyway, but
                // are valid column and table names in SQLite.
                Token::Word(w)
                    if matches!(
                        w.keyword,
                        Keyword::INTERVAL | Keyword::TRIM | Keyword::TOP | Keyword::LATERAL
                    ) =>
                {
                    w.keyword = Keyword::NoKeyword;
                    1
                }
                Token::Word(w)
                    if matches!(
                        w.keyword,
                        Keyword::NOT
                            | Keyword::CASE
                            | Keyword::SELECT
                            | Keyword::VALUES
                            | Keyword::WITH
                            | Keyword::INSERT
                            | Keyword::UPDATE
                            | Keyword::DELETE
                            | Keyword::CREATE
                            | Keyword::BEGIN
                    ) =>
                {
                    10
                }
                Token::Plus | Token::Minus | Token::Tilde => 8,
                Token::Whitespace(_) => 0,
                // A comma does not end these.
                Token::Word(w)
                    if matches!(
                        w.keyword,
                        Keyword::UNION | Keyword::EXCEPT | Keyword::INTERSECT
                    ) =>
                {
                    current += 10;
                    size += 10;
                    0
                }
                Token::LParen => {
                    if let Some(last) = open.last_mut() {
                        *last += 10;
                    }
                    open.push(0);
                    current += 10;
                    size += 10;
                    0
                }
                Token::RParen if open.len() > 1 => {
                    current -= open.pop().unwrap_or(0);
                    1
                }
                Token::Comma => {
                    current -= open.last_mut().map_or(0, std::mem::take);
                    0
                }
                _ => 1,
            };
            if let Some(last) = open.last_mut() {
                *last += weight;
            }
            current += weight;
            size += weight;
            nesting = nesting.max(current);
        }
        if nesting > MAX_NESTING {
            return unsupported("a statement this long; split it up");
        }
        Ok(Self { tokens, size })
    }

    /// Parse exactly one statement and pass it to `run`, with enough stack.
    pub(crate) fn run<R: Send + 'static>(
        self,
        run: impl FnOnce(ast::Statement) -> RedbResult<R> + Send + 'static,
    ) -> RedbResult<R> {
        if self.size <= SMALL {
            return run(self.parse()?);
        }
        std::thread::Builder::new()
            .name("prax-redb".into())
            .stack_size(DEEP_STACK)
            .spawn(move || run(self.parse()?))
            .map_err(|e| RedbError::Unsupported(format!("this deeply nested statement: {e}")))?
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    fn parse(self) -> RedbResult<ast::Statement> {
        let mut statements = Parser::new(&SQLiteDialect {})
            .with_tokens_with_locations(self.tokens)
            .parse_statements()
            .map_err(|e| RedbError::Syntax(e.to_string()))?;
        match (statements.pop(), statements.is_empty()) {
            (Some(statement), true) => Ok(statement),
            (None, _) => Err(RedbError::Syntax("empty statement".into())),
            (Some(_), false) => unsupported("several statements in one call"),
        }
    }
}

/// Parse a standalone expression (a stored column default).
pub(crate) fn parse_expr(sql: &str) -> RedbResult<ast::Expr> {
    Parser::new(&SQLiteDialect {})
        .try_with_sql(sql)
        .and_then(|mut p| p.parse_expr())
        .map_err(|e| RedbError::Syntax(e.to_string()))
}

/// The table name of a possibly quoted, unqualified object name.
pub(crate) fn object_name(name: &ast::ObjectName) -> RedbResult<&str> {
    match name.0.as_slice() {
        [ast::ObjectNamePart::Identifier(ident)] => Ok(&ident.value),
        _ => unsupported(format!("qualified name {name}")),
    }
}

/// The plain table behind a FROM item, with the name it is referred to by.
pub(crate) fn plain_table(from: &ast::TableWithJoins) -> RedbResult<(&str, &str)> {
    if !from.joins.is_empty() {
        return unsupported("JOIN");
    }
    match &from.relation {
        TableFactor::Table {
            name,
            alias,
            args: None,
            with_hints,
            version: None,
            with_ordinality: false,
            partitions,
            json_path: None,
            sample: None,
            index_directives,
            inheritance: None,
        } if with_hints.is_empty()
            && partitions.is_empty()
            && index_directives.is_empty()
            && alias.as_ref().is_none_or(|a| a.columns.is_empty()) =>
        {
            let table = object_name(name)?;
            Ok((table, alias.as_ref().map_or(table, |a| &a.name.value)))
        }
        other => unsupported(format!("FROM {other}")),
    }
}

/// Columns a name can refer to within one query.
pub(crate) struct Source {
    pub(crate) name: String,
    pub(crate) table: Arc<TableDef>,
    /// Position of the first column in the query's row.
    pub(crate) offset: usize,
    /// Only reachable as `name.column` (the `excluded` row of an upsert).
    pub(crate) qualified_only: bool,
}

/// The sources of one query, linked to those of the enclosing query.
#[derive(Default)]
pub(crate) struct Scope<'a> {
    pub(crate) sources: Vec<Source>,
    pub(crate) outer: Option<&'a Scope<'a>>,
}

impl Scope<'_> {
    pub(crate) fn of(name: &str, table: Arc<TableDef>) -> Self {
        Scope {
            sources: vec![Source {
                name: name.to_string(),
                table,
                offset: 0,
                qualified_only: false,
            }],
            outer: None,
        }
    }

    /// Resolve a column, preferring the innermost query.
    fn resolve(&self, qualifier: Option<&str>, column: &str) -> Option<Expr> {
        let mut scope = Some(self);
        let mut depth = 0;
        while let Some(s) = scope {
            for source in &s.sources {
                let visible = match qualifier {
                    Some(q) => source.name.eq_ignore_ascii_case(q),
                    None => !source.qualified_only,
                };
                if visible && let Some(i) = source.table.column(column) {
                    let index = source.offset + i;
                    let ty = source.table.columns[i].ty;
                    return Some(Expr::Column { depth, index, ty });
                }
            }
            scope = s.outer;
            depth += 1;
        }
        None
    }
}

/// Compiles one statement against the current schema.
pub(crate) struct Compiler<'a> {
    pub(crate) store: &'a dyn Store,
    pub(crate) params: &'a [Value],
    /// Levels the expression being compiled may still be nested.
    remaining: Cell<usize>,
}

/// Where aggregate calls found in an expression are collected; `None` where
/// aggregates are not allowed.
type Aggregates<'a> = Option<&'a mut Vec<Aggregate>>;

impl<'a> Compiler<'a> {
    pub(crate) fn new(store: &'a dyn Store, params: &'a [Value]) -> Self {
        Self {
            store,
            params,
            remaining: Cell::new(MAX_DEPTH),
        }
    }

    /// A compiler for column defaults, which cannot have parameters.
    pub(crate) fn for_defaults(store: &'a dyn Store) -> Self {
        Self {
            remaining: Cell::new(MAX_DEFAULT_DEPTH),
            ..Self::new(store, &[])
        }
    }

    pub(crate) fn table(&self, name: &str) -> RedbResult<Arc<TableDef>> {
        TableDef::load(self.store, name).map(Arc::new)
    }

    /// Compile an expression in which aggregates are not allowed.
    pub(crate) fn expr(&self, e: &ast::Expr, scope: &Scope<'_>) -> RedbResult<Expr> {
        self.expression(e, scope, &mut None)
    }

    /// Evaluate an expression that refers to no columns.
    pub(crate) fn constant(&self, e: &ast::Expr) -> RedbResult<Value> {
        let env = Env::new(self.store, &[]);
        self.expr(e, &Scope::default())?.eval(&env)
    }

    /// Resolve `?N`, `$N` or `@PN`.
    fn parameter(&self, placeholder: &str) -> RedbResult<Value> {
        let digits = placeholder.trim_start_matches(|c: char| !c.is_ascii_digit());
        digits
            .parse::<usize>()
            .ok()
            .and_then(|n| self.params.get(n.checked_sub(1)?))
            .cloned()
            .ok_or_else(|| {
                RedbError::Parameter(format!(
                    "{placeholder} has no value ({} bound)",
                    self.params.len()
                ))
            })
    }

    fn literal(&self, v: &ast::Value) -> RedbResult<Value> {
        Ok(match v {
            ast::Value::Null => Value::Null,
            ast::Value::Boolean(b) => Value::Bool(*b),
            ast::Value::SingleQuotedString(s) => Value::Text(s.clone()),
            ast::Value::Placeholder(p) => self.parameter(p)?,
            ast::Value::Number(n, _) => match n.parse::<i64>() {
                Ok(i) => Value::Int(i),
                Err(_) => Value::Real(
                    n.parse()
                        .map_err(|_| RedbError::Syntax(format!("invalid number {n}")))?,
                ),
            },
            ast::Value::HexStringLiteral(h) => Value::Blob(
                (0..h.len())
                    .step_by(2)
                    .map(|i| h.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok()))
                    .collect::<Option<_>>()
                    .ok_or_else(|| RedbError::Syntax(format!("invalid blob literal X'{h}'")))?,
            ),
            other => return unsupported(format!("literal {other}")),
        })
    }

    fn column(&self, qualifier: Option<&str>, name: &str, scope: &Scope<'_>) -> RedbResult<Expr> {
        scope.resolve(qualifier, name).ok_or_else(|| {
            RedbError::NoSuchColumn(match qualifier {
                Some(q) => format!("{q}.{name}"),
                None => name.to_string(),
            })
        })
    }

    fn expression(
        &self,
        e: &ast::Expr,
        scope: &Scope<'_>,
        aggregates: &mut Aggregates<'_>,
    ) -> RedbResult<Expr> {
        let Some(remaining) = self.remaining.get().checked_sub(1) else {
            return Err(RedbError::Syntax("expression is nested too deeply".into()));
        };
        self.remaining.set(remaining);
        let result = self.expression_inner(e, scope, aggregates);
        self.remaining.set(remaining + 1);
        result
    }

    fn expression_inner(
        &self,
        e: &ast::Expr,
        scope: &Scope<'_>,
        aggregates: &mut Aggregates<'_>,
    ) -> RedbResult<Expr> {
        let mut sub = |e: &ast::Expr| self.expression(e, scope, aggregates);
        Ok(match e {
            ast::Expr::Identifier(ident) => match self.column(None, &ident.value, scope) {
                Ok(column) => column,
                // Some parsers leave these keywords as identifiers.
                Err(_) if ident.value.eq_ignore_ascii_case("current_timestamp") => {
                    Expr::Call(Function::Now, Vec::new())
                }
                Err(e) => return Err(e),
            },
            ast::Expr::CompoundIdentifier(parts) => match parts.as_slice() {
                [table, column] => self.column(Some(&table.value), &column.value, scope)?,
                _ => return unsupported(format!("name {e}")),
            },
            ast::Expr::Value(v) => Expr::Const(self.literal(&v.value)?),
            ast::Expr::Nested(e) => sub(e)?,
            ast::Expr::UnaryOp { op, expr } => match op {
                UnaryOperator::Not => Expr::Not(Box::new(sub(expr)?)),
                UnaryOperator::Minus => match &**expr {
                    // Includes the smallest integer, whose digits alone are
                    // out of range.
                    ast::Expr::Value(ast::ValueWithSpan {
                        value: ast::Value::Number(n, long),
                        ..
                    }) => Expr::Const(self.literal(&ast::Value::Number(format!("-{n}"), *long))?),
                    _ => Expr::Negate(Box::new(sub(expr)?)),
                },
                UnaryOperator::Plus => sub(expr)?,
                _ => return unsupported(format!("operator {op}")),
            },
            ast::Expr::BinaryOp {
                op: op @ (BinaryOperator::And | BinaryOperator::Or),
                ..
            } => {
                // Long chains parse as a left-deep tree; flatten them.
                let mut parts = Vec::new();
                let mut rest = e;
                while let ast::Expr::BinaryOp { left, op: o, right } = rest
                    && o == op
                {
                    parts.push(sub(right)?);
                    rest = left;
                }
                parts.push(sub(rest)?);
                parts.reverse();
                if *op == BinaryOperator::And {
                    Expr::And(parts)
                } else {
                    Expr::Or(parts)
                }
            }
            ast::Expr::BinaryOp { left, op, right } => {
                let (a, b) = (sub(left)?, sub(right)?);
                let comparison = match op {
                    BinaryOperator::Eq => Some(Comparison::Eq),
                    BinaryOperator::NotEq => Some(Comparison::Ne),
                    BinaryOperator::Lt => Some(Comparison::Lt),
                    BinaryOperator::LtEq => Some(Comparison::Le),
                    BinaryOperator::Gt => Some(Comparison::Gt),
                    BinaryOperator::GtEq => Some(Comparison::Ge),
                    BinaryOperator::Is => return Ok(Expr::distinct(a, b, true)),
                    BinaryOperator::IsNot => return Ok(Expr::distinct(a, b, false)),
                    _ => None,
                };
                if let Some(comparison) = comparison {
                    return Ok(Expr::compare(comparison, a, b));
                }
                let (a, b) = (Box::new(a), Box::new(b));
                match op {
                    BinaryOperator::Plus => Expr::Arithmetic(Arithmetic::Add, a, b),
                    BinaryOperator::Minus => Expr::Arithmetic(Arithmetic::Sub, a, b),
                    BinaryOperator::Multiply => Expr::Arithmetic(Arithmetic::Mul, a, b),
                    BinaryOperator::Divide => Expr::Arithmetic(Arithmetic::Div, a, b),
                    BinaryOperator::Modulo => Expr::Arithmetic(Arithmetic::Rem, a, b),
                    BinaryOperator::StringConcat => Expr::Concat(a, b),
                    _ => return unsupported(format!("operator {op}")),
                }
            }
            ast::Expr::IsDistinctFrom(a, b) => Expr::distinct(sub(a)?, sub(b)?, false),
            ast::Expr::IsNotDistinctFrom(a, b) => Expr::distinct(sub(a)?, sub(b)?, true),
            ast::Expr::Case {
                operand,
                conditions,
                else_result,
                ..
            } => {
                let operand = operand.as_ref().map(|e| sub(e)).transpose()?;
                let mut operand = operand.map(|e| (Box::new(e), Vec::new()));
                let mut whens = Vec::with_capacity(conditions.len());
                let mut results = Vec::with_capacity(conditions.len() + 1);
                for when in conditions {
                    let condition = sub(&when.condition)?;
                    whens.push(match &mut operand {
                        Some((operand, types)) => {
                            let ty = ColumnType::common([operand.ty(), condition.ty()]);
                            types.push(ty);
                            condition.converted(ty)
                        }
                        None => condition,
                    });
                    results.push(sub(&when.result)?);
                }
                if let Some(e) = else_result {
                    results.push(sub(e)?);
                }
                let ty = ColumnType::common(results.iter().map(Expr::ty));
                let results = results.into_iter().map(|e| e.converted(ty)).collect();
                Expr::Case {
                    operand,
                    whens,
                    results,
                }
            }
            ast::Expr::IsNull(e) => Expr::IsNull {
                expr: Box::new(sub(e)?),
                negated: false,
            },
            ast::Expr::IsNotNull(e) => Expr::IsNull {
                expr: Box::new(sub(e)?),
                negated: true,
            },
            ast::Expr::IsTrue(inner)
            | ast::Expr::IsNotTrue(inner)
            | ast::Expr::IsFalse(inner)
            | ast::Expr::IsNotFalse(inner) => Expr::IsTruth {
                expr: Box::new(sub(inner)?),
                truth: matches!(e, ast::Expr::IsTrue(_) | ast::Expr::IsNotTrue(_)),
                negated: matches!(e, ast::Expr::IsNotTrue(_) | ast::Expr::IsNotFalse(_)),
            },
            ast::Expr::Between {
                expr,
                negated,
                low,
                high,
            } => {
                let value = sub(expr)?;
                let between = if matches!(value, Expr::Column { .. } | Expr::Const(_)) {
                    // Two comparisons can use an index.
                    Expr::And(vec![
                        Expr::compare(Comparison::Ge, value, sub(low)?),
                        Expr::compare(Comparison::Le, sub(expr)?, sub(high)?),
                    ])
                } else {
                    let (low, high) = (sub(low)?, sub(high)?);
                    let types = [&low, &high].map(|e| ColumnType::common([value.ty(), e.ty()]));
                    Expr::Between {
                        expr: Box::new(value),
                        low: Box::new(low.converted(types[0])),
                        high: Box::new(high.converted(types[1])),
                        types,
                    }
                };
                if *negated {
                    Expr::Not(Box::new(between))
                } else {
                    between
                }
            }
            ast::Expr::In {
                expr,
                target,
                negated,
                ..
            } => {
                let value = sub(expr)?;
                let negated = *negated;
                match target {
                    ast::InTarget::List(items) => {
                        let items = items.iter().map(sub).collect::<RedbResult<Vec<_>>>()?;
                        let types = items.iter().chain([&value]).map(Expr::ty);
                        let ty = ColumnType::common(types);
                        let value = value.converted(ty);
                        let items: Vec<_> = items.into_iter().map(|i| i.converted(ty)).collect();
                        if items.iter().all(|i| matches!(i, Expr::Const(_))) {
                            let constants = items.into_iter().filter_map(|i| match i {
                                Expr::Const(v) => Some(v),
                                _ => None,
                            });
                            in_set(value, constants.collect(), negated)
                        } else {
                            Expr::InList {
                                expr: Box::new(value),
                                items,
                                negated,
                            }
                        }
                    }
                    ast::InTarget::Subquery(query) => {
                        let mut query = self.query(query, Some(scope))?;
                        if query.output.len() != 1 {
                            return Err(RedbError::Syntax(
                                "an IN subquery must return one column".into(),
                            ));
                        }
                        let ty = ColumnType::common([value.ty(), query.output[0].ty()]);
                        query.output = query.output.into_iter().map(|e| e.converted(ty)).collect();
                        Expr::InQuery {
                            expr: Box::new(value.converted(ty)),
                            query: Box::new(Subquery::new(query)),
                            negated,
                        }
                    }
                    _ => return unsupported(format!("expression {e}")),
                }
            }
            ast::Expr::Like {
                negated,
                any: false,
                expr,
                pattern,
                escape_char,
            }
            | ast::Expr::ILike {
                negated,
                any: false,
                expr,
                pattern,
                escape_char,
            } => Expr::Like {
                expr: Box::new(sub(expr)?),
                pattern: Box::new(sub(pattern)?),
                escape: match escape_char {
                    None => None,
                    Some(c) => match self.constant(c)? {
                        Value::Text(s) if s.chars().count() == 1 => s.chars().next(),
                        _ => {
                            return Err(RedbError::Syntax(
                                "ESCAPE must be a single character".into(),
                            ));
                        }
                    },
                },
                ignore_case: matches!(e, ast::Expr::ILike { .. }),
                negated: *negated,
            },
            ast::Expr::Cast {
                expr, data_type, ..
            } => Expr::Cast(Box::new(sub(expr)?), column_type(data_type)),
            ast::Expr::Exists { subquery, negated } => Expr::Exists {
                query: Box::new(Subquery::new(self.query(subquery, Some(scope))?)),
                negated: *negated,
            },
            ast::Expr::Subquery(query) => {
                let query = self.query(query, Some(scope))?;
                if query.output.len() != 1 {
                    return Err(RedbError::Syntax(
                        "a scalar subquery must return one column".into(),
                    ));
                }
                Expr::Scalar(Box::new(Subquery::new(query)))
            }
            ast::Expr::Function(f) => self.function(f, scope, aggregates)?,
            other => return unsupported(format!("expression {other}")),
        })
    }

    fn function(
        &self,
        f: &ast::Function,
        scope: &Scope<'_>,
        aggregates: &mut Aggregates<'_>,
    ) -> RedbResult<Expr> {
        if f.over.is_some()
            || f.filter.is_some()
            || !f.within_group.is_empty()
            || f.null_treatment.is_some()
            || f.uses_odbc_syntax
            || f.parameters != ast::FunctionArguments::None
        {
            return unsupported(format!("function call {f}"));
        }
        let (args, distinct) = match &f.args {
            ast::FunctionArguments::None => (&[][..], false),
            ast::FunctionArguments::List(list) if list.clauses.is_empty() => (
                list.args.as_slice(),
                list.duplicate_treatment == Some(ast::DuplicateTreatment::Distinct),
            ),
            _ => return unsupported(format!("function call {f}")),
        };
        let name = object_name(&f.name)?.to_ascii_lowercase();

        let kind = match name.as_str() {
            "count" => Some(AggregateKind::Count),
            "sum" => Some(AggregateKind::Sum),
            "avg" => Some(AggregateKind::Avg),
            "min" => Some(AggregateKind::Min),
            "max" => Some(AggregateKind::Max),
            _ => None,
        };
        if let Some(kind) = kind {
            let Some(aggregates) = aggregates else {
                return Err(RedbError::Syntax(format!("{f} is not allowed here")));
            };
            use ast::{FunctionArg::Unnamed, FunctionArgExpr};
            let argument = match args {
                [Unnamed(FunctionArgExpr::Wildcard)]
                    if kind == AggregateKind::Count && !distinct =>
                {
                    None
                }
                [Unnamed(FunctionArgExpr::Expr(e))] => Some(self.expr(e, scope)?),
                _ => return unsupported(format!("function call {f}")),
            };
            let ty = match (kind, &argument) {
                (AggregateKind::Count, _) | (_, None) => ColumnType::Int,
                (AggregateKind::Min | AggregateKind::Max, Some(e)) => e.ty(),
                _ => ColumnType::Decimal,
            };
            aggregates.push(Aggregate {
                kind,
                argument,
                distinct,
            });
            return Ok(Expr::Aggregate(aggregates.len() - 1, ty));
        }

        let (function, arity) = match name.as_str() {
            "lower" => (Function::Lower, 1..=1),
            "upper" => (Function::Upper, 1..=1),
            "length" => (Function::Length, 1..=1),
            "abs" => (Function::Abs, 1..=1),
            "coalesce" | "ifnull" => (Function::Coalesce, 1..=usize::MAX),
            "nullif" => (Function::NullIf, 2..=2),
            "now" | "current_timestamp" => (Function::Now, 0..=0),
            "gen_random_uuid" | "uuid" => (Function::Uuid, 0..=0),
            _ => return unsupported(format!("function {name}")),
        };
        if distinct || !arity.contains(&args.len()) {
            return Err(RedbError::Syntax(format!("invalid arguments in {f}")));
        }
        let args = args.iter().map(|arg| match arg {
            ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(e)) => {
                self.expression(e, scope, aggregates)
            }
            _ => unsupported(format!("function call {f}")),
        });
        let mut args = args.collect::<RedbResult<Vec<_>>>()?;
        if matches!(function, Function::NullIf | Function::Coalesce) {
            let ty = ColumnType::common(args.iter().map(Expr::ty));
            args = args.into_iter().map(|a| a.converted(ty)).collect();
        }
        Ok(Expr::Call(function, args))
    }

    /// Compile an output list (`SELECT` or `RETURNING`).
    pub(crate) fn output(
        &self,
        items: &[SelectItem],
        scope: &Scope<'_>,
        aggregates: &mut Aggregates<'_>,
    ) -> RedbResult<(Vec<String>, Vec<Expr>)> {
        let (mut names, mut exprs) = (Vec::new(), Vec::new());
        for item in items {
            match item {
                SelectItem::Wildcard(options) | SelectItem::QualifiedWildcard(_, options) => {
                    if *options != ast::WildcardAdditionalOptions::default() {
                        return unsupported(format!("SELECT {item}"));
                    }
                    let qualifier = match item {
                        SelectItem::QualifiedWildcard(
                            ast::SelectItemQualifiedWildcardKind::ObjectName(name),
                            _,
                        ) => Some(object_name(name)?),
                        SelectItem::Wildcard(_) => None,
                        _ => return unsupported(item),
                    };
                    let before = names.len();
                    for s in &scope.sources {
                        let wanted = match qualifier {
                            Some(q) => s.name.eq_ignore_ascii_case(q),
                            None => !s.qualified_only,
                        };
                        if wanted {
                            for (i, c) in s.table.columns.iter().enumerate() {
                                names.push(c.name.clone());
                                exprs.push(Expr::Column {
                                    depth: 0,
                                    index: s.offset + i,
                                    ty: c.ty,
                                });
                            }
                        }
                    }
                    if names.len() == before {
                        return Err(RedbError::Syntax(format!("{item} matches no table")));
                    }
                }
                SelectItem::UnnamedExpr(e) => {
                    exprs.push(self.expression(e, scope, aggregates)?);
                    names.push(match e {
                        ast::Expr::Identifier(i) => i.value.clone(),
                        ast::Expr::CompoundIdentifier(parts) => {
                            parts.last().map(|p| p.value.clone()).unwrap_or_default()
                        }
                        other => other.to_string(),
                    });
                }
                SelectItem::ExprWithAlias { expr, alias } => {
                    names.push(alias.value.clone());
                    exprs.push(self.expression(expr, scope, aggregates)?);
                }
                SelectItem::ExprWithAliases { .. } => return unsupported(item),
            }
        }
        Ok((names, exprs))
    }

    /// Evaluate LIMIT or OFFSET. Negative means no limit, as in SQLite.
    fn row_count(&self, e: &ast::Expr) -> RedbResult<Option<usize>> {
        match self.constant(e)? {
            Value::Int(n) => Ok(usize::try_from(n).ok()),
            other => Err(RedbError::Type(format!(
                "LIMIT and OFFSET take integers, got {other:?}"
            ))),
        }
    }

    pub(crate) fn query(
        &self,
        q: &ast::Query,
        outer: Option<&Scope<'_>>,
    ) -> RedbResult<SelectPlan> {
        if !q.locks.is_empty() {
            return unsupported("row locks (redb has a single writer and snapshot reads)");
        }
        if q.with.is_some() {
            return unsupported("WITH");
        }
        if q.fetch.is_some()
            || q.for_clause.is_some()
            || q.settings.is_some()
            || q.format_clause.is_some()
            || !q.pipe_operators.is_empty()
        {
            return unsupported(format!("query {q}"));
        }
        let select = match &*q.body {
            SetExpr::Select(select) => select,
            SetExpr::Query(inner) if q.order_by.is_none() && q.limit_clause.is_none() => {
                return self.query(inner, outer);
            }
            SetExpr::SetOperation { op, .. } => return unsupported(op),
            other => return unsupported(format!("query {other}")),
        };
        if select.top.is_some()
            || select.into.is_some()
            || select.qualify.is_some()
            || select.prewhere.is_some()
            || !select.named_window.is_empty()
            || !select.lateral_views.is_empty()
            || !select.connect_by.is_empty()
            || !select.cluster_by.is_empty()
            || !select.distribute_by.is_empty()
            || !select.sort_by.is_empty()
            || select.exclude.is_some()
            || select.select_modifiers.is_some()
            || select.value_table_mode.is_some()
            || select.flavor != ast::SelectFlavor::Standard
        {
            return unsupported(format!("query {q}"));
        }

        let mut scope = match select.from.as_slice() {
            [] => Scope::default(),
            [from] => {
                let (table, name) = plain_table(from)?;
                Scope::of(name, self.table(table)?)
            }
            _ => return unsupported("several tables in FROM"),
        };
        scope.outer = outer;
        let scope = scope;

        let filter = select
            .selection
            .as_ref()
            .map(|e| self.expr(e, &scope))
            .transpose()?;
        let (scan, condition) = match scope.sources.first() {
            Some(s) => (Some(Scan::new(s.table.clone(), filter)), None),
            None => (None, filter),
        };

        let mut aggregates = Vec::new();
        let (columns, output) =
            self.output(&select.projection, &scope, &mut Some(&mut aggregates))?;
        let group_by = match &select.group_by {
            ast::GroupByExpr::Expressions(exprs, modifiers) if modifiers.is_empty() => exprs
                .iter()
                .map(|e| match self.expr(e, &scope)? {
                    Expr::Const(_) => unsupported("GROUP BY a constant"),
                    e => Ok(e),
                })
                .collect::<RedbResult<Vec<_>>>()?,
            other => return unsupported(other),
        };
        let having = select
            .having
            .as_ref()
            .map(|e| self.expression(e, &scope, &mut Some(&mut aggregates)))
            .transpose()?;

        let mut order_by = Vec::new();
        if let Some(order) = &q.order_by {
            let (ast::OrderByKind::Expressions(items), None) = (&order.kind, &order.interpolate)
            else {
                return unsupported(order);
            };
            for item in items {
                if item.with_fill.is_some() {
                    return unsupported(item);
                }
                // An output column can be named by its alias.
                let alias = match &item.expr {
                    ast::Expr::Identifier(i) => select.projection.iter().find_map(|p| match p {
                        SelectItem::ExprWithAlias { expr, alias }
                            if alias.value.eq_ignore_ascii_case(&i.value) =>
                        {
                            Some(expr)
                        }
                        _ => None,
                    }),
                    _ => None,
                };
                let descending = match &item.options.sort {
                    None | Some(ast::OrderBySort::Asc) => false,
                    Some(ast::OrderBySort::Desc) => true,
                    Some(_) => return unsupported(item),
                };
                let expr = alias.unwrap_or(&item.expr);
                let expr = self.expression(expr, &scope, &mut Some(&mut aggregates))?;
                if alias.is_none() && matches!(expr, Expr::Const(_)) {
                    return unsupported("ORDER BY a constant");
                }
                order_by.push(SortKey {
                    expr,
                    descending,
                    // NULL is the smallest value unless told otherwise.
                    nulls_first: item.options.nulls_first.unwrap_or(!descending),
                });
            }
        }

        let (limit, offset) = match &q.limit_clause {
            None => (None, None),
            Some(ast::LimitClause::LimitOffset {
                limit,
                offset,
                limit_by,
            }) if limit_by.is_empty() => (limit.as_ref(), offset.as_ref().map(|o| &o.value)),
            Some(ast::LimitClause::OffsetCommaLimit { offset, limit }) => {
                (Some(limit), Some(offset))
            }
            Some(other) => return unsupported(other),
        };
        let count = |e: Option<&ast::Expr>| e.map(|e| self.row_count(e)).transpose();

        let grouped = !group_by.is_empty() || !aggregates.is_empty() || having.is_some();
        Ok(SelectPlan {
            scan,
            condition,
            columns: columns.into(),
            output,
            grouped,
            group_by,
            aggregates,
            having,
            order_by,
            distinct: match &select.distinct {
                None | Some(ast::Distinct::All) => false,
                Some(ast::Distinct::Distinct) => true,
                Some(ast::Distinct::On(_)) => return unsupported("DISTINCT ON"),
            },
            limit: count(limit)?.flatten(),
            offset: count(offset)?.flatten().unwrap_or(0),
        })
    }
}

/// Reduce a declared SQL type to what affects storage. Unknown types are
/// accepted and stored as given, as in SQLite.
pub(crate) fn column_type(ty: &ast::DataType) -> ColumnType {
    use ast::DataType as T;
    match ty {
        T::Bool | T::Boolean => ColumnType::Bool,
        T::TinyInt(_)
        | T::SmallInt(_)
        | T::MediumInt(_)
        | T::Int(_)
        | T::Int2(_)
        | T::Int4(_)
        | T::Int8(_)
        | T::Int16
        | T::Int32
        | T::Int64
        | T::Integer(_)
        | T::BigInt(_) => ColumnType::Int,
        T::Float(_)
        | T::Float4
        | T::Float8
        | T::Float32
        | T::Float64
        | T::Real
        | T::Double(_)
        | T::DoublePrecision => ColumnType::Real,
        T::Numeric(_) | T::Decimal(_) | T::Dec(_) => ColumnType::Decimal,
        T::Character(_)
        | T::Char(_)
        | T::CharacterVarying(_)
        | T::CharVarying(_)
        | T::Varchar(_)
        | T::Nvarchar(_)
        | T::Clob(_)
        | T::Text
        | T::TinyText
        | T::MediumText
        | T::LongText
        | T::String(_)
        | T::Uuid
        | T::Date
        | T::Time(..)
        | T::Datetime(_)
        | T::Timestamp(..) => ColumnType::Text,
        T::Binary(_)
        | T::Varbinary(_)
        | T::Blob(_)
        | T::TinyBlob
        | T::MediumBlob
        | T::LongBlob
        | T::Bytes(_)
        | T::Bytea => ColumnType::Blob,
        T::JSON | T::JSONB | T::Array(_) => ColumnType::Json,
        T::Custom(name, _) => match name.to_string().to_ascii_uppercase().as_str() {
            "SERIAL" | "BIGSERIAL" | "SMALLSERIAL" => ColumnType::Int,
            "TIMESTAMPTZ" | "TIMETZ" | "CITEXT" => ColumnType::Text,
            _ => ColumnType::Any,
        },
        _ => ColumnType::Any,
    }
}
