//! Reading and writing expressions.

use std::fmt;

use super::{BinaryOp, Function, SchemaExpr};
use crate::parser::{escape_prax_string, unescape_prax_string};

/// How deep parentheses, `not` and calls may nest.
const MAX_DEPTH: usize = 64;

/// How many `and`, `or`, `+` and `-` one expression may chain: each makes
/// the tree one level deeper.
const MAX_CHAIN: usize = 500;

/// How many of them may be `+` or `-`, which a database writes back with a
/// pair of parentheses each.
const MAX_SUM: usize = 100;

/// Why an expression cannot be read, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExprError {
    /// What is wrong.
    pub message: String,
    /// The byte offset in the expression's text.
    pub offset: usize,
}

impl fmt::Display for ExprError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExprError {}

type Parsed<T> = Result<T, ExprError>;

fn error<T>(offset: usize, message: impl Into<String>) -> Parsed<T> {
    Err(ExprError {
        message: message.into(),
        offset,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token<'a> {
    Word(&'a str),
    Digits(&'a str),
    /// A string literal's content, still escaped.
    Text(&'a str),
    Symbol(&'static str),
    End,
}

impl fmt::Display for Token<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Word(s) | Self::Digits(s) => write!(f, "`{s}`"),
            Self::Text(s) => write!(f, "\"{s}\""),
            Self::Symbol(s) => write!(f, "`{s}`"),
            Self::End => f.write_str("the end of the expression"),
        }
    }
}

/// Longest first, so that `<=` is not read as `<`.
const SYMBOLS: [&str; 13] = [
    "<>", "<=", ">=", "<", ">", "=", "+", "-", "(", ")", "[", "]", ",",
];

fn tokenize(text: &str) -> Parsed<Vec<(Token<'_>, usize)>> {
    let mut tokens = Vec::new();
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at..];
        let run = |more: fn(char) -> bool| rest.find(|c| !more(c)).unwrap_or(rest.len());
        let (token, length) = if c.is_ascii_whitespace() {
            at += 1;
            continue;
        } else if rest.starts_with("//") {
            at += rest.find(['\n', '\r']).unwrap_or(rest.len());
            continue;
        } else if c.is_ascii_alphabetic() {
            let length = run(|c| c.is_ascii_alphanumeric() || c == '_');
            (Token::Word(&rest[..length]), length)
        } else if c.is_ascii_digit() {
            let length = run(|c| c.is_ascii_digit());
            (Token::Digits(&rest[..length]), length)
        } else if c == '"' {
            let Some(length) = string_length(rest) else {
                return error(at, "this string is not closed");
            };
            (Token::Text(&rest[1..length - 1]), length)
        } else if rest.starts_with("!=") {
            return error(at, "not equal is written `<>`");
        } else if let Some(symbol) = SYMBOLS.into_iter().find(|s| rest.starts_with(s)) {
            (Token::Symbol(symbol), symbol.len())
        } else {
            return error(at, format!("unexpected character `{c}`"));
        };
        tokens.push((token, at));
        at += length;
    }
    tokens.push((Token::End, text.len()));
    Ok(tokens)
}

/// The length of the string literal `text` starts with, quotes included.
fn string_length(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut at = 1;
    while at < bytes.len() {
        match bytes[at] {
            b'"' => return Some(at + 1),
            b'\\' if matches!(bytes.get(at + 1), Some(b'"' | b'\\')) => at += 2,
            _ => at += 1,
        }
    }
    None
}

const KEYWORDS: [&str; 8] = ["and", "or", "not", "is", "null", "in", "true", "false"];

impl SchemaExpr {
    /// Read an expression.
    ///
    /// # Errors
    ///
    /// The text is not one expression.
    pub fn parse(text: &str) -> Result<Self, ExprError> {
        let mut parser = Parser {
            tokens: tokenize(text)?,
            next: 0,
            depth: 0,
            chained: 0,
            summed: 0,
        };
        let expr = parser.or()?;
        match parser.peek() {
            Token::End => Ok(expr),
            token => error(parser.offset(), format!("unexpected {token}")),
        }
    }
}

struct Parser<'a> {
    tokens: Vec<(Token<'a>, usize)>,
    next: usize,
    depth: usize,
    chained: usize,
    summed: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Token<'a> {
        self.tokens[self.next].0
    }

    fn offset(&self) -> usize {
        self.tokens[self.next].1
    }

    /// Take the next token; the end stays.
    fn take(&mut self) -> Token<'a> {
        let token = self.peek();
        if token != Token::End {
            self.next += 1;
        }
        token
    }

    fn eat(&mut self, token: Token<'_>) -> bool {
        let found = self.peek() == token;
        if found {
            self.next += 1;
        }
        found
    }

    fn expect(&mut self, token: Token<'_>) -> Parsed<()> {
        if self.eat(token) {
            return Ok(());
        }
        error(
            self.offset(),
            format!("expected {token}, found {}", self.peek()),
        )
    }

    fn nested<T>(&mut self, read: impl FnOnce(&mut Self) -> Parsed<T>) -> Parsed<T> {
        if self.depth == MAX_DEPTH {
            return error(self.offset(), "this expression is nested too deeply");
        }
        self.depth += 1;
        let result = read(self);
        self.depth -= 1;
        result
    }

    /// `operand (op operand)*`, grouped from the left.
    fn chain(
        &mut self,
        ops: &[(Token<'static>, BinaryOp)],
        operand: fn(&mut Self) -> Parsed<SchemaExpr>,
    ) -> Parsed<SchemaExpr> {
        let mut left = operand(self)?;
        while let Some((_, op)) = ops.iter().find(|(token, _)| *token == self.peek()) {
            if self.chained == MAX_CHAIN {
                return error(self.offset(), "this expression is nested too deeply");
            }
            self.chained += 1;
            if matches!(op, BinaryOp::Add | BinaryOp::Sub) {
                self.summed += 1;
                if self.summed > MAX_SUM {
                    return error(self.offset(), "this sum is too long");
                }
            }
            self.next += 1;
            left = SchemaExpr::Binary(Box::new(left), *op, Box::new(operand(self)?));
        }
        Ok(left)
    }

    fn or(&mut self) -> Parsed<SchemaExpr> {
        self.chain(&[(Token::Word("or"), BinaryOp::Or)], Self::and)
    }

    fn and(&mut self) -> Parsed<SchemaExpr> {
        self.chain(&[(Token::Word("and"), BinaryOp::And)], Self::not)
    }

    fn not(&mut self) -> Parsed<SchemaExpr> {
        if self.eat(Token::Word("not")) {
            return Ok(SchemaExpr::Not(Box::new(self.nested(Self::not)?)));
        }
        self.comparison()
    }

    fn comparison(&mut self) -> Parsed<SchemaExpr> {
        let left = self.sum()?;
        if self.eat(Token::Word("is")) {
            let negated = self.eat(Token::Word("not"));
            self.expect(Token::Word("null"))?;
            return Ok(SchemaExpr::IsNull {
                expr: Box::new(left),
                negated,
            });
        }
        let negated = self.eat(Token::Word("not"));
        if negated || self.peek() == Token::Word("in") {
            self.expect(Token::Word("in"))?;
            return Ok(SchemaExpr::In {
                expr: Box::new(left),
                values: self.values()?,
                negated,
            });
        }
        let Some(op) = comparison_op(self.peek()) else {
            return Ok(left);
        };
        self.next += 1;
        let right = self.sum()?;
        if comparison_op(self.peek()).is_some() {
            return error(
                self.offset(),
                "comparisons cannot be chained: put one in parentheses",
            );
        }
        Ok(SchemaExpr::Binary(Box::new(left), op, Box::new(right)))
    }

    /// `[x, y]`, after `in`.
    fn values(&mut self) -> Parsed<Vec<SchemaExpr>> {
        self.expect(Token::Symbol("["))?;
        if self.peek() == Token::Symbol("]") {
            return error(self.offset(), "`in` needs at least one value");
        }
        let mut values = vec![self.value()?];
        while self.eat(Token::Symbol(",")) {
            values.push(self.value()?);
        }
        self.expect(Token::Symbol("]"))?;
        Ok(values)
    }

    fn sum(&mut self) -> Parsed<SchemaExpr> {
        self.chain(
            &[
                (Token::Symbol("+"), BinaryOp::Add),
                (Token::Symbol("-"), BinaryOp::Sub),
            ],
            Self::operand,
        )
    }

    fn operand(&mut self) -> Parsed<SchemaExpr> {
        if self.eat(Token::Symbol("(")) {
            let inner = self.nested(Self::or)?;
            self.expect(Token::Symbol(")"))?;
            return Ok(inner);
        }
        if let Token::Word(word) = self.peek()
            && self.tokens[self.next + 1].0 == Token::Symbol("(")
            && !KEYWORDS.contains(&word)
        {
            return self.call(word);
        }
        self.value()
    }

    fn call(&mut self, name: &str) -> Parsed<SchemaExpr> {
        let offset = self.offset();
        let Some(function) = Function::from_name(name) else {
            return error(offset, format!("unknown function `{name}`"));
        };
        self.next += 2;
        let mut args = Vec::new();
        if !self.eat(Token::Symbol(")")) {
            args.push(self.nested(Self::or)?);
            while self.eat(Token::Symbol(",")) {
                args.push(self.nested(Self::or)?);
            }
            self.expect(Token::Symbol(")"))?;
        }
        let (accepted, takes) = match function {
            Function::Now => (args.is_empty(), "no arguments"),
            Function::Lower => (args.len() == 1, "1 argument"),
            Function::Coalesce => (args.len() >= 2, "at least 2 arguments"),
            _ => (args.len() == 2, "2 arguments"),
        };
        if !accepted {
            return error(offset, format!("`{name}` takes {takes}"));
        }
        Ok(SchemaExpr::Call(function, args))
    }

    /// A name or a literal.
    fn value(&mut self) -> Parsed<SchemaExpr> {
        let offset = self.offset();
        let negative = self.eat(Token::Symbol("-"));
        match self.take() {
            Token::Digits(digits) => {
                let sign = if negative { "-" } else { "" };
                match format!("{sign}{digits}").parse() {
                    Ok(value) => Ok(SchemaExpr::Int(value)),
                    Err(_) => error(offset, "this number does not fit a 64-bit integer"),
                }
            }
            token if negative => error(offset + 1, format!("expected a number, found {token}")),
            Token::Text(text) => Ok(SchemaExpr::Text(unescape_prax_string(text))),
            Token::Word("true") => Ok(SchemaExpr::Bool(true)),
            Token::Word("false") => Ok(SchemaExpr::Bool(false)),
            Token::Word("null") => error(
                offset,
                "nothing equals null: write `is null` or `is not null`",
            ),
            Token::Word(word) if !KEYWORDS.contains(&word) => Ok(SchemaExpr::Name(word.into())),
            token => error(
                offset,
                format!("expected a field or a value, found {token}"),
            ),
        }
    }
}

fn comparison_op(token: Token<'_>) -> Option<BinaryOp> {
    match token {
        Token::Symbol("=") => Some(BinaryOp::Eq),
        Token::Symbol("<>") => Some(BinaryOp::Ne),
        Token::Symbol("<") => Some(BinaryOp::Lt),
        Token::Symbol("<=") => Some(BinaryOp::Le),
        Token::Symbol(">") => Some(BinaryOp::Gt),
        Token::Symbol(">=") => Some(BinaryOp::Ge),
        _ => None,
    }
}

impl Function {
    const ALL: [(&'static str, Self); 8] = [
        ("iff", Self::Iff),
        ("both_or_neither", Self::BothOrNeither),
        ("exactly_one", Self::ExactlyOne),
        ("not_both", Self::NotBoth),
        ("is_distinct_from", Self::IsDistinctFrom),
        ("coalesce", Self::Coalesce),
        ("lower", Self::Lower),
        ("now", Self::Now),
    ];

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|(n, _)| *n == name).map(|(_, f)| *f)
    }

    /// The function's name in the schema.
    #[must_use]
    pub fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(_, f)| *f == self)
            .map_or("", |(name, _)| name)
    }
}

impl BinaryOp {
    /// The operator as the schema writes it.
    #[must_use]
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Or => "or",
            Self::And => "and",
            Self::Eq => "=",
            Self::Ne => "<>",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::Add => "+",
            Self::Sub => "-",
        }
    }

    fn precedence(self) -> u8 {
        match self {
            Self::Or => 1,
            Self::And => 2,
            Self::Add | Self::Sub => SUM,
            _ => COMPARISON,
        }
    }
}

const NOT: u8 = 3;
const COMPARISON: u8 = 4;
const SUM: u8 = 5;
const OPERAND: u8 = 6;

impl SchemaExpr {
    fn precedence(&self) -> u8 {
        match self {
            Self::Binary(_, op, _) => op.precedence(),
            Self::Not(_) => NOT,
            Self::IsNull { .. } | Self::In { .. } => COMPARISON,
            _ => OPERAND,
        }
    }

    /// Write the expression, in parentheses if it binds less than `least`.
    fn write(&self, f: &mut fmt::Formatter<'_>, least: u8) -> fmt::Result {
        if self.precedence() < least {
            return write!(f, "({self})");
        }
        write!(f, "{self}")
    }
}

fn write_list(f: &mut fmt::Formatter<'_>, items: &[SchemaExpr]) -> fmt::Result {
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        write!(f, "{item}")?;
    }
    Ok(())
}

impl fmt::Display for SchemaExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(name) => f.write_str(name),
            Self::Text(text) => write!(f, "\"{}\"", escape_prax_string(text)),
            Self::Int(value) => write!(f, "{value}"),
            Self::Bool(value) => write!(f, "{value}"),
            Self::Binary(left, op, right) => {
                let own = op.precedence();
                // Comparisons do not chain: neither side may be one.
                left.write(f, if own == COMPARISON { SUM } else { own })?;
                write!(f, " {} ", op.symbol())?;
                right.write(f, own + 1)
            }
            Self::Not(expr) => {
                f.write_str("not ")?;
                expr.write(f, NOT)
            }
            Self::IsNull { expr, negated } => {
                expr.write(f, SUM)?;
                f.write_str(if *negated { " is not null" } else { " is null" })
            }
            Self::In {
                expr,
                values,
                negated,
            } => {
                expr.write(f, SUM)?;
                f.write_str(if *negated { " not in [" } else { " in [" })?;
                write_list(f, values)?;
                f.write_str("]")
            }
            Self::Call(function, args) => {
                write!(f, "{}(", function.name())?;
                write_list(f, args)?;
                f.write_str(")")
            }
        }
    }
}
